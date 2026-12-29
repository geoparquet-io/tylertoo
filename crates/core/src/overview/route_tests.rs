//! Every way to build an archive from a source gives the same bytes, and every
//! filter keeps the rows a look at each one does (#840, #870).

use std::collections::BTreeSet;
use std::path::Path;

use geo::{BoundingRect, Geometry, Intersects, LineString, MapCoords, Polygon};
use proptest::prelude::*;
use prost::Message;

use super::convert::{convert_to_overviews_shape, ConvertOptions};
use super::export::{export_pmtiles, ExportOptions, SizeValve, ValveScope};
use super::levels::writer::Layout;
use super::mask::MaskSource;
use super::once_shard_tests::tiles;
use super::pass2_tests::{cases, clustered, ids, input, is_drawable, reordered, zooms, Column};
use super::simplify::CollapseMode;
use super::stream::FileShape;
use super::tiles::{convert_to_pmtiles, TilesInput, TilesOptions, TilesOutcome};
use crate::compression::Compression;
use crate::shard::TileRange;
use crate::vector_tile::tile::GeomType;
use crate::vector_tile::Tile;
use crate::MemoryProfile;

/// What decides an archive's content.
#[derive(Debug)]
struct Asked {
    zooms: (u8, u8),
    collapse: CollapseMode,
    limit: Option<usize>,
    extent: u32,
    buffer: u32,
    order: &'static str,
    /// Of `kind`, which no order here may need.
    rule: Option<(u8, u32)>,
    /// The most rows of a row group of the overview.
    group_rows: usize,
    /// Of `cluster`, `coalesce_lines`, `cascade`, `tile_scope`, `drop`,
    /// `by_id` and `filter`, those asked for.
    on: Vec<&'static str>,
}

fn asked() -> impl Strategy<Value = Asked> {
    let flags = vec![
        "cluster",
        "coalesce_lines",
        "cascade",
        "tile_scope",
        "drop",
        "by_id",
        "filter",
    ];
    let collapse = prop_oneof![
        Just(CollapseMode::Drop),
        Just(CollapseMode::Point),
        Just(CollapseMode::Square),
    ];
    let order = prop_oneof![Just("input"), Just("height:desc"), Just("kind")];
    (
        (0u8..3, 0u8..6),
        collapse,
        proptest::option::of(prop_oneof![100usize..400, 400usize..3000]),
        (8u32..14, 0u32..100, order, 1usize..30),
        proptest::option::of((0u8..8, 1u32..200)),
        prop::sample::subsequence(flags, 0..=7),
    )
        .prop_map(
            |((min, more), collapse, limit, (extent, buffer, order, group_rows), rule, on)| Asked {
                zooms: (min, min + more),
                collapse,
                limit,
                extent: 1 << extent,
                buffer,
                order,
                rule: rule.filter(|_| order != "kind"),
                group_rows,
                on,
            },
        )
}

impl Asked {
    fn options(&self) -> TilesOptions {
        let on = |flag| self.on.contains(&flag);
        let mut convert = ConvertOptions {
            coalesce_lines: on("coalesce_lines"),
            max_row_group_size: self.group_rows,
            filter: on("filter").then(|| "height > 2".into()),
            ..zooms(self.zooms.0, self.zooms.1)
        };
        convert.simplify.cascade = on("cascade");
        convert.simplify.collapse = self.collapse;
        if on("cluster") {
            convert = clustered(convert);
        }
        TilesOptions {
            convert,
            export: ExportOptions {
                tile_size_limit: self.limit,
                valve_scope: match on("tile_scope") {
                    true => ValveScope::Tile,
                    false => ValveScope::Smooth,
                },
                size_valve: match on("drop") {
                    true => SizeValve::Drop,
                    false => SizeValve::Merge,
                },
                feature_id: on("by_id").then(|| "id".into()),
                extent: self.extent,
                tile_buffer: self.buffer,
                feature_order: self.order.parse().unwrap(),
                property_min_zooms: (self.rule.iter())
                    .map(|(zoom, px)| format!("kind:{zoom}:{px}px").parse().unwrap())
                    .collect(),
                ..Default::default()
            },
            layer_name: Some("l".into()),
            ..Default::default()
        }
    }
}

