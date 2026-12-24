//! The plane the export works in (#870): Web Mercator world units, snapped
//! to the export's grid ([`crate::world`]). Every box here is a [`TileBounds`]
//! whose `lng_*` fields are world x and `lat_*` world y, growing north.

use super::*;
use crate::{
    tile::{max_tile_index, WEBMERC_HALF_M},
    world,
};

pub(super) use crate::world::{Grid, HALF_WORLD, WORLD};

/// How a file's coordinates reach the plane: their CRS and the export's grid.
#[derive(Debug, Clone, Copy)]
pub(super) struct FilePlane {
    /// `None`: they are on the grid already (a feature-once file, #840).
    pub(super) crs: Option<Crs>,
    pub(super) grid: Grid,
}

impl FilePlane {
    /// `finest_zoom` is the file's last planned level, whatever part of the
    /// pyramid this run writes, so a shard snaps as the whole build does.
    pub(super) fn new(crs: Crs, finest_zoom: u8, opts: &ExportOptions) -> Self {
        Self {
            crs: Some(crs),
            grid: Grid::for_tiles(finest_zoom, opts.extent),
        }
    }

    /// A file coordinate on the plane's grid.
    #[inline]
    pub(super) fn place(self, c: geo::Coord<f64>) -> geo::Coord<f64> {
        match self.crs {
            None => c,
            Some(Crs::Epsg4326) => self.grid.snap(world::from_lnglat(c.x, c.y)),
            Some(Crs::Epsg3857) => self.grid.snap(world::from_metres(c.x, c.y)),
        }
    }

    /// Place every vertex. Consecutive ones that share a cell become one: the
    /// clip sends a ring with a repeated vertex to its slow engine. A line or
    /// ring too short without its repeats keeps them.
    pub(super) fn place_geometry(self, g: &mut Geometry<f64>) {
        let line = |l: &mut geo::LineString<f64>, min: usize| {
            l.0.iter_mut().for_each(|c| *c = self.place(*c));
            let distinct = 1 + l.0.windows(2).filter(|w| w[0] != w[1]).count();
            if (min..l.0.len()).contains(&distinct) {
                l.0.dedup();
            }
        };
        let polygon = |p: &mut geo::Polygon<f64>| {
            p.exterior_mut(|r| line(r, 4));
            p.interiors_mut(|rings| rings.iter_mut().for_each(|r| line(r, 4)));
        };
        match g {
            Geometry::LineString(l) => line(l, 2),
            Geometry::MultiLineString(m) => m.0.iter_mut().for_each(|l| line(l, 2)),
            Geometry::Polygon(p) => polygon(p),
            Geometry::MultiPolygon(m) => m.0.iter_mut().for_each(polygon),
            Geometry::GeometryCollection(c) => {
                c.0.iter_mut().for_each(|g| self.place_geometry(g));
            }
            _ => g.map_coords_in_place(|c| self.place(c)),
        }
    }

    /// A box in the file's CRS. [`Self::place`] is monotone on each axis, so
    /// this equals the box of the placed geometry bit for bit.
    pub(super) fn place_box(self, x0: f64, y0: f64, x1: f64, y1: f64) -> TileBounds {
        let min = self.place(geo::Coord { x: x0, y: y0 });
        let max = self.place(geo::Coord { x: x1, y: y1 });
        TileBounds::new(min.x, min.y, max.x, max.y)
    }

    /// [`Self::place_box`] of a geometry's box; `None` when it is empty.
    pub(super) fn geometry_box(self, geom: &Geometry<f64>) -> Option<TileBounds> {
        geom.bounding_rect()
            .map(|r| self.place_box(r.min().x, r.min().y, r.max().x, r.max().y))
    }

    /// A box of snapped positions in lon/lat, holding what they were before
    /// the snap, as an archive's header states it.
    pub(super) fn lnglat_bounds(self, b: &TileBounds) -> TileBounds {
        let half = self.grid.half_cell();
        lnglat_box(&TileBounds::new(
            (b.lng_min - half).max(-HALF_WORLD),
            b.lat_min - half,
            (b.lng_max + half).min(HALF_WORLD),
            b.lat_max + half,
        ))
    }

    /// A box of the plane in the file's CRS, `[xmin, ymin, xmax, ymax]`, to
    /// prune row groups by.
    pub(super) fn file_box(self, b: &TileBounds) -> [f64; 4] {
        let out = |x: f64, y: f64| match self.crs {
            None => (x, y),
            Some(Crs::Epsg4326) => world::to_lnglat(geo::Coord { x, y }),
            Some(Crs::Epsg3857) => (
                x / HALF_WORLD * WEBMERC_HALF_M,
                y / HALF_WORLD * WEBMERC_HALF_M,
            ),
        };
        let (x0, y0) = out(b.lng_min, b.lat_min);
        let (x1, y1) = out(b.lng_max, b.lat_max);
        [x0, y0, x1, y1]
    }

