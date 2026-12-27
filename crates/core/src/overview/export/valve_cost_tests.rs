//! Coarse-tile work guards for sparse and heavily overlapping polygons.
use std::time::Instant;

use geo::{LineString, Polygon};

use super::*;
use crate::valve_counter::{self, Counts};

/// Inputs and worker threads belong to the collector, outside this encode
/// ledger. Like `encode_cost_tests`, dhat requires nextest process isolation.
#[cfg(feature = "dhat-heap")]
#[test]
fn valve_encode_peak_live_bytes_matches_price() {
    valve_encode_ledger(
        "squares",
        square_members(100_000, true),
        (10_000_525_575_992_102_258, Some(1_309_880_097_083_469_923)),
    );
}

#[cfg(feature = "dhat-heap")]
#[test]
fn valve_encode_peak_live_bytes_matches_price_vertex_heavy() {
    valve_encode_ledger(
        "vertex-heavy",
        vertex_heavy_members(100_000),
        (10_242_239_287_657_011_044, Some(1_119_876_145_616_845_285)),
    );
}

#[cfg(feature = "dhat-heap")]
fn valve_encode_ledger(fixture: &str, mut members: Vec<Member>, expected: (u64, Option<u64>)) {
    if std::env::var_os("NEXTEST_EXECUTION_MODE").as_deref()
        != Some(std::ffi::OsStr::new("process-per-test"))
    {
        eprintln!("skipped: the dhat peak requires nextest process-per-test mode");
        return;
    }
    let rows = members.len();
    let opts = ExportOptions {
        tile_size_limit: Some(rows * 2),
        compressed_tile_size_limit: Some(rows / 2),
        ..Default::default()
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let (peak, passes, dropped, fingerprints) = pool.install(|| {
        let profiler = dhat::Profiler::builder().testing().build();
        let mvt = encode_tile_layers(
            &test_gzip_cache(),
            &mut members,
            &tile_box(TileCoord::new(0, 0, 0)),
            &TileEncoding::single(&opts),
            &[],
            &mut FillTally::default(),
            &crate::diagnostics::Diagnostics::default(),
        );
        let measured = (
            dhat::HeapStats::get().max_bytes,
            mvt.valve.passes,
            mvt.valve.dropped,
            byte_fingerprints(&mvt),
        );
        drop(mvt);
        drop(profiler);
        measured
    });
    let gzip_charge = crate::compression::tile_gzip::PAYLOAD_SLICE_BYTES
        * crate::compression::tile_gzip::PAYLOAD_SLICES;
    let estimate = rows as u64 * VALVE_TRANSIENT_BYTES_PER_MEMBER + gzip_charge as u64;
    eprintln!(
        "valve ledger: fixture={fixture} members={rows} peak={peak} \
         peak_per_member={} estimate={estimate} \
         valve_price={VALVE_TRANSIENT_BYTES_PER_MEMBER} gzip_charge={gzip_charge} \
         passes={passes} fingerprints={fingerprints:?}",
        peak as f64 / rows as f64,
    );
    assert!(passes >= 2, "fixture must exercise merging");
    assert_eq!(dropped, 0);
    // Both the raw and gzip bytes must stay exact. Pinned again for #922: these
    // tiles are now drawn on a coarser grid as they merge.
    assert_eq!(fingerprints, expected);
    assert!(
        (estimate * 9 / 20..=estimate * 5 / 4).contains(&(peak as u64)),
        "valve encode peak={peak} estimate={estimate}: expected 0.45–1.25 × estimate"
    );
}

/// Deterministic overlapping, jittered-radius rings with 39 distinct vertices
/// plus closure. The 24-unit diameter retains detail after z0 quantization.
#[cfg(feature = "dhat-heap")]
fn vertex_heavy_members(rows: usize) -> Vec<Member> {
    let side = (rows as f64).sqrt().ceil() as usize;
    let mut members = square_members(rows, true);
    for (i, m) in members.iter_mut().enumerate() {
        let x = 128.0 + (i % side) as f64 * 0.4;
        let y = 128.0 + (i / side) as f64 * 0.4;
        let mut ring: Vec<_> = (0..39)
            .map(|j| {
                let angle = std::f64::consts::TAU * j as f64 / 39.0;
                let radius = 10.0 + 2.0 * (7.0 * angle + i as f64 * 0.01).sin();
                let x = x + radius * angle.cos();
                let y = y + radius * angle.sin();
                unproject(x, y)
            })
            .collect();
        ring.push(ring[0]);
        m.geom = Geometry::Polygon(Polygon::new(LineString::from(ring), Vec::new()));
    }
    members
}

#[test]
fn valve_price_narrows_only_when_the_wave_or_group_does_not_fit() {
    let opts = ExportOptions::default();
    assert!(valve_merges(&opts));
    let base = member_resident_bytes(100, 2);
    let merged = export_member_resident_bytes(base, &opts);
    assert_eq!(merged, base + VALVE_TRANSIENT_BYTES_PER_MEMBER);
    assert_eq!(export_member_resident_bytes(u64::MAX, &opts), u64::MAX);
    for disabled in [
        ExportOptions {
            size_valve: SizeValve::Drop,
            ..opts.clone()
        },
        ExportOptions {
            tile_size_limit: None,
            compressed_tile_size_limit: None,
            ..opts.clone()
        },
        ExportOptions {
            tile_size_limit: Some(0),
            compressed_tile_size_limit: Some(0),
            ..opts.clone()
        },
    ] {
        assert_eq!(export_member_resident_bytes(base, &disabled), base);
    }
    let partitions = [Partition {
        key_lo: 0,
        key_hi: 0,
        bbox: PruneRegion::of(TileBounds::new(0.0, 0.0, 0.0, 0.0)),
        members: 100_000,
    }];
    let price = |bytes| Some(MemberPrice::flat(bytes));
    let cap = |bytes, budget: &MemoryBudget| {
        let affordable = memory_safe_wave_members(price(bytes), 0, MemoryProfile::Auto, budget);
        level_group_member_cap(8, 100_000, Some(bytes), affordable, MemoryProfile::Auto)
    };
    // The widest wave a level of eight such partitions cuts into at
    // ceiling 8 (#876).
    let wave = |bytes, budget: &MemoryBudget| {
        let eight = (0..8)
            .map(|k| Partition {
                key_lo: k,
                key_hi: k,
                bbox: PruneRegion::of(TileBounds::new(0.0, 0.0, 0.0, 0.0)),
                members: partitions[0].members,
            })
            .collect();
        let cap = memory_safe_wave_members(price(bytes), 0, MemoryProfile::Auto, budget);
        LevelPlan::cut(0, eight, 8, cap).widest_wave()
    };
    let tight = MemoryBudget::with_available(Some(1024 * 1024 * 1024));
    assert!(cap(merged, &tight) < cap(base, &tight));
    assert!(wave(merged, &tight) < wave(base, &tight));
    let roomy = MemoryBudget::with_available(Some(123 * 1024 * 1024 * 1024));
    // Room for both: neither falls below one full wave.
    assert!(cap(base, &roomy) >= 800_000);
    assert_eq!(wave(merged, &roomy), wave(base, &roomy));
    assert_eq!(cap(merged, &roomy), 800_000);
    assert_eq!(wave(merged, &roomy), 8);
}

#[test]
fn valve_price_keeps_preflight_threshold_and_prices_the_wave() {
    let opts = ExportOptions::default();
    assert!(valve_merges(&opts));
    let base = member_resident_bytes(100, 2);
    let merged = export_member_resident_bytes(base, &opts);
    let scans = [LevelScan {
        feature_count: 100_000,
        bounds: None,
        tile_counts: BTreeMap::from([(tile_key(0, 0, 0), 100_000)]),
    }];
    let budget = MemoryBudget::with_available(Some(1024 * 1024 * 1024));
    let plan = |limit_bytes| {
        plan_levels(
            &scans,
            &[0],
            &PartitionBudget {
                partition_target: 100_000,
                ceiling_wave: 8,
                auto_wave: true,
                member: Some(MemberPrice::flat(merged)),
                fit_member_bytes: Some(base),
                profile: MemoryProfile::Auto,
                budget,
                fit_limit: Some(MemoryLimit {
                    bytes: limit_bytes,
                    source: MemoryLimitSource::CgroupMax,
                }),
            },
        )
    };
    let plans = plan(base * 100_000).expect("the pre-valve refusal price must still fit");
    let cap = |bytes| {
        memory_safe_wave_members(
            Some(MemberPrice::flat(bytes)),
            0,
            MemoryProfile::Auto,
            &budget,
        )
    };
    assert_eq!(
        plans[0].wave_starts,
        cut_waves(&plans[0].partitions, 8, cap(merged)).0
    );
    assert!(cap(merged) < cap(base), "the valve price narrows the wave");
    assert!(matches!(
        plan(base * 100_000 - 1),
        Err(ExportError::TileExceedsMemory { .. })
    ));
}

fn byte_fingerprints(mvt: &TileMvt) -> (u64, Option<u64>) {
    use xxhash_rust::xxh3::xxh3_64;
    (xxh3_64(&mvt.data), mvt.gzip.as_ref().map(|g| xxh3_64(g)))
}

/// Fixed-seed, jittered parcels in one z0 tile. Coordinates are chosen in tile
/// space then unprojected, so they survive default 4096-unit quantization.
/// Most are disjoint; every eighth column shares an edge with its neighbour.
/// The slow million-row case packs more finely, but still above one tile unit.
fn dense_members(rows: usize) -> Vec<Member> {
    square_members(rows, false)
}

/// A z0 tile-unit position on the export's plane.
fn unproject(x: f64, y: f64) -> (f64, f64) {
    ((x / 4096.0 - 0.5) * WORLD, (0.5 - y / 4096.0) * WORLD)
}

fn square_members(rows: usize, overlapping: bool) -> Vec<Member> {
    let side = (rows as f64).sqrt().ceil() as usize;
    let step = if overlapping {
        0.4
    } else {
        3800.0 / side as f64
    };
    let mut seed = 0x0075_8779_dead_beef_u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / ((1u64 << 53) as f64)
    };
    let geoms: Vec<Geometry<f64>> = (0..rows)
        .map(|i| {
            let (col, row) = (i % side, i / side);
            let x = 128.0 + col as f64 * step + if overlapping { 0.2 * random() } else { 0.0 };
            let y = 128.0 + row as f64 * step + if overlapping { 0.2 * random() } else { 0.0 };
            let width = if overlapping {
                4.0
            } else if col % 8 == 0 {
                step
            } else {
                step * (0.55 + 0.25 * random())
            };
            let height = if overlapping {
                width
            } else {
                step * (0.55 + 0.25 * random())
            };
            Geometry::Polygon(Polygon::new(
                LineString::from(vec![
                    unproject(x, y),
                    unproject(x + width, y),
                    unproject(x + width, y + height),
                    unproject(x, y + height),
                    unproject(x, y),
                ]),
                Vec::new(),
            ))
        })
        .collect();
    let parcel_key: Arc<str> = Arc::from("parcel");
    let class_key: Arc<str> = Arc::from("class");
    geoms
        .into_iter()
        .enumerate()
        .map(|(i, geom)| Member {
            key: tile_key(0, 0, 0),
            seq: i as u64,
            rank: point_rank(i as u64),
            bbox: GapBox::of(&geom),
            geom,
            props: SharedProps::new(vec![
                (Arc::clone(&parcel_key), PropertyValue::UInt(i as u64)),
                (
                    Arc::clone(&class_key),
                    PropertyValue::String("field".to_owned()),
                ),
            ]),
            id: Some(i as u64),
            layer: 0,
        })
        .collect()
}