/// How a run works, which may not show in what it writes.
#[derive(Debug)]
struct Run {
    profile: MemoryProfile,
    limit_mb: Option<usize>,
    batch: usize,
    in_flight: usize,
}

fn run() -> impl Strategy<Value = Run> {
    let profile = prop_oneof![
        Just(MemoryProfile::Auto),
        Just(MemoryProfile::Bounded),
        Just(MemoryProfile::Speed),
    ];
    let limit = proptest::option::of(200usize..4000);
    (profile, limit, 1usize..70, 0usize..3).prop_map(|(profile, limit_mb, batch, in_flight)| Run {
        profile,
        limit_mb,
        batch,
        in_flight,
    })
}

impl Run {
    fn apply(&self, options: ConvertOptions) -> ConvertOptions {
        ConvertOptions {
            profile: self.profile,
            memory_limit: self.limit_mb.map(|mb| mb << 20),
            read_batch_size: self.batch,
            in_flight_batches: self.in_flight,
            ..options
        }
    }
}

#[test]
fn sorting_a_reserved_column_does_not_read_its_excluded_neighbor() {
    use arrow_array::Float64Array;
    use arrow_schema::{DataType, Field};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.parquet");
    super::testutil::write_input_columns(
        &source,
        &[Some(geo::Point::new(1.0, 1.0).into())],
        true,
        ["extent", "extent_"]
            .into_iter()
            .map(|name| {
                (
                    Field::new(name, DataType::Float64, false),
                    Arc::new(Float64Array::from(vec![1.0])) as _,
                )
            })
            .collect(),
    );
    let mut options = TilesOptions {
        convert: zooms(0, 0),
        ..Default::default()
    };
    options.convert.sort_key = Some("extent".into());
    options.convert.properties.exclude = vec!["extent_".into()];
    let build = |options: &TilesOptions| {
        convert_to_pmtiles(
            &TilesInput::Path(source.clone()),
            &dir.path().join("out.pmtiles"),
            options,
        )
    };
    assert!(matches!(
        build(&options).unwrap(),
        TilesOutcome::Converted(_)
    ));

    options.convert.properties.exclude = vec!["extent".into()];
    for spelling in ["extent", "EXTENT"] {
        options.convert.sort_key = Some(spelling.into());
        let error = build(&options).unwrap_err().to_string();
        assert!(
            error.contains("property \"extent\" is excluded but --sort-key"),
            "{error}"
        );
    }
}

