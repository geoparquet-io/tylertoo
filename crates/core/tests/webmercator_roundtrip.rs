//! EPSG:3857 input must survive the whole `convert -> export` chain (#519).
//!
//! #518 taught `detect_crs_from_kv` to read a GeoPandas-shaped
//! `{"type":"ProjectedCRS","name":"WGS 84 / Pseudo-Mercator","id":{"EPSG":3857}}`
//! PROJJSON as Web Mercator instead of lon/lat, so a 3857 file now *converts*.
//! But the overview writer built its output geometry field from
//! `GeometryType::new(Default::default())` — no geoarrow extension metadata —
//! so the overview's own `geo` JSON carried no `crs` key at all. Export then
//! read the overview as the GeoParquet default (EPSG:4326), fed metre
//! coordinates to the lon/lat tile grid, and every feature fell outside the
//! world: a successful, EMPTY archive. That is strictly worse than the loud
//! pre-#518 error.
//!
//! This test is the round trip nobody had: metres in, tiles out, features
//! where the map says they should be.
#![expect(
    clippy::disallowed_methods,
    reason = "#779: trusted fixture construction"
)] // #779: test code; reads and writes its own trusted fixtures

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use arrow_array::{ArrayRef, Float64Array, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use geo::{Coord, Geometry, LineString, Polygon};
use geoarrow::array::GeometryBuilder;
use geoarrow::datatypes::GeometryType;
use geoarrow_array::GeoArrowArray;
use geoparquet::writer::{
    GeoParquetRecordBatchEncoder, GeoParquetWriterEncoding, GeoParquetWriterOptionsBuilder,
};
use tylertoo_core::internal::archive_index::ArchiveIndex;
use tylertoo_core::internal::compression::{self, Compression};
use tylertoo_core::internal::diagnostics::Diagnostic;
use tylertoo_core::internal::overview::convert::{
    convert_to_overviews, ConvertOptions, ConvertReport, LevelPlan,
};
use tylertoo_core::internal::overview::export::{export_pmtiles, ExportOptions};
use tylertoo_io::test_support::ArrowWriter;

/// Half the Web Mercator world extent, in metres.
const WEBMERC_HALF_M: f64 = 20_037_508.342_789_244;

/// The lon/lat the fixture's features really sit at.
const LON: f64 = 10.0;
const LAT: f64 = 50.0;

/// lon/lat degrees -> EPSG:3857 metres (the inverse of what export must do).
fn lnglat_to_webmerc(lng: f64, lat: f64) -> (f64, f64) {
    let x = lng / 180.0 * WEBMERC_HALF_M;
    let lat = lat.clamp(-89.9, 89.9);
    let y = lat.to_radians().tan().asinh() / std::f64::consts::PI * WEBMERC_HALF_M;
    (x, y)
}

/// A square polygon of `half_deg` degrees around `(lon, lat)`, expressed in
/// EPSG:3857 metres.
fn webmerc_square(lon: f64, lat: f64, half_deg: f64) -> Geometry<f64> {
    let corners = [
        (lon - half_deg, lat - half_deg),
        (lon + half_deg, lat - half_deg),
        (lon + half_deg, lat + half_deg),
        (lon - half_deg, lat + half_deg),
        (lon - half_deg, lat - half_deg),
    ];
    let ring: Vec<Coord<f64>> = corners
        .iter()
        .map(|&(a, b)| {
            let (x, y) = lnglat_to_webmerc(a, b);
            Coord { x, y }
        })
        .collect();
    Geometry::Polygon(Polygon::new(LineString::from(ring), vec![]))
}

/// Write a GeoParquet file whose geometry column declares EPSG:3857 through
/// PROJJSON named "WGS 84 / Pseudo-Mercator" — the exact shape `GeoPandas`
/// writes, and the shape #518 was about.
fn write_pseudo_mercator_input(path: &Path, geoms: &[Geometry<f64>]) {
    let projjson = serde_json::json!({
        "type": "ProjectedCRS",
        "name": "WGS 84 / Pseudo-Mercator",
        "id": { "authority": "EPSG", "code": 3857 }
    });
    write_input(
        path,
        geoms,
        geoarrow::datatypes::Crs::from_projjson(projjson),
    );
}

/// Write `geoms` to a GeoParquet file that declares `crs`; the default is
/// GeoParquet's own, lon/lat.
fn write_input(path: &Path, geoms: &[Geometry<f64>], crs: geoarrow::datatypes::Crs) {
    let md = geoarrow::datatypes::Metadata::new(crs, None);
    let typ = GeometryType::new(Arc::new(md));
    let mut b = GeometryBuilder::new(typ).with_prefer_multi(false);
    b.extend_from_iter(geoms.iter().map(Some));
    let geom_arr = b.finish();
    let geom_field = geom_arr.data_type().to_field("geometry", true);

    let n = geoms.len();
    let id = Int64Array::from((0..n as i64).collect::<Vec<_>>());
    let rank = Float64Array::from((0..n).map(|i| (n - i) as f64).collect::<Vec<_>>());
    let schema = Arc::new(Schema::new(vec![
        Arc::new(Field::new("id", DataType::Int64, false)),
        Arc::new(Field::new("rank", DataType::Float64, false)),
        Arc::new(geom_field),
    ]));
    let columns: Vec<ArrayRef> = vec![Arc::new(id), Arc::new(rank), geom_arr.to_array_ref()];
    let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();

    let gpq_options = GeoParquetWriterOptionsBuilder::default()
        .set_encoding(GeoParquetWriterEncoding::WKB)
        .set_generate_covering(true)
        .build();
    let mut encoder = GeoParquetRecordBatchEncoder::try_new(&schema, &gpq_options).unwrap();
    let target_schema = encoder.target_schema();
    let file = std::fs::File::create(path).unwrap();
    let mut writer = ArrowWriter::try_new(file, target_schema, None).unwrap();
    writer
        .write(&encoder.encode_record_batch(&batch).unwrap())
        .unwrap();
    writer.append_key_value_metadata(encoder.into_keyvalue().unwrap());
    writer.close().unwrap();
}

/// The `crs` the overview file's own `geo` metadata declares, as a string
/// (PROJJSON re-serialized, or the authority code), or `None` when the key is
/// absent — which GeoParquet defines to mean OGC:CRS84 and is exactly the
/// silent lie this test exists to catch.
fn overview_declared_crs(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).unwrap();
    let reader = tylertoo_io::read_parquet_metadata(&file).unwrap();
    let kv = reader
        .file_metadata()
        .key_value_metadata()?
        .iter()
        .find(|kv| kv.key.eq_ignore_ascii_case("geo"))?
        .value
        .clone()?;
    let v: serde_json::Value = serde_json::from_str(&kv).unwrap();
    let crs = v.get("columns")?.get("geometry")?.get("crs")?;
    if crs.is_null() {
        return None;
    }
    Some(crs.to_string())
}

