//! A sharded build over feature-once files (#840) merges to the unsharded
//! archive, and each shard's kept overview holds the rows of the whole one.

use std::collections::BTreeMap;
use std::path::Path;

use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, UInt64Type};
use proptest::prelude::*;

use super::convert::ConvertOptions;
use super::export::{ExportOptions, ValveScope};
use super::levels::reader::LevelsReader;
use super::memory::MemoryBudget;
use super::pass2_tests::{cases, clustered, input, shown, zooms};
use super::read::{ReadFlow, ReadTuning};
use super::simplify::CollapseMode;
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

proptest! {
    // A whole build, a coarse job and up to three shards a case.
    #![proptest_config(cases(6))]
    #[test]
    fn any_shards_merge_to_the_unsharded_archive(
        input in input(10..60),
        (pivot, more, shards) in (1u8..7, 0u8..2, 1usize..4),
        (cluster, coalesce_lines, keep, tile_scope) in any::<(bool, bool, bool, bool)>(),
        collapse in prop_oneof![
            Just(CollapseMode::Drop), Just(CollapseMode::Point), Just(CollapseMode::Square),
        ],
        limit in proptest::option::of(100usize..3000),
        max_row_group_size in 1usize..40,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let input = input.write(dir.path()).path;
        let mut convert = ConvertOptions {
            coalesce_lines,
            max_row_group_size,
            ..zooms(0, pivot + more)
        };
        convert.simplify.collapse = collapse;
        if cluster {
            convert = clustered(convert);
        }
        let run = |name: &str, shard: Option<TilesShard>, plan: (Option<&str>, Option<&str>)| {
            let mut convert = convert.clone();
            convert.save_plan = plan.0.map(at);
            convert.plan = plan.1.map(at);
            let options = TilesOptions {
                convert,
                export: ExportOptions {
                    tile_size_limit: limit,
                    valve_scope: if tile_scope { ValveScope::Tile } else { ValveScope::Smooth },
                    ..Default::default()
                },
                layer_name: Some("l".into()),
                keep_overview: keep.then(|| at(&format!("{name}.parquet"))),
                shard,
                ..Default::default()
            };
            convert_to_pmtiles(&TilesInput::Path(input.clone()), &at(name), &options)
        };
        match run("whole", None, (None, None)) {
            // No feature to draw.
            Err(TilesError::Convert(e)) if convert_produced_nothing(&e) => return Ok(()),
            // The files of an input disagree on a second geometry's edges.
            Err(e) if keep && e.to_string().contains("edges") => return Ok(()),
            whole => drop(whole.unwrap()),
        }
        let cut = ShardPlan::compute(
            &ConvertSource::resolve_path(&input).unwrap(),
            pivot,
            shards,
        )
        .unwrap();
        let job = |role, range| {
            Some(TilesShard::new(role, range, pivot, cut.cut_digest_hex(), None))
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
        merge_shards(&parts, &at("merged"), &MergeOptions::default()).unwrap();
        prop_assert!(tiles(&at("whole")) == tiles(&at("merged")), "the archives differ");

        if keep {
            for part in (0..shards).filter(|i| converted[i + 1]) {
                let part = at(&format!("shard{part}.parquet"));
                let report = super::check::validate_file(part).unwrap();
                prop_assert!(report.is_valid(), "{:?}", report.checks);
                let points = report.checks.iter().find(|c| c.name == "cluster_sum_invariant");
                prop_assert_eq!(points.is_some(), cluster);
                prop_assert!(points.is_none_or(|c| c.message.starts_with("not applicable")));
            }
            let whole = rows(&at("whole.parquet"));
            for (part, _) in parts.iter().zip(converted).filter(|(_, c)| *c) {
                let part = part.with_extension("parquet");
                // It lacks rows or levels, so it is no source for another build.
                let again = TilesOptions { convert: zooms(0, 1), ..Default::default() };
                let again = convert_to_pmtiles(&TilesInput::Path(part.clone()), &at("again"), &again);
                prop_assert!(again.is_err(), "{:?} taken for a whole file", part);
                let part = rows(&part);
                for (row, level) in &part.entry {
                    let first = whole.entry[row].max(part.levels.0);
                    // A partial file may keep a row that it draws nowhere.
                    prop_assert_eq!(*level, first.min(part.levels.1), "row {}", row);
                }
                for (at, drawn) in &part.drawn {
                    prop_assert_eq!(Some(drawn), whole.drawn.get(at), "{:?}", at);
                }
            }
        }
    }
}