fn check_work(rows: usize) {
    let start = Instant::now();
    let (mvt, counts) = valve_counter::measure(|| {
        let members = dense_members(rows);
        let opts = ExportOptions {
            tile_size_limit: Some(rows * 20),
            compressed_tile_size_limit: Some(rows * 6),
            ..Default::default()
        };
        assert_eq!(opts.size_valve, SizeValve::Merge);
        encode_tile(
            &test_gzip_cache(),
            &members,
            &tile_box(TileCoord::new(0, 0, 0)),
            &opts,
            &[],
            &mut FillTally::default(),
            &crate::diagnostics::Diagnostics::default(),
        )
    });
    eprintln!(
        "valve_work rows={rows} passes={} merged={} dropped={} features={} raw={} gzip={:?} elapsed={:?}\n{counts:#?}",
        mvt.valve.passes, mvt.valve.merged, mvt.valve.dropped, mvt.features,
        mvt.data.len(), mvt.gzip.as_ref().map(|g| g.len()), start.elapsed(),
    );
    eprintln!(
        "valve_work rows={rows} byte fingerprints: {:?}",
        byte_fingerprints(&mvt)
    );
    assert!(
        (2..=4).contains(&mvt.valve.passes),
        "fixture must exercise 2–4 passes: {counts:#?}"
    );
    assert_eq!(
        mvt.valve.dropped, 0,
        "fixture must exercise merging: {counts:#?}"
    );
    assert_budgets(rows, mvt.valve.passes as usize, &counts);
}