#[test]
fn webmercator_input_round_trips_through_convert_and_export() {
    use tylertoo_core::internal::decode::{decode_pmtiles, DecodeOptions};
    use tylertoo_core::internal::pmtiles_writer::Header;

    let geoms: Vec<Geometry<f64>> = (0..8)
        .map(|i| {
            webmerc_square(
                LON + i as f64 * 0.05,
                LAT + i as f64 * 0.05,
                0.02 + i as f64 * 0.005,
            )
        })
        .collect();

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    let overview = dir.path().join("ov.parquet");
    let archive = dir.path().join("out.pmtiles");
    write_pseudo_mercator_input(&input, &geoms);

    convert_to_overviews(
        &input,
        &overview,
        &ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
            min_zoom: 4,
            max_zoom: 8,
        }),
    )
    .expect("a Pseudo-Mercator input must convert");

    // (1) The overview must not forget the CRS on the way out. Without this
    //     the export below reads metres as degrees.
    let declared = overview_declared_crs(&overview);
    assert!(
        declared
            .as_deref()
            .is_some_and(|s| s.contains("3857") || s.to_uppercase().contains("PSEUDO-MERCATOR")),
        "the overview must carry the input's EPSG:3857 CRS in its `geo` metadata, \
         got {declared:?}"
    );

    export_pmtiles(&overview, &archive, &ExportOptions::default()).expect("export");

    // (2) Non-empty archive.
    let bytes = std::fs::read(&archive).unwrap();
    let header = Header::from_bytes(&bytes).unwrap();
    assert!(
        header.addressed_tiles_count > 0,
        "exporting a Web Mercator overview produced an EMPTY archive \
         (addressed_tiles_count = 0)"
    );

    // (3) Correct geographic placement: decode the archive back to lon/lat and
    //     check the features landed where the fixture put them.
    let decoded = dir.path().join("decoded.parquet");
    let report = decode_pmtiles(&archive, &decoded, &DecodeOptions::default()).expect("decode");
    assert!(
        report.features_written > 0,
        "archive decoded to zero features"
    );

    let (lon_min, lat_min, lon_max, lat_max) = decoded_bounds(&decoded);
    assert!(
        (lon_min - LON).abs() < 1.0 && (lon_max - LON).abs() < 1.5,
        "decoded longitudes {lon_min}..{lon_max} are not near {LON} — \
         metres were almost certainly read as degrees"
    );
    assert!(
        (lat_min - LAT).abs() < 1.0 && (lat_max - LAT).abs() < 1.5,
        "decoded latitudes {lat_min}..{lat_max} are not near {LAT}"
    );
}

