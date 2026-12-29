//! A sharded build of a `--layer-column` input (#839).

use std::collections::BTreeSet;

use arrow_array::StringArray;
use geo::{Geometry, LineString};
use prost::Message;

use super::*;
use crate::archive_index::ArchiveIndex;
use crate::diagnostics::Diagnostic;
use crate::merge::{merge_shards, MergeOptions};
use crate::overview::export::{ExportOptions, SizeValve, ValveScope};
use crate::overview::once_shard_tests::tiles;
use crate::overview::pass2_tests::{square, zooms};
use crate::overview::testutil::write_input_with_column;
use crate::overview::tiles::{convert_to_pmtiles, write_plan, TilesShard};
use crate::shard::{ShardPlan, ShardRole};

const PIVOT: u8 = 6;
const SHARDS: usize = 3;
const CAP: usize = 300;

/// Polygons, and lines that meet end to end, over most of the world in tile
/// order. Four layers take turns, so that every busy tile joins them.
pub(in crate::overview) fn write_world(path: &Path) {
    let mut rows = Vec::new();
    for col in 0..140_u32 {
        for row in 0..42_u32 {
            let (x, y) = (-168.0 + 2.4 * f64::from(col), -50.0 + 2.4 * f64::from(row));
            let (geom, crop): (Geometry<f64>, _) = if row % 5 == 0 {
                (LineString::from(vec![(x, y), (x + 2.4, y)]).into(), row / 5)
            } else {
                (square(x, y, 1.0).into(), col + row)
            };
            let crop = [Some("corn"), Some("soy"), None, Some("a:b")][(crop % 4) as usize];
            let mercator = crate::world::lnglat_to_metres(x, y);
            let tile = |m: f64| ((m / 40_075_016.7 + 0.5) * 64.0) as u32;
            let id = crate::pmtiles_writer::tile_id(PIVOT, tile(mercator.0), tile(-mercator.1));
            rows.push((id, geom, crop));
        }
    }
    rows.sort_by_key(|(id, _, _)| *id);
    let geoms: Vec<_> = rows.iter().map(|(_, g, _)| Some(g.clone())).collect();
    let crops: StringArray = rows.iter().map(|(_, _, crop)| *crop).collect();
    write_input_with_column(path, &geoms, "crop", Arc::new(crops), Some(500));
}

/// A fleet over one input, and the options its jobs share.
struct Fleet {
    dir: tempfile::TempDir,
    options: TilesOptions,
}