fn assert_budgets(rows: usize, passes: usize, c: &Counts) {
    let mut failures = Vec::new();
    // The first pass merges nothing here, so the second goes back to the
    // source once more; every later one starts from what the last one drew.
    if c.rings_quantized > 2 * rows {
        failures.push("quantization is repeated: a pass went back to the source");
    }
    if c.gap_rows != rows || c.coalesce_calls != passes {
        failures.push("unexpected row measurement or coalescing work");
    }
    // Input order is the draw order here. Allow one initial normalization;
    // coalescing emits an ordered subsequence, so later passes can carry
    // that order forward without sorting every survivor again.
    if c.draw_sorts > 1 || c.draw_elements > rows {
        failures.push("draw order is sorted again after an order-preserving pass");
    }
    assert!(
        failures.is_empty(),
        "{}\nall counters: {c:#?}",
        failures.join("; ")
    );
}

#[test]
fn valve_work_per_pass_is_bounded() {
    check_work(100_000);
}

/// Hundreds of box neighbours per part exceed the stored-pair cap. The
/// quantized geometry must survive that cap, and connected parts need no
/// further exact interaction tests within the same component.
#[test]
fn valve_work_overlapping_parts_is_bounded() {
    let rows = 50_000;
    let start = Instant::now();
    let (mvt, c) = valve_counter::measure(|| {
        let members = square_members(rows, true);
        encode_tile(
            &test_gzip_cache(),
            &members,
            &tile_box(TileCoord::new(0, 0, 0)),
            &ExportOptions {
                tile_size_limit: Some(rows * 2),
                compressed_tile_size_limit: Some(rows / 2),
                ..Default::default()
            },
            &[],
            &mut FillTally::default(),
            &crate::diagnostics::Diagnostics::default(),
        )
    });
    eprintln!(
        "valve_work overlapping rows={rows} passes={} merged={} dropped={} raw={} gzip={:?} elapsed={:?}\n{c:#?}",
        mvt.valve.passes, mvt.valve.merged, mvt.valve.dropped,
        mvt.data.len(), mvt.gzip.as_ref().map(|g| g.len()), start.elapsed(),
    );
    eprintln!(
        "valve_work overlapping rows={rows} byte fingerprints: {:?}",
        byte_fingerprints(&mvt)
    );
    assert!(mvt.valve.passes >= 2, "fixture must exercise merging");
    assert_eq!(mvt.valve.dropped, 0);
    assert!(
        c.rings_quantized <= 3 * rows
            && c.parts_interact <= 2 * rows
            // One for each 256 features unioned at once.
            && c.part_sweeps <= rows / 128
            && c.draw_elements <= 2 * rows,
        "dense tile exceeded work budgets: {c:#?}"
    );
}

