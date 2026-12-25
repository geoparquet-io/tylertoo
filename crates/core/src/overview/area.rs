//! Web Mercator areas of polygons for the accumulator (#384), without
//! projecting every vertex.
//!
//! PERF (#870): the projection's `tan` and `asinh` per vertex, for one `f32` a
//! feature, were half of pass 1 on 4.3M parcels. Over a feature a few
//! kilometres high, Mercator `y` is a short polynomial of the latitude.
//! [`near_area`] sums the area on it and bounds how far that may lie from what
//! the projected vertices give. Where the bound leaves one `f32`, that is the
//! value; elsewhere the vertices are projected. The result is always
//! [`projected_area`]'s, bit for bit.

use geo::{Area, Geometry};
use geo_traits::{
    to_geo::ToGeoGeometry, CoordTrait, GeometryTrait, GeometryType, LineStringTrait,
    MultiPolygonTrait, PolygonTrait,
};

use super::level::Crs;
use crate::tile::WEBMERC_HALF_M;

/// Unsigned area of a polygon or multipolygon in square Mercator meters, 0
/// for anything else. `bbox` is `g`'s, in its own units.
pub(super) fn mercator_area<G>(g: &G, crs: Crs, bbox: [f64; 4]) -> f32
where
    G: GeometryTrait<T = f64> + ToGeoGeometry<f64>,
{
    if !matches!(
        g.as_type(),
        GeometryType::Polygon(_) | GeometryType::MultiPolygon(_)
    ) {
        return 0.0;
    }
    if let Some((area, off)) = near_area(g, crs, bbox) {
        let (least, most) = ((area - off) as f32, (area + off) as f32);
        if least == most {
            return least;
        }
    }
    g.try_to_geometry()
        .map_or(0.0, |g| projected_area(&crs.geometry_to_mercator(g)))
}

/// [`mercator_area`] of a geometry that is in Mercator meters.
pub(super) fn projected_area(g: &Geometry<f64>) -> f32 {
    match g {
        Geometry::Polygon(p) => p.unsigned_area() as f32,
        Geometry::MultiPolygon(mp) => mp.unsigned_area() as f32,
        _ => 0.0,
    }
}

/// The area of `g`, and the most that the `f64` area of its projected
/// vertices may differ from it. `None` where the polynomial is not good to
/// nanometres.
fn near_area<G: GeometryTrait<T = f64>>(
    g: &G,
    crs: Crs,
    [x0, y0, x1, y1]: [f64; 4],
) -> Option<(f64, f64)> {
    let (lng, lat) = (f64::midpoint(x0, x1), f64::midpoint(y0, y1));
    let (sin, cos) = libm::sincos(lat.to_radians());
    let (s, t) = (cos.recip(), sin / cos);
    // The first term left out is under `R (s d)^5 / 5`: 1.3 nm.
    let far = |d: f64| d * s > 1e-3;
    if crs != Crs::Epsg4326 || lat.abs() > 80.0 || far((y1 - lat).to_radians()) {
        return None;
    }
    // Mercator y's first four derivatives by the latitude, over their
    // factorials.
    let radius = WEBMERC_HALF_M / std::f64::consts::PI;
    let c = [
        radius * s,
        radius * s * t / 2.0,
        radius * s * (2.0 * s * s - 1.0) / 6.0,
        radius * s * t * (6.0 * s * s - 1.0) / 24.0,
    ];
    let mut near = Near {
        origin: (lng, lat),
        c,
        reach: 0.0,
        length: 0.0,
        products: 0.0,
        vertices: 0.0,
    };
    let area = match g.as_type() {
        GeometryType::Polygon(p) => near.polygon(p),
        GeometryType::MultiPolygon(mp) => mp.polygons().map(|p| near.polygon(&p)).sum(),
        _ => return None,
    };
    // `bbox` leaves holes out, and a damaged one may lie outside its shell.
    if far(near.reach) {
        return None;
    }
    // How far a vertex may be from where the projection puts it, on an axis:
    // the rounding of `mercator_y`, a few units in the last place of 2e7 m and
    // of the latitude, and what the polynomial leaves out. Moving every vertex
    // by it moves the area by it times the rings' length at most.
    // Measured against 40 digits: 2.4 nm at 45 degrees, 6.6 at 80.
    let vertex = 1e-8 + 1e-9 * s;
    let moved = vertex * (near.length + near.vertices * vertex);
    // Both sums' own rounding.
    let rounded = (near.vertices + 8.0) * f64::EPSILON * near.products;
    Some((area, moved + rounded))
}

/// A sum of ring areas on the polynomial, and what bounds its error.
struct Near {
    /// The feature's middle, in degrees: coordinates count from it.
    origin: (f64, f64),
    c: [f64; 4],
    /// Farthest latitude from it, in radians.
    reach: f64,
    /// Length of all rings, both axes added up.
    length: f64,
    /// Magnitude of all that was summed.
    products: f64,
    vertices: f64,
}

impl Near {
    fn polygon<P: PolygonTrait<T = f64>>(&mut self, p: &P) -> f64 {
        let shell = p.exterior().map_or(0.0, |r| self.ring(&r));
        p.interiors()
            .fold(shell, |area, r| area - self.ring(&r))
            .abs()
    }