/// lon/lat bounds of every vertex in a decoded GeoParquet file.
fn decoded_bounds(path: &Path) -> (f64, f64, f64, f64) {
    use geo::BoundingRect;
    use geoarrow::array::from_arrow_array;
    use tylertoo_core::internal::batch_processor::extract_geometries_from_array;
    use tylertoo_io::open_parquet;

    let file = std::fs::File::open(path).unwrap();
    let builder = open_parquet(file).unwrap();
    let schema = builder.schema().clone();
    let gidx = schema.index_of("geometry").unwrap();
    let gfield = schema.field(gidx).clone();
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for batch in builder.build().unwrap() {
        let batch = batch.unwrap();
        let arr = from_arrow_array(batch.column(gidx).as_ref(), &gfield).unwrap();
        let mut geoms: Vec<Geometry<f64>> = Vec::new();
        extract_geometries_from_array(
            arr.as_ref(),
            &mut geoms,
            &tylertoo_core::internal::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        for g in &geoms {
            if let Some(r) = g.bounding_rect() {
                x0 = x0.min(r.min().x);
                y0 = y0.min(r.min().y);
                x1 = x1.max(r.max().x);
                y1 = y1.max(r.max().y);
            }
        }
    }
    (x0, y0, x1, y1)
}

/// `write_input`'s 3857 twin of lon/lat `geoms`, projected as convert does.
fn write_mercator_twin(path: &Path, geoms: &[Geometry<f64>]) {
    use geo::MapCoords;
    let twin: Vec<_> = geoms
        .iter()
        .map(|g| g.map_coords(|c| lnglat_to_webmerc(c.x, c.y).into()))
        .collect();
    write_pseudo_mercator_input(path, &twin);
}

/// Convert `input` to `dir/ov.parquet`, and that to `dir/out.pmtiles`.
fn tile(dir: &Path, input: &Path, zooms: (u8, u8)) -> ConvertReport {
    let options = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: zooms.0,
        max_zoom: zooms.1,
    });
    let report = convert_to_overviews(input, dir.join("ov.parquet"), &options).unwrap();
    export_pmtiles(
        dir.join("ov.parquet"),
        dir.join("out.pmtiles"),
        &ExportOptions::default(),
    )
    .unwrap();
    report
}

fn tiles_of(path: &Path) -> BTreeMap<(u8, u32, u32), Vec<u8>> {
    let index = ArchiveIndex::open(path).unwrap();
    index
        .tiles()
        .map(|tile| {
            let tile = tile.unwrap();
            let bytes = index.read_range(tile.range).unwrap();
            ((tile.z, tile.x, tile.y), bytes)
        })
        .collect()
}

/// The `id` property of every feature in a stored tile.
fn tile_ids(tile: &[u8]) -> Vec<i64> {
    use prost::Message;
    let raw = compression::decompress(tile, Compression::Gzip).unwrap();
    let tile = tylertoo_core::internal::vector_tile::Tile::decode(raw.as_slice()).unwrap();
    let mut ids = Vec::new();
    for layer in &tile.layers {
        let key = layer.keys.iter().position(|k| k == "id").unwrap() as u32;
        for f in &layer.features {
            let tag = f
                .tags
                .as_chunks::<2>()
                .0
                .iter()
                .find(|t| t[0] == key)
                .unwrap();
            let v = &layer.values[tag[1] as usize];
            ids.push(
                v.int_value
                    .or(v.sint_value)
                    .unwrap_or_else(|| v.uint_value.unwrap() as i64),
            );
        }
    }
    ids
}

