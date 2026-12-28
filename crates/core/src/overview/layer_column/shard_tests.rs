//! A sharded build of a `--layer-column` input (#839): every job tiles every
//! layer over the same staged files, each layer with its own plan, and joins
//! them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use arrow_array::StringArray;
use geo::{Geometry, LineString};

use super::*;
use crate::archive_index::ArchiveIndex;
use crate::merge::{merge_shards, MergeOptions};
use crate::overview::export::{AbsentOrder, ExportOptions, SizeValve, ValveScope};
use crate::overview::once_shard_tests::tiles;
use crate::overview::pass2_tests::{square, zooms};
use crate::overview::testutil::write_input_with_column;
use crate::overview::tiles::{convert_to_pmtiles, TilesShard};
use crate::shard::{ShardPlan, ShardRole};

const PIVOT: u8 = 6;
const SHARDS: usize = 3;

/// Polygons, and lines that share ends, over most of the world in tile order.
/// Four layers take turns, so that every busy tile joins them.
fn write_world(path: &Path) {
    let mut rows = Vec::new();
    for col in 0..140_u32 {
        for row in 0..42_u32 {
            let (x, y) = (-168.0 + 2.4 * f64::from(col), -50.0 + 2.4 * f64::from(row));
            let geom: Geometry<f64> = if (col + row) % 5 == 0 {
                LineString::from(vec![(x, y), (x + 2.4, y)]).into()
            } else {
                square(x, y, 1.0).into()
            };
            let crop = [Some("corn"), Some("soy"), None, Some("a:b")][((col + row) % 4) as usize];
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

/// `path`'s rows in row groups of `rows`, so that shards skip some.
fn regroup(path: &Path, to: &Path, rows: usize) {
    let file = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    let schema = file.schema().clone();
    let metadata = file
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .cloned();
    let props = tylertoo_io::test_support::WriterProperties::builder()
        .set_max_row_group_row_count(Some(rows))
        .set_key_value_metadata(metadata.map(|m| {
            m.into_iter()
                .filter(|kv| kv.key != "ARROW:schema")
                .collect()
        }))
        .build();
    let out = std::fs::File::create(to).unwrap();
    let mut writer =
        tylertoo_io::test_support::ArrowWriter::try_new(out, schema, Some(props)).unwrap();
    for batch in file.build().unwrap() {
        writer.write(&batch.unwrap()).unwrap();
    }
    writer.close().unwrap();
}

/// The staged files an unsharded run splits its layers into, regrouped. Leaves
/// the routing column out of `options`' properties, as that run does.
fn staged(input: &Path, dir: &Path, options: &mut TilesOptions) -> Vec<(String, PathBuf)> {
    let source = TilesInput::Path(input.to_path_buf()).source().unwrap();
    let idx = source.file_schema().unwrap().index_of("crop").unwrap();
    options.convert.properties = stage_columns(&source, &options.convert, idx, None).unwrap();
    let schema = source.schema().unwrap();
    let gates = Gates::new(&source, &schema, &options.convert).unwrap();
    let idx = schema.index_of("crop").unwrap();
    let (layers, _) = split(&source, &schema, idx, &gates, dir, &options.convert).unwrap();
    (layers.iter().enumerate())
        .map(|(i, layer)| {
            let to = dir.join(format!("layer-{i}.parquet"));
            regroup(&layer.path, &to, 50);
            (layer.name.clone(), to)
        })
        .collect()
}

struct Job {
    joined: PathBuf,
    /// The same join without the joint size caps.
    uncapped: PathBuf,
    /// Row groups read and in all, over the layers.
    read: (usize, usize),
}

/// One job of the fleet: every layer over its staged file, then the join.
fn run_job(
    dir: &Path,
    name: &str,
    layers: &[(String, PathBuf)],
    options: &TilesOptions,
    shard: TilesShard,
) -> Job {
    let zooms: Vec<u8> = (0..=crate::tile::MAX_ZOOM).collect();
    let (mut bands, mut sources, mut read) = (Vec::new(), Vec::new(), (0, 0));
    for (i, (layer, path)) in layers.iter().enumerate() {
        let archive = dir.join(format!("{name}-{i}.pmtiles"));
        let overview = dir.join(format!("{name}-{i}.parquet"));
        let plan = Some(dir.join(format!("layer-{i}.plan")));
        let mut options = TilesOptions {
            layer_name: Some(layer.clone()),
            layer_column: None,
            shard: Some(shard.clone()),
            ..options.clone()
        };
        match shard.role {
            ShardRole::Coarse => options.convert.save_plan = plan,
            ShardRole::Shard { .. } => options.convert.plan = plan,
        }
        let input = TilesInput::Path(path.clone());
        let mut retained = None;
        let outcome = crate::overview::tiles::convert_to_pmtiles_retaining_overview(
            &input,
            || input.source(),
            &archive,
            &options.validate().unwrap(),
            &mut (),
            Some((&overview, &mut retained, &zooms)),
            (
                AbsentOrder::Warn,
                &crate::diagnostics::Diagnostics::default(),
            ),
        )
        .unwrap();
        let TilesOutcome::Converted(report) = outcome else {
            continue;
        };
        read.0 += report.convert.row_groups_read;
        read.1 += report.convert.row_groups_total;
        if report.export.total_tiles > 0 {
            let (min, max) = (report.export.min_zoom, report.export.max_zoom);
            bands.push(Band::new(archive, layer.clone(), min, max));
            sources.push(vec![retained.unwrap()]);
        }
    }
    let (joined, uncapped) = (dir.join(name), dir.join(format!("{name}-uncapped")));
    crate::pyramid::merge_bands_with_sources(
        &bands,
        &joined,
        &BandMergeOptions::default(),
        &options.export,
        &sources,
        &zooms,
    )
    .unwrap();
    crate::pyramid::merge_bands(&bands, &uncapped).unwrap();
    Job {
        joined,
        uncapped,
        read,
    }
}

/// The merged fleet is the unsharded archive tile for tile, over-cap joins
/// beside a seam included.
fn merges_to_the_unsharded_archive(valve: SizeValve, scope: ValveScope) {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    write_world(&input);
    let source = ConvertSource::resolve_path(&input).unwrap();
    let cut = ShardPlan::compute(&source, PIVOT, SHARDS).unwrap();
    let case = format!("{valve:?} {scope:?}");
    let dir = dir.path();
    let mut options = TilesOptions {
        convert: zooms(0, PIVOT + 1),
        export: ExportOptions {
            tile_size_limit: Some(300),
            compressed_tile_size_limit: None,
            size_valve: valve,
            valve_scope: scope,
            ..Default::default()
        },
        layer_column: Some("crop".into()),
        ..Default::default()
    };
    options.convert.spill_dir = Some(dir.to_path_buf());
    let whole = dir.join("whole");
    convert_to_pmtiles(&TilesInput::Path(input.clone()), &whole, &options).unwrap();

    let layers = staged(&input, dir, &mut options);
    assert_eq!(layers.len(), 4);
    let job = |role, range| TilesShard::new(role, range, PIVOT, cut.cut_digest_hex(), None);
    let coarse = run_job(
        dir,
        "coarse",
        &layers,
        &options,
        job(ShardRole::Coarse, None),
    );
    let mut parts = vec![coarse.joined];
    let mut read = (0, 0);
    // The pivot tiles each shard owns, and those its join refitted.
    let (mut owner, mut refitted) = (BTreeMap::new(), BTreeSet::new());
    for index in 0..SHARDS {
        let role = ShardRole::Shard {
            index,
            shards: SHARDS,
        };
        let shard = job(role, Some(cut.range(index).unwrap()));
        let part = run_job(dir, &format!("shard{index}"), &layers, &options, shard);
        read = (read.0 + part.read.0, read.1 + part.read.1);
        let (fitted, joined) = (tiles(&part.joined), tiles(&part.uncapped));
        for tile in ArchiveIndex::open(&part.joined).unwrap().tiles() {
            let tile = tile.unwrap();
            if tile.z == PIVOT {
                owner.insert((tile.x, tile.y), index);
                if fitted[&tile.id] != joined[&tile.id] {
                    refitted.insert((tile.x, tile.y));
                }
            }
        }
        parts.push(part.joined);
    }
    assert!(read.0 < read.1, "{case}: every shard read every row group");
    let at_seam = |&&(x, y): &&(u32, u32)| {
        [(x + 1, y), (x, y + 1)]
            .iter()
            .any(|next| owner.get(next).is_some_and(|o| *o != owner[&(x, y)]))
    };
    let seam = refitted.iter().filter(at_seam).count();
    assert!(seam > 0, "{case}: no refitted tile at a seam");

    let merged = dir.join("merged");
    merge_shards(&parts, &merged, &MergeOptions::default()).unwrap();
    let (whole, merged) = (tiles(&whole), tiles(&merged));
    let differ: Vec<_> = (whole.keys().chain(merged.keys()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|id| whole.get(id) != merged.get(id))
        .map(|&id| crate::pmtiles_writer::tile_id_to_zxy(id).unwrap())
        .collect();
    eprintln!(
        "{case}: {} tiles, {} refitted at the pivot, {seam} at a seam, {} differ",
        whole.len(),
        refitted.len(),
        differ.len()
    );
    assert!(differ.is_empty(), "{case}: {differ:?} differ");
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