/// A tile's features in draw order: tags, and vertices in no order, since a
/// later pass joins what an earlier one drew and not the source's parts.
fn drawn_features(mvt: &TileMvt) -> Vec<impl PartialEq + std::fmt::Debug> {
    let tile = <crate::vector_tile::Tile as prost::Message>::decode(&mvt.data[..]).unwrap();
    let features = tile.layers.into_iter().flat_map(|l| l.features);
    features
        .map(|f| {
            let mut coords = super::tests::decode_coords(&f.geometry);
            coords.sort_unstable();
            (f.tags, coords)
        })
        .collect()
}

/// #922: on a coarser grid the squares nothing merged stay as specks, as the
/// merged ones beside them do.
#[test]
fn an_unmerged_polygon_that_collapses_on_a_coarser_grid_stays() {
    let mut members = dense_members(1);
    let side = 2.0 * WORLD / 4096.0;
    members[0].geom = geo::Rect::new((0.0, 0.0), (side, side)).to_polygon().into();
    let ordered: Vec<&Member> = members.iter().collect();
    let merged = coalesce_valve::coalesce_members(&ordered, None, 0);
    let tb = tile_box(TileCoord::new(0, 0, 0));
    let diagnostics = crate::diagnostics::Diagnostics::default();
    let drawn = Drawn::draw(None, &merged, (&tb, 4096), &diagnostics);
    let coarse = Drawn::draw(Some(&drawn), &merged, (&tb, 1024), &diagnostics);
    assert!(matches!(
        coarse.of(&merged[0], 1024),
        crate::mvt::EncodedFeatureGeometry::Parts(_)
    ));
}

