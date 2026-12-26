//! MVT encode benchmark (#448): the noding sweep + quantize-clean polygon
//! path, and the alloc-free value-dedup path #559 introduced.
//!
//! Two groups:
//! - `encode_polygon`: [`encode_polygon`] on synthetic rings under the
//!   `NODE_MAX_EDGES` cap (quantize to tile-integer space, noding sweep,
//!   pinch cleanup, orientation; #383/#461), plus the unclipped Antarctica
//!   ring, which is over the cap and so times the noding early-out.
//! - `layer_value_dedup`: [`LayerBuilder::add_feature`] +
//!   [`LayerBuilder::build`] over a feature set whose properties repeat
//!   heavily across features (the common case: a handful of distinct
//!   `highway`/`admin_level`-style values shared by thousands of rows) —
//!   the shape the #559 alloc-free `ScalarKey`/string dedup targets.
//!
//! Run with: cargo bench --package tylertoo-core --bench `mvt_encode`

#![allow(clippy::disallowed_methods, reason = "#870: shapes a test input")]

#[path = "support/fixtures.rs"]
mod fixtures;

use std::fs::File;
use std::hint::black_box;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use geo::{Coord, Geometry, LineString, Point, Polygon};
use tylertoo_core::internal::mvt::{encode_polygon, LayerBuilder, PropertyValue};
use tylertoo_core::internal::tile::TileBounds;

/// Path to the Antarctica polygon fixture (316k coords). Encoded unclipped,
/// its quantized ring stays far above `NODE_MAX_EDGES` (4096), so it times
/// the quantize/clean path with noding's over-cap early-out, not the sweep.
const ANTARCTICA_FIXTURE: &str = "../../tests/fixtures/realdata/antarctica-polygon.wkb";

fn load_antarctica_polygon() -> Option<Polygon<f64>> {
    let path = Path::new(ANTARCTICA_FIXTURE);
    if !path.exists() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut wkb_data = Vec::new();
    file.read_to_end(&mut wkb_data).ok()?;
    use geozero::ToGeo;
    match geozero::wkb::Wkb(wkb_data).to_geo().ok()? {
        Geometry::Polygon(p) => Some(p),
        _ => None,
    }
}

/// A polygon with N vertices approximating a circle, small enough to stay
/// under [`NODE_MAX_EDGES`] so the full noding sweep runs (not just the
/// cheap early-out).
fn generate_circle_polygon(n: usize, center: (f64, f64), radius: f64) -> Polygon<f64> {
    let mut coords: Vec<Coord<f64>> = Vec::with_capacity(n + 1);
    for i in 0..n {
        let angle = 2.0 * std::f64::consts::PI * (i as f64) / (n as f64);
        coords.push(Coord {
            x: center.0 + radius * angle.cos(),
            y: center.1 + radius * angle.sin(),
        });
    }
    coords.push(coords[0]);
    Polygon::new(LineString::new(coords), vec![])
}

fn bench_encode_polygon(c: &mut Criterion) {
    let mut group = c.benchmark_group("encode_polygon");
    // Hoisted: building the sink inside the timed closure charged its
    // allocation to every iteration (#773).
    let diag = tylertoo_core::internal::diagnostics::Diagnostics::default();
    group.measurement_time(Duration::from_secs(4));
    group.sample_size(30);

    let bounds = TileBounds::new(-67.5, -66.51, -56.25, -61.61);

    for size in [100usize, 1_000, 4_000] {
        let center = (
            (bounds.lng_min + bounds.lng_max) / 2.0,
            (bounds.lat_min + bounds.lat_max) / 2.0,
        );
        let poly = generate_circle_polygon(size, center, 20.0);
        group.throughput(Throughput::Elements(size as u64));
        group.bench_with_input(BenchmarkId::from_parameter(size), &poly, |b, poly| {
            b.iter(|| {
                black_box(encode_polygon(
                    black_box(poly),
                    black_box(&bounds),
                    4096,
                    &diag,
                ))
            });
        });
    }

    // One call took ~7 s until #759 (split_pinches re-sorted the ring after
    // every pinch), so this ran at 10 samples and was skipped under
    // CodSpeed. It is ~0.15 s now and runs everywhere.
    if let Some(poly) = load_antarctica_polygon() {
        let verts = poly.exterior().0.len() as u64;
        group.throughput(Throughput::Elements(verts));
        // Named for the over-cap early-out in `node_ring` (the noding sweep
        // itself is covered by the synthetic sizes above).
        group.bench_function("antarctica_316k_over_cap", |b| {
            b.iter(|| {
                black_box(encode_polygon(
                    black_box(&poly),
                    black_box(&bounds),
                    4096,
                    &diag,
                ))
            });
        });
    } else {
        fixtures::missing("mvt_encode", "antarctica-polygon.wkb");
    }

    group.finish();
}

/// One feature's property list, as `LayerBuilder::add_feature` takes it.
type Props = Vec<(String, PropertyValue)>;

/// A small pool of realistic repeated tag values (the common OSM/admin-data
/// shape: a handful of distinct strings/numbers shared by many features).
fn synthetic_properties(feature_idx: usize) -> Props {
    const HIGHWAYS: &[&str] = &["residential", "primary", "secondary", "service", "track"];
    const SURFACES: &[&str] = &["paved", "unpaved", "gravel"];
    vec![
        (
            "highway".to_string(),
            PropertyValue::String(HIGHWAYS[feature_idx % HIGHWAYS.len()].to_string()),
        ),
        (
            "surface".to_string(),
            PropertyValue::String(SURFACES[feature_idx % SURFACES.len()].to_string()),
        ),
        (
            "lanes".to_string(),
            PropertyValue::UInt((feature_idx % 5) as u64 + 1),
        ),
        (
            "oneway".to_string(),
            PropertyValue::Bool(feature_idx.is_multiple_of(3)),
        ),
        (
            "maxspeed".to_string(),
            PropertyValue::Double(30.0 + (feature_idx % 6) as f64 * 10.0),
        ),
    ]
}

fn bench_value_dedup(c: &mut Criterion) {
    let mut group = c.benchmark_group("layer_value_dedup");
    // Hoisted: building the sink inside the timed closure charged its
    // allocation to every iteration (#773).
    let diag = tylertoo_core::internal::diagnostics::Diagnostics::default();
    group.measurement_time(Duration::from_secs(4));
    group.sample_size(30);

    let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);

    for n in [1_000usize, 10_000] {
        // Geometries and property vectors are built once, outside the timed
        // loop, so the bench times `add_feature` + `build` (the dedup path)
        // rather than String/Vec construction.
        let features: Vec<(Geometry<f64>, Props)> = (0..n)
            .map(|i| {
                let geom = Geometry::Point(Point::new(
                    (i % 100) as f64 / 100.0 - 0.5,
                    (i / 100) as f64 / 100.0 - 0.5,
                ));
                (geom, synthetic_properties(i))
            })
            .collect();
        group.throughput(Throughput::Elements(n as u64));
        group.bench_with_input(BenchmarkId::from_parameter(n), &features, |b, features| {
            b.iter(|| {
                let mut builder = LayerBuilder::new("bench").with_extent(4096);
                for (i, (geom, props)) in features.iter().enumerate() {
                    builder.add_feature(Some(i as u64), geom, props, &bounds, &diag);
                }
                black_box(builder.build())
            });
        });
    }

    group.finish();
}

criterion_group!(benches, bench_encode_polygon, bench_value_dedup);
criterion_main!(benches);