impl Fleet {
    fn new(write: impl Fn(&Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("in.parquet"));
        let mut options = TilesOptions {
            convert: zooms(0, PIVOT + 1),
            layer_column: Some("crop".into()),
            ..Default::default()
        };
        options.convert.read_batch_size = 200;
        Self { dir, options }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn input(&self) -> TilesInput {
        TilesInput::Path(self.at("in.parquet"))
    }

    fn cut(&self) -> ShardPlan {
        let source = self.input().source().unwrap();
        ShardPlan::compute(&source, PIVOT, SHARDS).unwrap()
    }

    /// The options of the coarse job (`None`) or of data shard `index`, with
    /// `plan` as its plan directory.
    fn job(&self, index: Option<usize>, plan: &str) -> TilesOptions {
        let cut = self.cut();
        let mut options = self.options.clone();
        let (role, range) = match index {
            None => {
                options.convert.save_plan = Some(self.at(plan));
                (ShardRole::Coarse, None)
            }
            Some(index) => {
                options.convert.plan = Some(self.at(plan));
                let role = ShardRole::Shard {
                    index,
                    shards: SHARDS,
                };
                (role, Some(cut.range(index).unwrap()))
            }
        };
        let digest = cut.cut_digest_hex();
        options.shard = Some(TilesShard::new(role, range, PIVOT, digest, None));
        options
    }

    fn run(&self, name: &str, options: &TilesOptions) -> Result<TilesOutcome, TilesError> {
        convert_to_pmtiles(&self.input(), &self.at(name), options)
    }

    /// Run every shard on `plan` and merge them with the coarse job's `coarse`.
    fn merge(&self, plan: &str) -> Vec<TilesOutcome> {
        let mut parts = vec![self.at("coarse")];
        let outcomes = (0..SHARDS)
            .map(|index| {
                let name = format!("shard{index}");
                parts.push(self.at(&name));
                self.run(&name, &self.job(Some(index), plan)).unwrap()
            })
            .collect();
        merge_shards(&parts, &self.at("merged"), &MergeOptions::default()).unwrap();
        outcomes
    }

    /// The merged fleet is `whole` tile for tile, and says the same of itself.
    fn assert_merged_is(&self, whole: &str) {
        let (a, b) = (tiles(&self.at(whole)), tiles(&self.at("merged")));
        let ids: BTreeSet<_> = a.keys().chain(b.keys()).collect();
        let differ: Vec<_> = ids
            .into_iter()
            .filter(|id| a.get(id) != b.get(id))
            .map(|&id| crate::pmtiles_writer::tile_id_to_zxy(id).unwrap())
            .collect();
        assert!(
            differ.is_empty(),
            "{} of {}: {differ:?}",
            differ.len(),
            a.len()
        );
        let layers = |name: &str| {
            let archive = ArchiveIndex::open(&self.at(name)).unwrap();
            archive.metadata_json().unwrap()["vector_layers"].clone()
        };
        assert_eq!(layers(whole), layers("merged"));
    }
}

fn refusal(outcome: Result<impl std::fmt::Debug, TilesError>) -> String {
    let e = outcome.unwrap_err();
    assert_eq!(
        crate::error::Classify::kind(&e),
        crate::error::ErrorKind::Usage,
        "{e}"
    );
    e.to_string()
}

/// How many tiles of `uncapped` at the pivot are over [`CAP`] though each of
/// their layers is under it, beside a tile of another shard.
fn joins_over_cap_at_a_seam(uncapped: &Path, cut: &ShardPlan) -> usize {
    let owner = |x: u32, y: u32| {
        let id = crate::pmtiles_writer::tile_id(PIVOT, x, y);
        (0..SHARDS).find(|&i| cut.range(i).unwrap().ids_at(PIVOT).unwrap().contains(&id))
    };
    let index = ArchiveIndex::open(uncapped).unwrap();
    let mut found = 0;
    for tile in index.tiles().map(|t| t.unwrap()).filter(|t| t.z == PIVOT) {
        let bytes = index.read_range(tile.range).unwrap();
        let bytes = crate::compression::decompress(&bytes, crate::Compression::Gzip).unwrap();
        let layers = crate::vector_tile::Tile::decode(bytes.as_slice())
            .unwrap()
            .layers;
        let (x, y) = (tile.x, tile.y);
        let seam = [(x + 1, y), (x, y + 1)]
            .into_iter()
            .any(|(x, y)| owner(x, y) != owner(tile.x, tile.y));
        let each_fits = layers.iter().all(|l| l.encoded_len() <= CAP);
        found += usize::from(seam && each_fits && bytes.len() > CAP);
    }
    found
}

/// The merged fleet is the unsharded archive tile for tile, over-cap joins
/// and coalesced chains across a seam included.
fn merges_to_the_unsharded_archive(valve: SizeValve, scope: ValveScope) {
    let mut fleet = Fleet::new(write_world);
    fleet.options.export = ExportOptions {
        tile_size_limit: None,
        compressed_tile_size_limit: None,
        size_valve: valve,
        valve_scope: scope,
        ..Default::default()
    };
    fleet.run("uncapped", &fleet.options).unwrap();
    assert!(joins_over_cap_at_a_seam(&fleet.at("uncapped"), &fleet.cut()) > 0);
    let mut apart = fleet.options.clone();
    apart.convert.coalesce_lines = false;
    fleet.run("apart", &apart).unwrap();
    assert!(
        tiles(&fleet.at("apart")) != tiles(&fleet.at("uncapped")),
        "the lines must coalesce"
    );

    fleet.options.export.tile_size_limit = Some(CAP);
    fleet.run("whole", &fleet.options).unwrap();
    fleet.run("coarse", &fleet.job(None, "plan")).unwrap();
    // The fleet may read the plan on another mount.
    std::fs::rename(fleet.at("plan"), fleet.at("moved")).unwrap();
    let mut read = (0, 0);
    for outcome in fleet.merge("moved") {
        let TilesOutcome::Layered(report) = outcome else {
            panic!("{outcome:?}");
        };
        for layer in &report.layers {
            read.0 += layer.report.convert.row_groups_read;
            read.1 += layer.report.convert.row_groups_total;
        }
    }
    assert!(read.0 < read.1, "every shard read every row group");
    fleet.assert_merged_is("whole");
}

#[test]
fn merge_valve_smooth_scope() {
    merges_to_the_unsharded_archive(SizeValve::Merge, ValveScope::Smooth);
}

#[test]
fn merge_valve_tile_scope() {
    merges_to_the_unsharded_archive(SizeValve::Merge, ValveScope::Tile);
}

#[test]
fn drop_valve_smooth_scope() {
    merges_to_the_unsharded_archive(SizeValve::Drop, ValveScope::Smooth);
}

#[test]
fn drop_valve_tile_scope() {
    merges_to_the_unsharded_archive(SizeValve::Drop, ValveScope::Tile);
}

/// Three layers: one of large squares everywhere, one of specks in the west
/// that draw past the pivot only, and one of null geometries.
fn write_uneven(path: &Path) {
    let mut rows: Vec<(Option<Geometry<f64>>, &str)> = Vec::new();
    for i in 0..60_u32 {
        let x = -170.0 + 5.6 * f64::from(i);
        rows.push((Some(square(x, 10.0, 4.0).into()), "wide"));
        if i < 5 {
            rows.push((Some(square(x, 20.0, 0.000_1).into()), "specks"));
        }
        if i % 20 == 0 {
            rows.push((None, "bare"));
        }
    }
    let geoms: Vec<_> = rows.iter().map(|(g, _)| g.clone()).collect();
    let crops: StringArray = rows.iter().map(|(_, crop)| Some(*crop)).collect();
    write_input_with_column(path, &geoms, "crop", Arc::new(crops), Some(20));
}

fn empties(event: &Diagnostic) -> bool {
    matches!(event, Diagnostic::EmptyLevels { .. })
}

/// Layers that a job draws nothing of, or that no job does.
#[test]
fn layers_absent_from_some_jobs() {
    let mut fleet = Fleet::new(write_uneven);
    fleet.options.convert.simplify.collapse = crate::overview::simplify::CollapseMode::Drop;
    fleet.run("whole", &fleet.options).unwrap();
    let coarse = fleet.run("coarse", &fleet.job(None, "plan")).unwrap();
    let TilesOutcome::Layered(coarse) = coarse else {
        panic!("{coarse:?}");
    };
    assert_eq!(coarse.empty_layers, ["bare", "specks"]);
    assert!(coarse.diagnostics.iter().any(empties), "{coarse:?}");
    let absent: Vec<Vec<String>> = fleet
        .merge("plan")
        .into_iter()
        .map(|outcome| match outcome {
            TilesOutcome::Layered(report) => report.empty_layers,
            other => panic!("{other:?}"),
        })
        .collect();
    assert!(
        absent.iter().all(|a| a.contains(&"bare".into())),
        "{absent:?}"
    );
    assert!(
        absent.iter().any(|a| a.contains(&"specks".into())),
        "{absent:?}"
    );
    fleet.assert_merged_is("whole");
}

/// A shard no layer reaches, and a coarse job no layer draws in, write an
/// empty archive as they do without layers.
#[test]
fn a_job_without_any_layer_is_empty() {
    let mut fleet = Fleet::new(|path| {
        let geoms: Vec<_> = (0..40_u32)
            .map(|i| Some(square(f64::from(i) * 0.01, 10.0, 0.000_1).into()))
            .collect();
        let crops: StringArray = (0..40).map(|i| Some(["a", "b"][i % 2])).collect();
        write_input_with_column(path, &geoms, "crop", Arc::new(crops), Some(10));
    });
    fleet.options.convert.simplify.collapse = crate::overview::simplify::CollapseMode::Drop;
    fleet.options.convert.levels = zooms(0, 14).levels;
    fleet.run("whole", &fleet.options).unwrap();
    let coarse = fleet.run("coarse", &fleet.job(None, "plan")).unwrap();
    let TilesOutcome::EmptyCoarse(coarse) = coarse else {
        panic!("{coarse:?}");
    };
    assert_eq!((coarse.min_zoom, coarse.max_zoom), (0, PIVOT - 1));
    assert_eq!(coarse.input_rows, 40);
    assert!(coarse.diagnostics.iter().any(empties), "{coarse:?}");
    let empty = |o: &&TilesOutcome| matches!(o, TilesOutcome::EmptyShard(_));
    assert!(fleet.merge("plan").iter().filter(empty).count() > 0);
    // `merge` takes nothing from an archive without tiles, its zooms included.
    assert!(tiles(&fleet.at("whole")) == tiles(&fleet.at("merged")));
}

/// The plan directory can hold the run's temporary files too, which the merge
/// reads after the plan is finished.
#[test]
fn the_plan_directory_can_be_the_spill_directory() {
    // A null geometry far enough down that the layer's losses go to a file.
    let fleet = Fleet::new(|path| {
        let square = |i: u32| square(f64::from(i % 300) - 150.0, f64::from(i / 300), 0.4);
        let mut geoms: Vec<_> = (0..1100).map(|i| Some(square(i).into())).collect();
        geoms.push(None);
        let crops = StringArray::from(vec!["wide"; geoms.len()]);
        write_input_with_column(path, &geoms, "crop", Arc::new(crops), Some(200));
    });
    std::fs::create_dir(fleet.at("plan")).unwrap();
    let mut options = fleet.job(None, "plan");
    fleet.run("apart", &fleet.job(None, "other")).unwrap();
    options.convert.spill_dir = Some(fleet.at("plan"));
    fleet.run("coarse", &options).unwrap();
    assert!(tiles(&fleet.at("coarse")) == tiles(&fleet.at("apart")));
    let kept = std::fs::read_dir(fleet.at("plan")).unwrap().count();
    let apart = std::fs::read_dir(fleet.at("other")).unwrap().count();
    assert_eq!(kept, apart, "nothing temporary stays");
}

/// `--plan-only` writes the directory the coarse job writes.
#[test]
fn plan_only_writes_the_same_directory() {
    let fleet = Fleet::new(write_uneven);
    fleet
        .run("coarse", &fleet.job(None, "coarse.plan"))
        .unwrap();
    let report = write_plan(&fleet.input(), &fleet.job(None, "only.plan")).unwrap();
    let names: Vec<_> = report.layers.iter().map(|l| l.layer.as_str()).collect();
    assert_eq!(names, ["specks", "wide"]);
    assert_eq!(report.input_features, 65);
    for layer in &report.layers {
        assert!(layer.plan.path.is_file(), "{:?}", layer.plan.path);
    }
    let files = |dir: &str| {
        let entries = std::fs::read_dir(fleet.at(dir)).unwrap();
        let mut files: Vec<_> = entries
            .map(|e| e.unwrap())
            .map(|e| (e.file_name(), std::fs::read(e.path()).unwrap()))
            .collect();
        files.sort();
        files
    };
    let (coarse, only) = (files("coarse.plan"), files("only.plan"));
    let listed = |files: &[(std::ffi::OsString, Vec<u8>)]| {
        files
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
    };
    let expected = [
        "layer-000.rows",
        "layer-001.plan",
        "layer-001.rows",
        "layer-002.plan",
        "layer-002.rows",
        "layers.json",
    ];
    assert_eq!(listed(&coarse), expected);
    assert!(coarse == only, "the directories differ");
}

/// A shard refuses a plan made for another input or other options.
#[test]
fn a_plan_of_another_run_is_refused() {
    let fleet = Fleet::new(write_uneven);
    fleet.run("coarse", &fleet.job(None, "plan")).unwrap();
    let refused = |change: &dyn Fn(&mut TilesOptions), names: &str| {
        let mut options = fleet.job(Some(0), "plan");
        change(&mut options);
        let e = refusal(fleet.run("shard", &options));
        assert!(e.contains(names), "{names}: {e}");
    };
    refused(
        &|o| o.convert.filter = Some("crop = 'wide'".into()),
        "filter",
    );
    refused(&|o| o.convert.bbox = Some([0.0, 0.0, 9.0, 20.0]), "bbox");
    refused(&|o| o.layer_column = Some("id".into()), "layer_column");
    refused(
        &|o| o.shard.as_mut().unwrap().cut_digest = "0".into(),
        "cut",
    );
    refused(&|o| o.convert.plan = None, "--plan");
    refused(
        &|o| o.convert.save_plan = Some(fleet.at("other")),
        "--save-plan",
    );
    let file = std::fs::File::options()
        .append(true)
        .open(fleet.at("in.parquet"))
        .unwrap();
    file.set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    refused(&|_| (), "mtime");
}

/// The join needs the room that the layers' copies of the input took.
#[test]
fn the_staged_copies_are_gone_before_the_join() {
    let fleet = Fleet::new(write_uneven);
    let source = fleet.input().source().unwrap();
    let mut layers = Layers::of(&source, &fleet.options, &fleet.at("out")).unwrap();
    assert!(layers.staged.iter().all(|layer| layer.path.exists()));
    let _tiled = tile_layers(&mut layers, &fleet.options).unwrap();
    assert!(!layers.staged.iter().any(|layer| layer.path.exists()));
}

/// A run that fails leaves the plan of an earlier one as it was.
#[test]
fn a_failed_run_keeps_the_earlier_plan() {
    let fleet = Fleet::new(write_uneven);
    fleet.run("coarse", &fleet.job(None, "plan")).unwrap();
    let left = fleet.at("plan").join(".tylertoo-layer-x");
    std::fs::create_dir(&left).unwrap();
    std::fs::write(left.join("layer-000.rows"), "half").unwrap();
    let mut failing = fleet.job(None, "plan");
    failing.convert.sort_key = Some("nope".into());
    fleet.run("other", &failing).unwrap_err();
    failing = fleet.job(None, "plan");
    failing.convert.filter = Some("crop = 'none such'".into());
    fleet.run("other", &failing).unwrap_err();
    fleet.run("shard", &fleet.job(Some(0), "plan")).unwrap();
    let names: Vec<_> = std::fs::read_dir(fleet.at("plan"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with("layer"))
        .collect();
    assert!(names.is_empty(), "{names:?}");
}

/// An unfinished, foreign or damaged directory is refused by name.
#[test]
fn a_bad_plan_directory_is_refused() {
    let fleet = Fleet::new(write_uneven);
    fleet.run("coarse", &fleet.job(None, "plan")).unwrap();
    let shard = || refusal(fleet.run("shard", &fleet.job(Some(0), "plan")));
    let index = fleet.at("plan").join("layers.json");
    let whole = std::fs::read_to_string(&index).unwrap();
    let edits: [(&str, &str, &str); 5] = [
        ("\"format_version\": 1", "\"format_version\": 9", "format 9"),
        ("\"wide\"", "\"../../wide\"", "not a list of layers"),
        ("\"specks\"", "\"zebra\"", "not a list of layers"),
        (
            "\"planned\": true",
            "\"planned\": false",
            "not a list of layers",
        ),
        ("\"filtered_rows\"", "\"rows\"", "damaged"),
    ];
    for (from, to, says) in edits {
        assert!(whole.contains(from), "{from}");
        std::fs::write(&index, whole.replace(from, to)).unwrap();
        let e = shard();
        assert!(e.contains(says) && e.contains("plan"), "{to}: {e}");
    }
    std::fs::write(&index, &whole[..whole.len() / 2]).unwrap();
    assert!(shard().contains("damaged"));
    std::fs::remove_file(&index).unwrap();
    assert!(shard().contains("did not finish"));

    // The coarse job starts an unfinished directory over, and touches no other.
    fleet.run("coarse", &fleet.job(None, "plan")).unwrap();
    assert_eq!(std::fs::read_to_string(&index).unwrap(), whole);
    std::fs::write(fleet.at("plan").join("notes.txt"), "mine").unwrap();
    let e = refusal(fleet.run("coarse", &fleet.job(None, "plan")));
    assert!(e.contains("notes.txt"), "{e}");
    assert!(index.exists());
    let mut inside = fleet.job(None, "plan");
    inside.convert.save_plan = Some(fleet.dir.path().to_path_buf());
    let e = refusal(fleet.run("coarse", &inside));
    assert!(e.contains("holds the input"), "{e}");
    for options in [
        fleet.job(None, "coarse.plan"),
        fleet.job(Some(0), "coarse.plan"),
    ] {
        std::fs::create_dir_all(fleet.at("coarse.plan")).unwrap();
        let e = refusal(fleet.run("coarse.plan/layers.json", &options));
        assert!(e.contains("OUTPUT") && e.contains("plan"), "{e}");
    }
}