/// A collection's polygons and lines stay apart when the valve redraws it.
#[test]
fn a_collection_keeps_its_kinds_when_redrawn() {
    let mut members = dense_members(1);
    let square = geo::Rect::new((0.0, 0.0), (WORLD / 64.0, WORLD / 64.0)).to_polygon();
    let line = geo::LineString::from(vec![(0.0, 0.0), (-WORLD / 64.0, WORLD / 32.0)]);
    members[0].geom = geo::Geometry::GeometryCollection(geo::GeometryCollection(vec![
        square.into(),
        line.into(),
    ]));
    let ordered: Vec<&Member> = members.iter().collect();
    let merged = coalesce_valve::coalesce_members(&ordered, None, 0);
    let tb = tile_box(TileCoord::new(0, 0, 0));
    let diagnostics = crate::diagnostics::Diagnostics::default();
    let drawn = Drawn::draw(None, &merged, (&tb, 4096), &diagnostics);
    for extent in [4096, 8192] {
        let crate::mvt::EncodedFeatureGeometry::Parts(parts) = drawn.of(&merged[0], extent) else {
            panic!("nothing drawn");
        };
        assert_eq!(parts.len(), 2, "at {extent}: {parts:?}");
    }
}

/// The total length of the lines of a tile, in shares of its side.
fn line_length(mvt: &TileMvt) -> f64 {
    let tile = <crate::vector_tile::Tile as prost::Message>::decode(&mvt.data[..]).unwrap();
    let mut sum = 0.0;
    for layer in tile.layers {
        let extent = f64::from(layer.extent());
        let line = crate::vector_tile::tile::GeomType::Linestring;
        for f in layer.features.iter().filter(|f| f.r#type() == line) {
            let mut words = f.geometry.iter().copied();
            while let Some(command) = words.next() {
                for _ in 0..command >> 3 {
                    let mut step = || f64::from(crate::mvt::zigzag_decode(words.next().unwrap()));
                    let step = step().hypot(step());
                    // Only a move leaves no line.
                    sum += if command & 7 == 1 { 0.0 } else { step / extent };
                }
            }
        }
    }
    sum
}