    /// The cells a box of the plane reaches, `[xmin, ymin, xmax, ymax]`
    /// inclusive.
    pub(super) fn cells(self, b: &TileBounds) -> [i64; 4] {
        let cell = |x, y| self.grid.cell(geo::Coord { x, y });
        let (x0, y0) = cell(b.lng_min, b.lat_max);
        let (x1, y1) = cell(b.lng_max, b.lat_min);
        [x0, y0, x1, y1]
    }
}

/// Width of a tile at `zoom`, on either axis.
#[inline]
pub(super) fn tile_width(zoom: u8) -> f64 {
    WORLD / 2f64.powi(i32::from(zoom))
}

/// A tile's box: exact.
#[inline]
pub(super) fn tile_box(tc: TileCoord) -> TileBounds {
    let w = tile_width(tc.z);
    let (x, y) = (
        f64::from(tc.x) * w - HALF_WORLD,
        HALF_WORLD - f64::from(tc.y) * w,
    );
    TileBounds::new(x, y - w, x + w, y)
}

/// The tiles `bbox` reaches at `zoom`; what lies past the world's edge counts
/// in the row or column at it.
#[inline]
pub(super) fn tile_ranges(bbox: &TileBounds, zoom: u8) -> BboxTileRanges {
    let (w, max) = (tile_width(zoom), max_tile_index(zoom));
    // The cast saturates at 0.
    let index = |v: f64| (((v + HALF_WORLD) / w).floor() as u32).min(max);
    BboxTileRanges {
        x: (index(bbox.lng_min), index(bbox.lng_max)),
        y: (index(-bbox.lat_max), index(-bbox.lat_min)),
        x2: None,
    }
}

/// A box of the plane in lon/lat.
pub(super) fn lnglat_box(b: &TileBounds) -> TileBounds {
    let (lng_min, lat_min) = world::to_lnglat(geo::Coord {
        x: b.lng_min,
        y: b.lat_min,
    });
    let (lng_max, lat_max) = world::to_lnglat(geo::Coord {
        x: b.lng_max,
        y: b.lat_max,
    });
    TileBounds::new(lng_min, lat_min, lng_max, lat_max)
}

/// Test geometry is written in lon/lat; this puts it on the plane.
#[cfg(test)]
pub(super) mod lonlat {
    use super::*;

    pub(in super::super) fn plane() -> FilePlane {
        FilePlane::new(Crs::Epsg4326, 14, &ExportOptions::default())
    }

    pub(in super::super) fn placed(g: &Geometry<f64>) -> Geometry<f64> {
        g.map_coords(|c| plane().place(c))
    }

    /// The tile buffer at `zoom` in degrees of longitude.
    pub(in super::super) fn buffer_deg(zoom: u8, opts: &ExportOptions) -> f64 {
        buffer_at_zoom(zoom, opts) / WORLD * 360.0
    }

    pub(in super::super) fn boxed(x0: f64, y0: f64, x1: f64, y1: f64) -> TileBounds {
        plane().place_box(x0, y0, x1, y1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clip sends a ring with a repeated vertex to its slow engine.
    #[test]
    fn vertices_the_snap_joins_become_one() {
        let ring = |c: &[(f64, f64)]| geo::Polygon::new(geo::LineString::from(c.to_vec()), vec![]);
        // A cell's centre, so a nanodegree either way stays in the cell.
        let (x, y) = world::to_lnglat(lonlat::plane().place(geo::Coord { x: 1.0, y: 2.0 }));
        let d = 1e-9;
        let mut g = Geometry::Polygon(ring(&[(0.0, 0.0), (x, y), (x + d, y - d), (0.0, 3.0)]));
        lonlat::plane().place_geometry(&mut g);
        assert_eq!(geo::CoordsIter::coords_count(&g), 4);
        // Without its repeats this one is no ring; it keeps them.
        let mut g = Geometry::Polygon(ring(&[(x, y), (x + d, y), (x + d, y + d)]));
        lonlat::plane().place_geometry(&mut g);
        assert_eq!(geo::CoordsIter::coords_count(&g), 4);
    }

    #[test]
    fn advertised_bounds_hold_the_unsnapped_box() {
        let p = lonlat::plane();
        let world = p.lnglat_bounds(&lonlat::boxed(-180.0, -60.0, 180.0, 60.0));
        assert_eq!((world.lng_min, world.lng_max), (-180.0, 180.0));
        let b = p.lnglat_bounds(&lonlat::boxed(10.1, 20.2, 30.3, 40.4));
        assert!(b.lng_min <= 10.1 && b.lat_min <= 20.2 && b.lng_max >= 30.3 && b.lat_max >= 40.4);
        assert!((b.lng_min - 10.1).abs() < 1e-7 && (b.lat_max - 40.4).abs() < 1e-7);
    }
}