/// Convert's sizes are Web Mercator meters whatever the input stores (#870):
/// at 62N a lon/lat grid is 2.1 times too tall, so a lon/lat file and its
/// EPSG:3857 twin made different coarse tiles.
#[test]
fn a_lonlat_file_and_its_mercator_twin_make_the_same_tiles() {
    // Small squares for the placeholder dither and the grids, and a road per
    // row in two halves for the coalescer.
    let mut geoms = Vec::new();
    for i in 0..40 {
        for j in 0..40 {
            let (x, y) = (24.0 + f64::from(i) * 0.02, 61.5 + f64::from(j) * 0.013);
            geoms.push(Geometry::Polygon(
                geo::Rect::new((x, y), (x + 0.009, y + 0.006)).to_polygon(),
            ));
        }
        let y = 61.4 + f64::from(i) * 0.017;
        for half in [0.0, 0.5] {
            let road: Vec<(f64, f64)> = (0..=25)
                .map(|k| {
                    let k = f64::from(k);
                    (
                        23.5 + half + k * 0.02,
                        y + (k * 0.7 + half * 17.5).sin() * 0.004,
                    )
                })
                .collect();
            geoms.push(Geometry::LineString(road.into()));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    for d in [&a, &b] {
        std::fs::create_dir(d).unwrap();
    }
    write_input(&a.join("in.parquet"), &geoms, Default::default());
    write_mercator_twin(&b.join("in.parquet"), &geoms);
    let left = tile(&a, &a.join("in.parquet"), (4, 11));
    let right = tile(&b, &b.join("in.parquet"), (4, 11));
    let counts = |r: &ConvertReport| r.levels.iter().map(|l| l.feature_count).collect::<Vec<_>>();
    assert_eq!(counts(&left), counts(&right));
    let (left, right) = (
        tiles_of(&a.join("out.pmtiles")),
        tiles_of(&b.join("out.pmtiles")),
    );
    assert!(left.len() > 100, "{}", left.len());
    for (k, tile) in &left {
        assert!(right.get(k) == Some(tile), "tile {k:?} differs");
    }
    assert_eq!(left.len(), right.len());

    // Each overview keeps its input's coordinates, and declares their CRS:
    // GeoParquet takes a column without one for lon/lat.
    assert_eq!(overview_declared_crs(&a.join("ov.parquet")), None);
    let declared = overview_declared_crs(&b.join("ov.parquet")).expect("a declared CRS");
    assert!(declared.contains("3857"), "{declared}");
}

/// Data past 85.05N and across the date line is kept, and told apart from
/// data that cannot be tiled, the same way in both CRSs (#870).
#[test]
fn polar_and_date_line_features_survive_in_both_crss() {
    let rect = |x0: f64, y0: f64, x1: f64, y1: f64| {
        Geometry::Polygon(geo::Rect::new((x0, y0), (x1, y1)).to_polygon())
    };
    // Only the first lies wholly past the edge of the square world.
    let geoms = [
        rect(10.0, 86.0, 40.0, 88.0),
        Geometry::Polygon(Polygon::new(
            LineString::from(vec![
                (60.0, 80.0),
                (100.0, 80.0),
                (80.0, 88.0),
                (60.0, 80.0),
            ]),
            vec![],
        )),
        rect(120.0, 80.0, 150.0, 90.0),
        rect(170.0, 10.0, 190.0, 20.0),
        rect(-190.0, -20.0, -170.0, -10.0),
        rect(175.0, 30.0, 180.0, 40.0),
        rect(-180.0, 30.0, -175.0, 40.0),
        rect(340.0, 50.0, 350.0, 60.0),
        rect(-180.0, -5.0, 180.0, 5.0),
        rect(-10.0, 80.0, 10.0, 85.051_128_779_806_6),
    ];
    let mut reports = Vec::new();
    for mercator in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        if mercator {
            write_mercator_twin(&input, &geoms);
        } else {
            write_input(&input, &geoms, Default::default());
        }
        let report = tile(dir.path(), &input, (0, 4));
        let losses: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| {
                matches!(
                    d,
                    Diagnostic::OutOfRange { .. } | Diagnostic::Unprojectable { .. }
                )
            })
            .map(ToString::to_string)
            .collect();
        assert_eq!(losses.len(), 1, "mercator={mercator}: {losses:?}");
        assert!(
            losses[0].starts_with('1'),
            "mercator={mercator}: {losses:?}"
        );

        let mut ids: Vec<i64> = Vec::new();
        for ((z, ..), tile) in tiles_of(&dir.path().join("out.pmtiles")) {
            if z == 4 {
                ids.extend(tile_ids(&tile));
            }
        }
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids, (1..10).collect::<Vec<i64>>(), "mercator={mercator}");
        reports.push(tiles_of(&dir.path().join("out.pmtiles")));
    }
    assert!(reports[0] == reports[1], "the twins' tiles differ");
}