/// A tile that merging cannot make fit keeps every line it has, as one feature
/// over the limit if it comes to that, whether polygons lie beside them or not.
#[test]
fn an_oversized_tile_keeps_the_length_of_its_lines() {
    let unit = WORLD / 4096.0;
    for polygons in [0, 1] {
        let mut members = dense_members(3_000);
        for (i, m) in members.iter_mut().enumerate() {
            let (x, y) = ((i % 60) as f64 * 64.0, (i / 60) as f64 * 64.0);
            let at = |dx: f64, dy: f64| geo::coord! { x: (x + dx - 2000.0) * unit, y: (y + dy - 2000.0) * unit };
            m.geom = if i % 3 < polygons {
                geo::Rect::new(at(4.0, 4.0), at(36.0, 36.0))
                    .to_polygon()
                    .into()
            } else {
                geo::LineString::new(vec![at(0.0, 0.0), at(16.0, 48.0), at(48.0, 8.0)]).into()
            };
            m.bbox = GapBox::of(&m.geom);
        }
        let tile = |limit| {
            encode_tile(
                &test_gzip_cache(),
                &members,
                &tile_box(TileCoord::new(0, 0, 0)),
                &ExportOptions {
                    tile_size_limit: limit,
                    compressed_tile_size_limit: None,
                    ..Default::default()
                },
                &[],
                &mut FillTally::default(),
                &crate::diagnostics::Diagnostics::default(),
            )
        };
        let all = line_length(&tile(None));
        assert!(all > 10.0);
        for limit in [60_000, 50_000, 40_000, 34_000, 30_000, 10_000] {
            let mvt = tile(Some(limit));
            let kept = line_length(&mvt) / all;
            assert!(
                kept > 0.98,
                "{polygons} in 3 at {limit}: {kept} {:?}",
                mvt.valve
            );
            if polygons == 0 && limit >= 30_000 {
                assert_eq!(mvt.valve.reduced_extent, None);
            }
            if polygons == 0 && limit == 10_000 {
                assert_eq!((mvt.features, mvt.valve.dropped), (1, 0));
                assert!(mvt.valve.over_limit_merged, "{:?}", mvt.valve);
            }
        }
    }
}

/// Long lines that cross, whose tags are little of the tile: only as many are
/// joined as have to be, on the grid they had (#922).
#[test]
fn crossing_lines_join_no_further_than_the_limit_asks() {
    let unit = WORLD / 4096.0;
    let mut members = dense_members(400);
    for (i, m) in members.iter_mut().enumerate() {
        let (x, y) = (i * i * 37 % 3_600, i * i * 91 % 3_600);
        let at = |k: usize| {
            geo::coord! {
                x: ((x + k * 10) as f64 - 2000.0) * unit,
                y: ((y + k * k * (i % 13 + 1) % 400) as f64 - 2000.0) * unit,
            }
        };
        m.geom = geo::LineString::new((0..40).map(at).collect()).into();
        m.bbox = GapBox::of(&m.geom);
    }
    let tile = |limit| {
        encode_tile(
            &test_gzip_cache(),
            &members,
            &tile_box(TileCoord::new(0, 0, 0)),
            &ExportOptions {
                tile_size_limit: limit,
                compressed_tile_size_limit: None,
                ..Default::default()
            },
            &[],
            &mut FillTally::default(),
            &crate::diagnostics::Diagnostics::default(),
        )
    };
    let all = tile(None);
    // Of the tile, what the tags of 100 features take.
    let limit = all.data.len() - (all.data.len() - tile(Some(1)).data.len()) / 4;
    let mvt = tile(Some(limit));
    assert!(mvt.features > 100, "{} {:?}", mvt.features, mvt.valve);
    assert_eq!(mvt.valve.reduced_extent, None);
    assert!((line_length(&mvt) / line_length(&all) - 1.0).abs() < 1e-9);
}