proptest! {
    // Four builds a case.
    #![proptest_config(cases(4))]
    #[test]
    fn every_route_gives_the_same_archive(
        input in input(1..60),
        asked in asked(),
        run in run(),
        column in any::<prop::sample::Index>(),
        (zoom, ends) in (1u8..5, any::<[[prop::sample::Index; 2]; 3]>()),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let source = input.write(dir.path());
        let mut options = asked.options();
        // By a name the format may take.
        let numbers = input.numbers();
        let number = numbers[column.index(numbers.len())].to_string();
        let names = input.others.iter().map(|(name, _)| name.to_string());
        let dropped = names.filter(|name| *name != number).take(2).collect();
        options.convert.properties.exclude = dropped;
        options.convert.sort_key = Some(number);
        let build = |from: &Path, name: &str, options: &TilesOptions| {
            convert_to_pmtiles(&TilesInput::Path(from.into()), &at(name), options)
                .map(|outcome| match outcome {
                    TilesOutcome::Converted(report) => {
                        let zooms = report.export.zooms.iter();
                        let over: usize = zooms.map(|z| z.over_limit_tiles).sum();
                        (std::fs::read(at(name)).unwrap(), over)
                    }
                    other => panic!("{other:?}"),
                })
                .map_err(|e| e.to_string())
        };
        let want = match build(&source.whole, "want", &options) {
            Ok(want) => want,
            Err(e) => {
                let known = ["no output rows", "nothing left to tile"].iter().any(|k| e.contains(k));
                prop_assert!(known, "{}", e);
                return Ok(());
            }
        };

        let reported = want.1;

        // Cut otherwise, read otherwise, and with the file kept.
        let mut other = options.clone();
        other.convert = run.apply(other.convert);
        prop_assert!(build(&source.path, "other", &other).as_ref() == Ok(&want), "cut otherwise");
        other.keep_overview = Some(at("kept"));
        match build(&source.path, "keeps", &other) {
            Ok(got) => prop_assert!(got == want, "with the file kept"),
            // Edges have no unknown.
            Err(e) => {
                prop_assert!(e.contains("edges"), "{}", e);
                return Ok(());
            }
        }

        // In two steps.
        let shape = FileShape { layout: Layout::Product, extent: options.export.extent };
        convert_to_overviews_shape(&source.path, at("overview"), &options.convert, shape).unwrap();
        prop_assert!(
            std::fs::read(at("overview")).unwrap() == std::fs::read(at("kept")).unwrap(),
            "the kept file"
        );
        let mut export = ExportOptions {
            layer_name: "l".into(),
            // The file lists no zoom at which nothing draws.
            min_zoom: Some(asked.zooms.0),
            ..options.export.clone()
        };
        export_pmtiles(at("kept"), at("steps"), &export).unwrap();
        prop_assert!(std::fs::read(at("steps")).unwrap() == want.0, "in two steps");

        // From the overview, which lacks the excluded columns: a source of the
        // same rows in another order.
        reordered(&source.whole, &at("source"), &ids(&at("kept")));
        let mut every = options.clone();
        every.convert.properties.exclude.clear();
        let again = build(&at("kept"), "again", &every);
        prop_assert!(again == build(&at("source"), "source.pmtiles", &options), "from the overview");

        // Every tile over its cap is reported, and a merging valve leaves one
        // only where a single feature of lines or polygons is too large.
        let all = tiles(&at("want"));
        let mut over = 0;
        for (id, tile) in &all {
            let raw = crate::compression::decompress(tile, Compression::Gzip).unwrap();
            if asked.limit.is_none_or(|limit| raw.len() <= limit) {
                continue;
            }
            over += 1;
            let layers = Tile::decode(&raw[..]).unwrap().layers;
            let features = || layers.iter().flat_map(|l| &l.features);
            // The parts of a collection share their properties.
            let rows: BTreeSet<_> = features().map(|f| &f.tags).collect();
            let points = features().any(|f| f.r#type() == GeomType::Point);
            let lone = rows.len() == 1 || points || options.export.size_valve == SizeValve::Drop;
            prop_assert!(lone, "tile {}: {} bytes, {} rows", id, raw.len(), rows.len());
        }
        prop_assert_eq!(over, reported);

        // Ranges of tiles, each with what lies below it.
        let base = crate::tile::hilbert_zoom_base;
        let zoom = zoom.min(asked.zooms.1);
        let above = |id: u64| {
            let (z, ..) = crate::pmtiles_writer::tile_id_to_zxy(id).unwrap();
            (z >= zoom).then(|| base(zoom) + ((id - base(z)) >> (2 * (z - zoom))))
        };
        let held: BTreeSet<u64> = all.keys().filter_map(|&id| above(id)).collect();
        if zoom == 0 || held.is_empty() {
            return Ok(());
        }
        for ends in ends {
            let mut ends = ends.map(|end| *end.get(&Vec::from_iter(&held)));
            ends.sort_unstable();
            export.tile_range = Some(TileRange::new(zoom, *ends[0], *ends[1]).unwrap());
            export_pmtiles(at("kept"), at("range"), &export).unwrap();
            let within = |&(id, _): &(&u64, _)| {
                above(*id).is_some_and(|id| (ends[0]..=ends[1]).contains(&&id))
            };
            let want = all.iter().filter(within).map(|(id, tile)| (*id, tile.clone()));
            prop_assert!(tiles(&at("range")) == want.collect(), "tiles {:?}", ends);
        }
    }
}

proptest! {
    #![proptest_config(cases(20))]
    #[test]
    fn a_box_and_a_mask_keep_what_a_look_at_each_row_does(
        input in input(1..60),
        // Mostly among the lattice points, so that edges touch.
        (x, y) in ((prop_oneof![2 => -18i32..=18, 1 => -190i32..=190], 0i32..60), (-9i32..=9, 0i32..9)),
        whole in 0..4u8,
        notch in any::<bool>(),
        by_mask in any::<bool>(),
        run in run(),
    ) {
        let mut input = input;
        // The one in UTM is not where its degrees say.
        if input.crs == Some("EPSG:32633") {
            input.crs = Some("EPSG:3857");
        }
        let dir = tempfile::tempdir().unwrap();
        let source = input.write(dir.path());
        let of = |(from, size): (i32, i32), max: f64| {
            (f64::from(from), (f64::from(from) + f64::from(size)).min(max))
        };
        let (x, mut y) = (of(x, 360.0), of(y, 90.0));
        // As far as a pole.
        if whole == 0 {
            y.1 = 90.0;
        } else if whole == 1 {
            y.0 = -90.0;
        }
        let middle = ((x.0 + x.1) / 2.0, (y.0 + y.1) / 2.0);
        let ring = if notch && by_mask {
            vec![x.0, x.1, x.1, middle.0, middle.0, x.0]
                .into_iter()
                .zip([y.0, y.0, middle.1, middle.1, y.1, y.1])
                .collect()
        } else {
            vec![(x.0, y.0), (x.1, y.0), (x.1, y.1), (x.0, y.1)]
        };
        // A mask is an area.
        prop_assume!(!by_mask || x.0 < x.1 && y.0 < y.1);
        let area = Polygon::new(LineString::from(ring), vec![]);
        let mut options = run.apply(zooms(0, 3));
        if by_mask {
            let mask = dir.path().join("mask.geojson");
            let ring: Vec<_> = area.exterior().0.iter().map(|c| [c.x, c.y]).collect();
            let json = serde_json::json!({"type": "Polygon", "coordinates": [ring]});
            std::fs::write(&mask, json.to_string()).unwrap();
            options.mask = Some(MaskSource::Path(mask));
        } else {
            options.bbox = Some([x.0, y.0, x.1, y.1]);
        }
        let metres = |c: geo::Coord<f64>| crate::world::lnglat_to_metres(c.x, c.y).into();
        let area = Geometry::Polygon(area.map_coords(metres));
        let touches = |g: &Geometry<f64>| {
            [0.0, -360.0, 360.0].into_iter().any(|dx| {
                let g = g.map_coords(|c| metres(geo::Coord { x: c.x + dx, y: c.y }));
                match by_mask {
                    true => g.intersects(&area),
                    false => g.bounding_rect().unwrap().intersects(&area.bounding_rect().unwrap()),
                }
            })
        };
        let want: Vec<_> = (0i64..)
            .zip(&input.geoms)
            .filter(|(_, g)| is_drawable(g) && touches(g.as_ref().unwrap()))
            .map(|(id, _)| id)
            .collect();
        let out = dir.path().join("out");
        let shape = FileShape { layout: Layout::Product, extent: 4096 };
        match convert_to_overviews_shape(&source.path, &out, &options, shape) {
            Ok(_) => {
                let mut kept = ids(&out);
                kept.sort_unstable();
                prop_assert_eq!(kept, want);
            }
            Err(e) if e.to_string().contains("edges") => {}
            // 99 of 100 rows reach past the edge of the world.
            Err(e) if e.to_string().contains("nothing left to tile") => {}
            Err(e) => prop_assert!(want.is_empty(), "{}: {:?}", e, want),
        }
    }
}

proptest! {
    #![proptest_config(cases(12))]
    /// An option names a column of the data, whatever the overview calls it.
    #[test]
    fn an_option_means_the_same_on_an_overview_as_on_its_source(
        input in input(5..30),
        picks in proptest::collection::vec(
            (0usize..7, any::<prop::sample::Index>(), prop_oneof![2 => Just(0), 1 => 1..3u8]),
            1..3,
        ),
    ) {
        let mut input = input;
        // A text column is an error as a sort key, and a geometry for most.
        input.others.iter_mut().for_each(|(_, column)| *column = Column::Number);
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let source = input.write(dir.path());
        let shape = FileShape { layout: Layout::Product, extent: 4096 };
        let convert = zooms(0, 1);
        let overview = convert_to_overviews_shape(&source.whole, at("overview"), &convert, shape);
        prop_assume!(overview.is_ok());
        reordered(&source.whole, &at("source"), &ids(&at("overview")));
        let mut options = TilesOptions {
            convert,
            layer_name: Some("l".into()),
            ..Default::default()
        };
        let others = input.others.iter().map(|(name, _)| *name);
        let names: Vec<_> = others.chain(["height", "kind"]).collect();
        for (option, name, case) in picks {
            let name = names[name.index(names.len())];
            let name = match case {
                0 => name.to_string(),
                1 => name.to_uppercase(),
                _ => name.to_lowercase(),
            };
            let (convert, export) = (&mut options.convert, &mut options.export);
            match option {
                0 => convert.sort_key = Some(name),
                1 => convert.filter = Some(format!("\"{name}\" IS NOT NULL")),
                2 => convert.properties.exclude.push(name),
                3 => convert.properties.include.get_or_insert_default().push(name),
                4 => export.string_properties.push(name),
                5 => export.property_min_zooms.push(format!("{name}:1").parse().unwrap()),
                _ => export.feature_order = format!("{name}:desc").parse().unwrap(),
            }
        }
        // A message may spell a column as the overview stores it.
        let shown = |s: String| s.to_lowercase().replace("__\"", "\"").replace("_\"", "\"");
        let on = |file: &str| {
            let out = at("out");
            let _ = std::fs::remove_file(&out);
            match convert_to_pmtiles(&TilesInput::Path(at(file)), &out, &options) {
                Ok(TilesOutcome::Converted(report)) => {
                    let said = [report.convert.diagnostics, report.export.diagnostics].concat();
                    let said = said.iter().map(|d| shown(d.to_string()));
                    // Free memory, and names that the overview already changed.
                    let other = ["memory budget", "collides with the reserved"];
                    let said = said.filter(|s| other.iter().all(|o| !s.contains(o)));
                    let said: Vec<_> = said.collect();
                    Ok((tiles(&out), said))
                }
                other => Err(shown(other.map(|_| ()).unwrap_err().to_string())),
            }
        };
        let (want, got) = (on("source"), on("overview"));
        if let (Ok(want), Ok(got)) = (&want, &got) {
            prop_assert_eq!(&want.1, &got.1);
        }
        let errors = (want.as_ref().err(), got.as_ref().err());
        prop_assert_eq!(want.is_ok(), got.is_ok(), "{:?}", errors);
        prop_assert!(want.ok() == got.ok(), "the tiles differ");
    }
}

proptest! {
    // Hundreds of rows a case.
    #![proptest_config(cases(2))]
    /// Too low a price is a disk that fills up near the end of a run.
    #[test]
    fn a_run_writes_no_more_than_its_price_after_pass_1(
        input in input(5..60),
        asked in asked(),
        copies in 20usize..50,
        vertices in 2usize..600,
    ) {
        if !crate::test_log::install() {
            return Ok(());
        }
        let mut input = input;
        let mut one = input.geoms.clone();
        let wave = |i: usize| {
            let t = i as f64;
            (20.0 * (t * 0.37).cos() + t * 0.01, 20.0 * (t * 0.61).sin())
        };
        let wave: geo::LineString = (0..vertices).map(wave).collect();
        one.push(Some(wave.into()));
        let copy = |i: usize| {
            let by = move |c: geo::Coord<f64>| {
                let t = (i as f64 * 12.9898).sin();
                geo::Coord { x: c.x + t, y: c.y * (1.0 - 0.1 * t.abs()) }
            };
            one.iter().map(move |g| g.as_ref().map(|g| g.map_coords(by)))
        };
        input.geoms = (0..copies).flat_map(copy).collect();
        if copies % 2 == 0 {
            // Text packs well, which hides a geometry that nothing priced.
            input.others.clear();
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let source = input.write(dir.path());
        let mut options = TilesOptions { keep_overview: Some(at("kept")), ..asked.options() };
        // One row a group is mostly footer, which no price says.
        options.convert.max_row_group_size = ConvertOptions::default().max_row_group_size;
        crate::test_log::take_thread_lines();
        let source = TilesInput::Path(source.whole);
        if let Err(e) = convert_to_pmtiles(&source, &at("out"), &options) {
            let e = e.to_string();
            let known = e.contains("no output rows") || e.contains("nothing left to tile");
            prop_assert!(known, "{}", e);
            return Ok(());
        }
        let lines = crate::test_log::take_thread_lines();
        let priced = lines.iter().find_map(|l| l.split_once("after pass 1 projected footprint: "));
        let (_, price) = priced.unwrap();
        let price = price.split_once("intermediate overview ").unwrap().1.split_once(" MiB");
        let price: f64 = price.unwrap().0.parse().unwrap();
        let written = std::fs::metadata(at("kept")).unwrap().len() as f64 / f64::from(1 << 20);
        prop_assert!(written <= price, "{} > {} MiB", written, price);
    }
}
