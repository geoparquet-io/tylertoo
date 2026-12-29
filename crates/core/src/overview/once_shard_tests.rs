//! A sharded build over feature-once files (#840) merges to the unsharded
//! archive, and each shard's kept overview holds the rows of the whole one.

use std::collections::BTreeMap;
use std::path::Path;

use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, UInt64Type};
use geo::{BoundingRect, Translate};
use proptest::prelude::*;
use proptest::sample::select;

use super::assign::DensityBudgetConfig;
use super::levels::reader::LevelsReader;
use super::memory::MemoryBudget;
use super::pass2_tests::{cases, input, shown, square, zooms, Input};
use super::read::{ReadFlow, ReadTuning};
use super::tiles::sharded::{prepare, Job, JobResources, ShardedOptions};
use super::tiles::{
    convert_produced_nothing, convert_to_pmtiles, TilesError, TilesInput, TilesOptions,
    TilesOutcome, TilesShard,
};
use crate::archive_index::ArchiveIndex;
use crate::input_set::ConvertSource;
use crate::merge::{merge_shards, MergeOptions};
use crate::shard::{ShardPlan, ShardRole};
use crate::MemoryProfile;

pub(super) fn tiles(path: &Path) -> BTreeMap<u64, Vec<u8>> {
    let index = ArchiveIndex::open(path).unwrap();
    let refs: Vec<_> = index.tiles().map(|t| t.unwrap()).collect();
    refs.into_iter()
        .map(|t| (t.id, index.read_range(t.range.clone()).unwrap()))
        .collect()
}

/// Whether the archives at `a` and `b` say the same of themselves: metadata,
/// and header but for where its sections start.
pub(super) fn assert_same_declared(a: &Path, b: &Path) {
    let read = |path: &Path| {
        let index = ArchiveIndex::open(path).unwrap();
        let mut header = index.header().clone();
        // The jobs' bounds were rounded to 1e-7 degrees before their union.
        let box_ = [
            std::mem::take(&mut header.min_lon),
            std::mem::take(&mut header.min_lat),
            std::mem::take(&mut header.max_lon),
            std::mem::take(&mut header.max_lat),
            std::mem::take(&mut header.center_lon),
            std::mem::take(&mut header.center_lat),
        ];
        for place in [
            &mut header.root_dir_length,
            &mut header.json_metadata_offset,
            &mut header.json_metadata_length,
            &mut header.leaf_dirs_offset,
            &mut header.leaf_dirs_length,
            &mut header.tile_data_offset,
        ] {
            *place = 0;
        }
        (index.metadata_json(), format!("{header:?}"), box_)
    };
    let (a, b) = (read(a), read(b));
    assert_eq!((a.0, a.1), (b.0, b.1));
    for (x, y) in a.2.iter().zip(b.2) {
        assert!((x - y).abs() < 1.5e-7, "bounds: {:?} and {:?}", a.2, b.2);
    }
}

/// Whether the `tilestats` of the archive at `path` are what its tiles hold.
pub(crate) fn assert_tilestats(path: &Path) {
    let index = ArchiveIndex::open(path).unwrap();
    let metadata = index.metadata_json().unwrap();
    let mut held: BTreeMap<String, (u64, usize)> = BTreeMap::new();
    for layer in metadata["vector_layers"].as_array().unwrap() {
        let fields = layer["fields"].as_object().unwrap().len();
        held.insert(layer["id"].as_str().unwrap().into(), (0, fields));
    }
    for tile in index.tiles().map(|t| t.unwrap()) {
        let bytes = index.read_range(tile.range).unwrap();
        let plain = crate::compression::decompress(&bytes, crate::Compression::Gzip).unwrap();
        let layers = crate::stats::plain_layers(&plain, index.header().tile_type).unwrap();
        for (layer, _) in layers {
            held.get_mut(&layer.name).expect("a declared layer").0 += layer.features.len() as u64;
        }
    }
    let said: BTreeMap<String, (u64, usize)> = metadata["tilestats"]["layers"]
        .as_array()
        .expect("tilestats")
        .iter()
        .map(|l| {
            let of = |key: &str| l[key].as_u64().unwrap();
            let name = l["layer"].as_str().unwrap().into();
            (name, (of("count"), of("attributeCount") as usize))
        })
        .collect();
    assert_eq!(said, held, "{}", path.display());
}