/// `rows` squares apart from one another and a point for each, a tile that
/// merging cannot make fit.
fn squares_and_points(rows: usize) -> Vec<Member> {
    let unit = WORLD / 4096.0;
    let mut members = dense_members(2 * rows);
    for (i, m) in members.iter_mut().enumerate() {
        let (x, y) = ((i / 2 % 60) as f64 * 64.0, (i / 120) as f64 * 64.0);
        let at = |d: f64| geo::coord! { x: (x + d - 2000.0) * unit, y: (y + d - 2000.0) * unit };
        (m.geom, m.bbox) = if i % 2 == 0 {
            let square = geo::Rect::new(at(4.0), at(36.0)).to_polygon().into();
            let bbox = GapBox::of(&square);
            (square, bbox)
        } else {
            (geo::Point(at(50.0)).into(), GapBox::NONE)
        };
    }
    members
}

/// A tile that was drawn on a coarser grid and then fits by dropping features
/// says so, and gets no fill: that is drawn for the full grid.
#[test]
fn a_coarser_tile_that_drops_features_reports_its_grid() {
    let members = squares_and_points(1_500);
    let mut seen = 0;
    let fill = [super::tests::fill_square(1, 10, 10, 20)];
    for limit in (4_000..40_000).step_by(2_000) {
        let mut filled = FillTally::default();
        let mvt = encode_tile(
            &test_gzip_cache(),
            &members,
            &tile_box(TileCoord::new(0, 0, 0)),
            &ExportOptions {
                tile_size_limit: Some(limit),
                compressed_tile_size_limit: None,
                ..Default::default()
            },
            &fill,
            &mut filled,
            &crate::diagnostics::Diagnostics::default(),
        );
        let tile = <crate::vector_tile::Tile as prost::Message>::decode(&mvt.data[..]).unwrap();
        if tile.layers[0].extent() < 4096 {
            seen += usize::from(mvt.valve.dropped > 0 && mvt.valve.dropped_merged == 0);
            assert!(
                mvt.valve.reduced_extent.is_some(),
                "{limit}: {:?}",
                mvt.valve
            );
        }
    }
    assert!(seen > 0, "no tile dropped features on a coarser grid");
}

/// `--extent` has no upper bound: the valve merges on such a grid as well.
#[test]
fn an_oversized_tile_of_a_huge_extent_fits() {
    let members = squares_and_points(1_500);
    for extent in [1 << 27, 1 << 30, 1 << 31, u32::MAX] {
        for merge in [0, 5] {
            let opts = ExportOptions {
                extent,
                tile_size_limit: Some(60_000),
                compressed_tile_size_limit: None,
                ..Default::default()
            };
            let mut encoding = TileEncoding::single(&opts);
            encoding.floor.merge = merge;
            let mvt = encode_tile_layers(
                &test_gzip_cache(),
                &mut members.clone(),
                &tile_box(TileCoord::new(0, 0, 0)),
                &encoding,
                &[],
                &mut FillTally::default(),
                &crate::diagnostics::Diagnostics::default(),
            );
            assert!(mvt.data.len() <= 60_000, "{extent}: {:?}", mvt.valve);
            assert_eq!(mvt.valve.dropped, 0, "{extent}: {:?}", mvt.valve);
        }
    }
}

/// #922, `BR_MS` 6/22/35: a tile 1% over on half the grid went to a quarter of
/// it and used half its limit, where one more merge fits.
#[test]
fn a_tile_over_its_limit_uses_most_of_it() {
    let members = dense_members(3_000);
    for limit in (8_000..9_000).step_by(100) {
        let mvt = encode_tile(
            &test_gzip_cache(),
            &members,
            &tile_box(TileCoord::new(0, 0, 0)),
            &ExportOptions {
                tile_size_limit: None,
                compressed_tile_size_limit: Some(limit),
                ..Default::default()
            },
            &[],
            &mut FillTally::default(),
            &crate::diagnostics::Diagnostics::default(),
        );
        let v = &mvt.valve;
        assert_eq!(v.over_limit, 0, "{limit}: {v:?}");
        let used = mvt.gzip.as_ref().unwrap().len();
        assert!(used > limit * 3 / 4, "{limit}: {used} {v:?}");
    }
}