    /// The area of `r`, closed or open.
    fn ring<L: LineStringTrait<T = f64>>(&mut self, r: &L) -> f64 {
        let [c1, c2, c3, c4] = self.c;
        let (lng, lat) = self.origin;
        let mut reach = self.reach;
        let mut points = r.coords().map(|c| {
            let d = (c.y() - lat).to_radians();
            reach = reach.max(d.abs());
            (
                (c.x() - lng) / 180.0 * WEBMERC_HALF_M,
                d * (c1 + d * (c2 + d * (c3 + d * c4))),
            )
        });
        let Some(first) = points.next() else {
            return 0.0;
        };
        let (mut last, mut twice) = (first, 0.0);
        for p in points.by_ref().chain([first]) {
            let (a, b) = (last.0 * p.1, p.0 * last.1);
            twice += a - b;
            self.products += a.abs() + b.abs();
            self.length += (p.0 - last.0).abs() + (p.1 - last.1).abs();
            self.vertices += 1.0;
            last = p;
        }
        drop(points);
        self.reach = reach;
        twice.abs() / 2.0
    }
}

#[cfg(test)]
mod tests {
    use geo::{BoundingRect, Coord, LineString, MultiPolygon, Polygon};
    use proptest::prelude::*;

    use super::*;

    fn bbox(g: &Geometry<f64>) -> [f64; 4] {
        let r = g.bounding_rect().unwrap();
        [r.min().x, r.min().y, r.max().x, r.max().y]
    }

    fn f64_area(g: &Geometry<f64>) -> f64 {
        Crs::Epsg4326
            .geometry_to_mercator(g.clone())
            .unsigned_area()
    }

    /// A ring about `at`, `size` degrees wide, of any shape.
    fn ring(at: (f64, f64), size: f64, shape: &[(f64, f64)]) -> LineString<f64> {
        let point = |&(x, y): &(f64, f64)| Coord {
            x: at.0 + x * size,
            y: (at.1 + y * size).clamp(-90.0, 90.0),
        };
        shape.iter().map(point).collect()
    }

    fn shape(most: usize) -> impl Strategy<Value = Vec<(f64, f64)>> {
        prop::collection::vec((-1.0..1.0f64, -1.0..1.0f64), 1..most)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4000))]

        /// From a centimetre to a hundred kilometres, at any latitude, rings
        /// crossing themselves and each other: the projected vertices' value,
        /// and a bound that holds with room to spare.
        #[test]
        fn the_area_is_that_of_the_projected_vertices(
            at in (-180.0..180.0f64, -90.0..90.0f64),
            size in (-7.0..0.0f64).prop_map(|e| 10f64.powf(e)),
            shell in shape(60),
            hole in shape(6),
            other in shape(6),
        ) {
            let one = Polygon::new(ring(at, size, &shell), vec![ring(at, size / 3.0, &hole)]);
            let two = Polygon::new(ring((at.0 + size, at.1), size, &other), vec![]);
            for g in [
                Geometry::Polygon(one.clone()),
                Geometry::MultiPolygon(MultiPolygon::new(vec![one, two])),
            ] {
                let want = projected_area(&Crs::Epsg4326.geometry_to_mercator(g.clone()));
                let got = mercator_area(&g, Crs::Epsg4326, bbox(&g));
                prop_assert_eq!(got.to_bits(), want.to_bits());
                if let Some((area, off)) = near_area(&g, Crs::Epsg4326, bbox(&g)) {
                    let error = (area - f64_area(&g)).abs();
                    prop_assert!(error <= off / 2.0, "{} of {}", error, off);
                }
            }
        }
    }

    /// The projection is for the few: a 30 m parcel's value mostly stands.
    #[test]
    fn most_parcels_need_no_projection() {
        let parcel = |i: usize| {
            let at = (170.0 + i as f64 * 1.7e-3, -45.0 + i as f64 * 1.1e-3);
            let shape = [(-1.0, -0.8), (1.0, -0.9), (0.9, 1.0), (-1.1, 0.7)];
            Geometry::Polygon(Polygon::new(ring(at, 1.5e-4, &shape), vec![]))
        };
        let stands = |g: &Geometry<f64>| {
            let (area, off) = near_area(g, Crs::Epsg4326, bbox(g)).unwrap();
            (area - off) as f32 == (area + off) as f32
        };
        let stand = (0..1000).filter(|&i| stands(&parcel(i))).count();
        assert!(stand > 900, "{stand} of 1000");
    }

    #[test]
    fn what_is_no_polygon_has_no_area() {
        let line = Geometry::LineString(ring((0.0, 0.0), 1.0, &[(0.0, 0.0), (1.0, 1.0)]));
        assert_eq!(mercator_area(&line, Crs::Epsg4326, bbox(&line)), 0.0);
        let square = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        let metres = Polygon::new(ring((0.0, 0.0), 10.0, &square), vec![]).into();
        assert_eq!(mercator_area(&metres, Crs::Epsg3857, bbox(&metres)), 100.0);
    }
}