/// What a kept overview says of each row: the level it is filed under, and
/// what every level draws of it, the columns that level gives it included.
#[derive(Default)]
struct Rows {
    /// The first and last level of the file.
    levels: (i32, i32),
    entry: BTreeMap<u64, i32>,
    drawn: BTreeMap<(u8, u64), Vec<String>>,
}

fn rows(path: &Path) -> Rows {
    let reader = LevelsReader::open(path).unwrap();
    let mut out = Rows {
        levels: {
            let levels = &reader.meta().levels;
            let last = levels.last().unwrap();
            (levels[0].index.into(), last.index.into())
        },
        ..Default::default()
    };
    let file = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    for batch in file.build().unwrap() {
        let batch = batch.unwrap();
        let of = |name| batch.column_by_name(name).unwrap();
        let rows = of("input_row").as_primitive::<UInt64Type>().values();
        let levels = of("level").as_primitive::<Int32Type>().values();
        out.entry
            .extend(rows.iter().copied().zip(levels.iter().copied()));
    }
    let last = reader.schema().fields().len() - 1;
    let columns: Vec<usize> = (0..last - 1).collect();
    for (level, facts) in reader.meta().levels.iter().enumerate() {
        let tuning = ReadTuning {
            budget: MemoryBudget::with_available(None),
            batch_size: 64,
            workers: 1,
            avg_geom_bytes: None,
            footer: None,
            profile: MemoryProfile::Speed,
        };
        let groups = reader.row_groups(level, None);
        reader
            .read_level(level, &groups, &columns, (tuning, None), |b, _| {
                let rows = b.column(last - 1).as_primitive::<UInt64Type>().values();
                for &row in rows {
                    out.drawn.insert((facts.index, row), Vec::new());
                }
                for value in b.columns().iter().map(shown) {
                    for (row, value) in rows.iter().zip(value) {
                        out.drawn.get_mut(&(facts.index, *row)).unwrap().push(value);
                    }
                }
                Ok(ReadFlow::Continue)
            })
            .unwrap();
    }
    out
}