#[test]
fn valve_work_draw_rank_matches_stable_sorts() {
    for drop_only in [false, true] {
        for order in [
            FeatureOrder::Input,
            FeatureOrder::Column {
                name: "order".into(),
                descending: false,
            },
            FeatureOrder::Column {
                name: "order".into(),
                descending: true,
            },
        ] {
            let mut members = dense_members(400);
            for (i, m) in members.iter_mut().enumerate() {
                if i % 7 != 0 {
                    let mut props = m.props.owned();
                    props.push((Arc::from("order"), PropertyValue::UInt((i % 5) as u64)));
                    m.props = SharedProps::new(props);
                }
                if drop_only {
                    m.bbox = GapBox::NONE;
                }
            }
            members.reverse();
            members.rotate_left(37);
            let opts = ExportOptions {
                tile_size_limit: Some(8_000),
                compressed_tile_size_limit: None,
                feature_order: order,
                ..Default::default()
            };
            let bounds = tile_box(TileCoord::new(0, 0, 0));
            let diagnostics = crate::diagnostics::Diagnostics::default();
            let cache = test_gzip_cache();
            let (mvt, c) = valve_counter::measure(|| {
                encode_tile(
                    &cache,
                    &members,
                    &bounds,
                    &opts,
                    &[],
                    &mut FillTally::default(),
                    &diagnostics,
                )
            });
            assert!(mvt.valve.passes >= 2);
            assert_eq!(mvt.valve.dropped > 0, drop_only);
            assert!(c.draw_elements <= 2 * members.len());
            let mut ordered: Vec<_> = members.iter().collect();
            if !matches!(opts.feature_order, FeatureOrder::Input) {
                ordered.sort_unstable_by_key(|m| m.seq);
            }
            let partners = coalesce_valve::Partners::of(&ordered);
            let merged =
                coalesce_valve::coalesce_members(&ordered, Some(&partners), mvt.valve.mingap);
            let units = Drawn::draw(None, &merged, (&bounds, opts.extent), &diagnostics);
            let (merged, _) = units.collect(merged, (mvt.features, 0));
            let mut feats: Vec<_> = merged.iter().collect();
            // The valve collected them so too, on the full grid.
            assert!(drop_only || mvt.features == merged.len(), "{:?}", mvt.valve);
            assert_eq!(mvt.valve.reduced_extent, None);
            // Reference: the original two stable sorts, followed by plain
            // encoding, independent of the valve's ranks and geometry cache.
            feats.sort_by_key(|m| m.target.seq);
            if let FeatureOrder::Column { name, descending } = &opts.feature_order {
                feats.sort_by(|a, b| {
                    compare_by_feature_order(a.target, b.target, name, *descending)
                });
            }
            if drop_only {
                // All fixtures' squares have equal coordinate counts, so
                // the old drop selection keeps the draw-ordered prefix.
                feats = select_kept_members(&feats, members.len() - mvt.valve.dropped)
                    .into_iter()
                    .copied()
                    .collect();
            }
            let reference = build_mvt(&cache, &feats, &bounds, &opts, &[], &diagnostics);
            assert_eq!(
                drawn_features(&mvt),
                drawn_features(&reference),
                "drop={drop_only}, {:?}",
                opts.feature_order
            );
        }
    }
}

#[test]
#[ignore = "slow million-parcel valve diagnostic; run explicitly with --ignored --nocapture"]
fn valve_work_per_pass_is_bounded_slow_1m() {
    check_work(1_000_000);
}