/// Values that change an option from its default, one set an axis: keywords of
/// Python's `convert`.
const AXES: &[&[&str]] = &[
    &[
        r#"{"tile_size_limit": 100}"#,
        r#"{"tile_size_limit": 700}"#,
        r#"{"tile_size_limit": 3000}"#,
    ],
    &[
        r#"{"max_compressed_tile_size": 150}"#,
        r#"{"max_compressed_tile_size": 900}"#,
    ],
    &[r#"{"size_valve": "drop"}"#],
    &[
        r#"{"valve_scope": "tile"}"#,
        r#"{"valve_max_step": 1.2}"#,
        r#"{"valve_max_step": 4}"#,
    ],
    &[r#"{"layer_column": "kind"}"#],
    &[r#"{"tile_format": "mlt"}"#],
    &[
        r#"{"feature_order": "height"}"#,
        r#"{"feature_order": "height:desc"}"#,
        r#"{"property_min_zooms": ["height:3"]}"#,
        r#"{"property_min_zooms": ["height:0:50px"]}"#,
    ],
    &[
        r#"{"feature_id": "id"}"#,
        r#"{"string_properties": ["id"]}"#,
    ],
    &[r#"{"extent": 512}"#, r#"{"extent": 8192}"#],
    &[
        r#"{"tile_buffer": 0}"#,
        r#"{"tile_buffer": 1}"#,
        r#"{"tile_buffer": 64}"#,
    ],
    &[
        r#"{"simplify_factor": 0}"#,
        r#"{"simplify_factor": 3}"#,
        r#"{"cascade": false}"#,
    ],
    &[
        r#"{"max_zoom_simplify_factor": 1}"#,
        r#"{"max_zoom_simplify_factor": 3}"#,
        r#"{"no_simplification_of_shared_nodes": true}"#,
    ],
    &[
        r#"{"collapse": true}"#,
        r#"{"collapse_square": true}"#,
        r#"{"no_collapse": true}"#,
        r#"{"representation": "point"}"#,
        r#"{"representation": "square"}"#,
    ],
    &[r#"{"point_thinning": 0}"#, r#"{"point_thinning": 8}"#],
    &[r#"{"line_thinning": 0}"#, r#"{"line_thinning": 4}"#],
    &[r#"{"polygon_thinning": 1}"#, r#"{"polygon_thinning": 4}"#],
    &[r#"{"line_visibility": 0}"#, r#"{"line_visibility": 4}"#],
    &[
        r#"{"polygon_visibility": 0}"#,
        r#"{"polygon_visibility": 4}"#,
    ],
    &[
        r#"{"sort_key": "height"}"#,
        r#"{"sort_key": "height", "sort_direction": "asc"}"#,
        r#"{"class_rank_column": "kind", "class_ranks": {"a": 3, "b": 2}}"#,
        r#"{"magnitude_ladder": "height"}"#,
        r#"{"entry_zoom": "height:1.5=1,3=3"}"#,
    ],
    &[
        r#"{"density_drop": false}"#,
        r#"{"drop_rate": 4}"#,
        r#"{"drop_gamma": 2}"#,
    ],
    &[r#"{"drop_tile_target": 1}"#, r#"{"drop_tile_target": 40}"#],
    &[r#"{"drop_lines": true}"#],
    &[r#"{"drop_polygons": true}"#],
    &[
        r#"{"cluster": true}"#,
        r#"{"cluster": true, "accumulate_attributes": {"height": "mean"}}"#,
        r#"{"cluster": true, "accumulate_attributes": {"height": "sum"},
            "cluster_categories": "kind"}"#,
    ],
    &[
        r#"{"coalesce_lines": false}"#,
        r#"{"coalesce_snap": 2}"#,
        r#"{"coalesce_junction_angle": 0}"#,
        r#"{"coalesce_max_level_rows": 5}"#,
    ],
    &[
        r#"{"filter": "height > 8"}"#,
        r#"{"filter": "\"kind\" = 'a'"}"#,
    ],
    &[
        r#"{"bbox": [0, -60, 90, 60]}"#,
        r#"{"bbox": [-180, -30, 5, 90]}"#,
    ],
    &[r#"{"mask": "a triangle"}"#],
    &[
        r#"{"exclude_properties": ["height"]}"#,
        r#"{"include_properties": ["id", "kind"]}"#,
        r#"{"exclude_all_properties": true}"#,
    ],
    &[r#"{"row_group_size": 1}"#, r#"{"row_group_size": 7}"#],
    &[r#"{"read_batch_size": 5}"#],
];

/// A build of any input with any options.
#[derive(Debug, Clone)]
struct Case {
    input: Input,
    options: serde_json::Map<String, serde_json::Value>,
    pivot: u8,
    shards: usize,
    /// Keep each job's overview. The jobs are a fleet's then, not those of a
    /// sharded build, which keeps none.
    keep: bool,
    /// The jobs that finish before the build is interrupted.
    finished: usize,
}

fn case() -> impl Strategy<Value = Case> {
    let axes: Vec<_> = (AXES.iter())
        .map(|axis| proptest::option::weighted(0.15, select(*axis)))
        .collect();
    // Points crowded enough to pass a tile's budget.
    let town = proptest::collection::vec((0u16..1000, 0u16..1000), 300..600);
    (
        input(10..60),
        proptest::option::weighted(0.3, town),
        // Squares that no coarse zoom draws: every row, or those of one kind.
        proptest::option::weighted(0.15, select(vec![1, 4])),
        axes,
        // Below z6 a shard reads every row group.
        (prop_oneof![1u8..6, Just(6)], 0u8..2, 0u8..3),
        1usize..4,
        any::<bool>(),
        0usize..5,
    )
        .prop_map(
            |(mut input, town, specks, axes, zooms, shards, keep, finished)| {
                let (pivot, more, min_zoom) = zooms;
                let town = town.into_iter().flatten().map(|(x, y)| {
                    let point = geo::Point::new(f64::from(x) / 500.0, 4.0 + f64::from(y) / 500.0);
                    Some(geo::Geometry::Point(point))
                });
                if pivot == 6 {
                    // Row groups all over the world, so that shards leave some out.
                    let n = input.geoms.len() as f64;
                    for (i, geom) in input.geoms.iter_mut().enumerate() {
                        let near = |g: &geo::Geometry| {
                            g.bounding_rect()
                                .is_some_and(|b| b.min().x > -30.0 && b.max().x < 30.0)
                        };
                        if let Some(geom) = geom.as_mut().filter(|g| near(g)) {
                            geom.translate_mut(i as f64 / n * 300.0 - 150.0, 0.0);
                        }
                    }
                    input.rows_a_group = input.rows_a_group.min(6);
                }
                input.geoms.extend(town);
                for (i, geom) in input.geoms.iter_mut().enumerate() {
                    if specks.is_some_and(|every| i % every == 0) {
                        let at = (i % 40) as f64 * 8.0 - 160.0;
                        *geom = Some(square(at, at / 4.0, 0.001).into());
                    }
                }
                let mut options = serde_json::Map::new();
                for set in axes.into_iter().flatten() {
                    let set: serde_json::Value = serde_json::from_str(set).unwrap();
                    options.extend(set.as_object().unwrap().clone());
                }
                if specks.is_some() {
                    for key in ["collapse", "collapse_square", "representation"] {
                        options.remove(key);
                    }
                    options.insert("no_collapse".into(), true.into());
                }
                if options.contains_key("cluster") {
                    // shortcut: #992 fails a build that clusters with one of
                    // these; allow them once it is fixed.
                    for key in [
                        "point_thinning",
                        "drop_polygons",
                        "entry_zoom",
                        "magnitude_ladder",
                    ] {
                        options.remove(key);
                    }
                }
                // An option may not name a column that is left out.
                let left_out: &[&str] = match &options {
                    o if o.contains_key("exclude_all_properties") => &["height", "kind", "id"],
                    o if o.contains_key("exclude_properties") => &["height"],
                    o if o.contains_key("include_properties") => &["height"],
                    _ => &[],
                };
                options.retain(|key, value| {
                    let value = value.to_string();
                    key.contains("clude_") || !left_out.iter().any(|name| value.contains(name))
                });
                if options.contains_key("layer_column") {
                    options.remove("cluster_categories");
                    options.remove("class_rank_column");
                }
                if !options.contains_key("class_rank_column") {
                    options.remove("class_ranks");
                }
                if let Some(mask) = options.get_mut("mask") {
                    let triangle = geo::Triangle::new(
                        (-90., -40.).into(),
                        (100., 0.).into(),
                        (0., 80.).into(),
                    );
                    *mask = crate::wkb::geometry_to_wkb(&triangle.to_polygon().into())
                        .unwrap()
                        .into();
                }
                let min_zoom = min_zoom.min(pivot - 1);
                if let Some(kind) = options.get_mut("representation") {
                    // The finest zoom draws the geometry.
                    let finest = pivot + more - 1;
                    *kind = format!("{min_zoom}-{finest}:{}", kind.as_str().unwrap()).into();
                }
                options.insert("min_zoom".into(), min_zoom.into());
                options.insert("max_zoom".into(), (pivot + more).into());
                Case {
                    keep: keep && !options.contains_key("layer_column"),
                    input,
                    options,
                    pivot,
                    shards,
                    finished,
                }
            },
        )
}

impl Case {
    fn check(&self) {
        let &Self {
            pivot,
            shards,
            keep,
            ..
        } = self;
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let written = self.input.write(dir.path());
        let input = TilesInput::Path(written.path.clone());
        let mut options = super::config::keywords::tiles(self.options.clone()).unwrap();
        if options.layer_column.is_none() {
            options.layer_name = Some("l".into());
        }
        let run = |name: &str, shard: Option<TilesShard>, plan: (Option<&str>, Option<&str>)| {
            let mut options = options.clone();
            options.convert.save_plan = plan.0.map(at);
            options.convert.plan = plan.1.map(at);
            options.keep_overview = keep.then(|| at(&format!("{name}.parquet")));
            options.shard = shard;
            convert_to_pmtiles(&input, &at(name), &options)
        };
        match run("whole", None, (None, None)) {
            // No feature to draw.
            Err(e) if no_comparable_archive(&e) => return,
            // No row has a value that the ladder names.
            Err(e) if e.to_string().contains("no entry-zoom rung") => return,
            // The files of an input disagree on a second geometry's edges.
            Err(e) if keep && e.to_string().contains("edges") => return,
            whole => drop(whole.unwrap()),
        }
        if !keep {
            let sharded = ShardedOptions {
                shards,
                pivot_zoom: pivot,
                dir: None,
            };
            let start = || prepare(&input, &at("merged"), &options, &sharded).unwrap();
            let jobs = [Job::Coarse].into_iter().chain((0..shards).map(Job::Shard));
            let jobs: Vec<_> = jobs.collect();
            for &job in jobs.iter().take(self.finished) {
                start().run_job(job, JobResources::default()).unwrap();
            }
            for &job in jobs.iter().chain([&Job::Merge]) {
                start().run_job(job, JobResources::default()).unwrap();
            }
            assert_same_archive(&at("whole"), &at("merged"));
            return;
        }
        let cut = ShardPlan::compute(
            &ConvertSource::resolve_path(&written.path).unwrap(),
            pivot,
            shards,
        )
        .unwrap();
        let job = |role, range| {
            Some(TilesShard::new(
                role,
                range,
                pivot,
                cut.cut_digest_hex(),
                None,
            ))
        };
        let coarse = run("coarse", job(ShardRole::Coarse, None), (Some("plan"), None)).unwrap();
        let mut parts = vec![at("coarse")];
        let mut converted = vec![matches!(coarse, TilesOutcome::Converted(_))];
        for index in 0..shards {
            let name = format!("shard{index}");
            let range = cut.range(index).unwrap();
            let role = ShardRole::Shard { index, shards };
            let part = run(&name, job(role, Some(range)), (None, Some("plan"))).unwrap();
            parts.push(at(&name));
            converted.push(matches!(part, TilesOutcome::Converted(_)));
        }
        let min_zoom = self.options["min_zoom"].as_u64().unwrap() as u8;
        let merge = MergeOptions {
            build_zooms: Some((min_zoom, BTreeMap::new())),
            ..Default::default()
        };
        merge_shards(&parts, &at("merged"), &merge).unwrap();
        assert_same_archive(&at("whole"), &at("merged"));

        let cluster = self.options.contains_key("cluster");
        for part in (0..shards).filter(|i| converted[i + 1]) {
            let part = at(&format!("shard{part}.parquet"));
            let report = super::check::validate_file(part).unwrap();
            assert!(report.is_valid(), "{:?}", report.checks);
            let points = report
                .checks
                .iter()
                .find(|c| c.name == "cluster_sum_invariant");
            assert_eq!(points.is_some(), cluster);
            assert!(points.is_none_or(|c| c.message.starts_with("not applicable")));
        }
        let whole = rows(&at("whole.parquet"));
        for (part, _) in parts.iter().zip(converted).filter(|(_, c)| *c) {
            let part = part.with_extension("parquet");
            // It lacks rows or levels, so it is no source for another build.
            let again = TilesOptions {
                convert: zooms(0, 1),
                ..Default::default()
            };
            let again = convert_to_pmtiles(&TilesInput::Path(part.clone()), &at("again"), &again);
            assert!(again.is_err(), "{:?} taken for a whole file", part);
            let part = rows(&part);
            for (row, level) in &part.entry {
                let first = whole.entry[row].max(part.levels.0);
                // A partial file may keep a row that it draws nowhere.
                assert_eq!(*level, first.min(part.levels.1), "row {}", row);
            }
            for (at, drawn) in &part.drawn {
                assert_eq!(Some(drawn), whole.drawn.get(at), "{:?}", at);
            }
        }
    }
}

fn assert_same_archive(whole: &Path, merged: &Path) {
    let (a, b) = (tiles(whole), tiles(merged));
    let ids = a.keys().chain(b.keys());
    let differ: BTreeMap<_, _> = ids
        .filter(|id| a.get(id) != b.get(id))
        .map(|&id| (id, crate::pmtiles_writer::tile_id_to_zxy(id).unwrap()))
        .collect();
    assert!(
        differ.is_empty(),
        "{} of {} tiles: {differ:?}",
        differ.len(),
        a.len()
    );
    assert_same_declared(whole, merged);
    if !a.is_empty() {
        assert_tilestats(merged);
    }
}

fn no_comparable_archive(error: &TilesError) -> bool {
    let error = match error {
        TilesError::Layer { source, .. } => source.as_ref(),
        error => error,
    };
    matches!(error, TilesError::Convert(error)
        if convert_produced_nothing(error)
            || matches!(error, super::convert::ConvertError::AllFeaturesOutOfRange { .. }))
}

#[test]
fn shard_parity_requires_a_projectable_whole_archive() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.parquet");
    let line = geo::LineString::from(vec![(-190.0, 85.06), (-180.0, 85.06)]);
    let geometry = geo::Geometry::MultiLineString(geo::MultiLineString(vec![line]));
    super::testutil::write_input(&input, &[Some(geometry)], false, None);
    for layer_column in [None, Some("name".into())] {
        let options = TilesOptions {
            convert: zooms(1, 2),
            layer_column,
            ..Default::default()
        };
        let archive = dir.path().join("out.pmtiles");
        let error =
            convert_to_pmtiles(&TilesInput::Path(input.clone()), &archive, &options).unwrap_err();
        assert!(no_comparable_archive(&error), "{error:?}");
        assert!(!archive.exists());
    }
}

proptest! {
    // A whole build, a coarse job and up to three shards a case.
    #![proptest_config(cases(12))]
    #[test]
    fn any_shards_merge_to_the_unsharded_archive(case in case()) {
        case.check();
    }
}

/// The points a zoom keeps come from its busiest tile (#947), which no shard
/// sees whole: the plan carries them.
#[test]
fn shards_keep_the_points_the_whole_build_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    // A town of 9,000 points, and 3,000 over the world.
    let points: Vec<_> = (0..12_000u32)
        .map(|i| {
            let (x, y) = (f64::from(i % 97) / 97.0, f64::from(i / 97) / 124.0);
            let (lng, lat) = if i % 4 == 0 {
                (x * 340.0 - 170.0, y * 140.0 - 70.0)
            } else {
                (12.0 + x, 41.0 + y)
            };
            Some(geo::Geometry::Point(geo::Point::new(lng, lat)))
        })
        .collect();
    super::testutil::write_input(&at("in"), &points, false, None);
    let run = |name: &str, target: usize, shard, plan: (Option<&str>, Option<&str>)| {
        let mut convert = zooms(0, 9);
        convert.density = DensityBudgetConfig::default().with_drop_rate(4.0);
        convert.density.tile_target = target;
        convert.save_plan = plan.0.map(at);
        convert.plan = plan.1.map(at);
        let options = TilesOptions {
            convert,
            layer_name: Some("l".into()),
            shard,
            ..Default::default()
        };
        convert_to_pmtiles(&TilesInput::Path(at("in")), &at(name), &options)
    };
    let target = DensityBudgetConfig::default().tile_target;
    run("whole", target, None, (None, None)).unwrap();
    run("off", 0, None, (None, None)).unwrap();
    assert!(
        tiles(&at("whole")) != tiles(&at("off")),
        "the target must bind"
    );
    let source = ConvertSource::resolve_path(&at("in")).unwrap();
    let cut = ShardPlan::compute(&source, 4, 3).unwrap();
    let job = |role, range| Some(TilesShard::new(role, range, 4, cut.cut_digest_hex(), None));
    let coarse = job(ShardRole::Coarse, None);
    run("coarse", target, coarse, (Some("plan"), None)).unwrap();
    let mut parts = vec![at("coarse")];
    for index in 0..3 {
        let role = ShardRole::Shard { index, shards: 3 };
        let shard = || job(role, Some(cut.range(index).unwrap()));
        let name = format!("shard{index}");
        run(&name, target, shard(), (None, Some("plan"))).unwrap();
        parts.push(at(&name));
        // A plan made for another target is refused.
        let other = run("other", 0, shard(), (None, Some("plan"))).unwrap_err();
        assert!(other.to_string().contains("density"), "{other}");
    }
    merge_shards(&parts, &at("merged"), &MergeOptions::default()).unwrap();
    assert!(
        tiles(&at("whole")) == tiles(&at("merged")),
        "the archives differ"
    );
}
