//! [`RowLevels`] of a shard against the monolith's.

use super::super::convert::{ConvertOptions, LevelPlan};
use super::super::entry::{Draw, RowLevels};
use super::*;
use geo::{LineString, Point, Polygon};
use proptest::prelude::*;

/// Points in clumps, three chains of short segments, dust polygons and large
/// ones, interleaved, one row group each. Row 5 is empty and rows 40.. are
/// what the `filter` case drops.
fn fixture() -> Vec<Geometry<f64>> {
    let square = |x: f64, y: f64, half: f64| {
        Geometry::Polygon(Polygon::new(
            LineString::from(vec![
                (x - half, y - half),
                (x + half, y - half),
                (x + half, y + half),
                (x - half, y + half),
                (x - half, y - half),
            ]),
            vec![],
        ))
    };
    let mut geoms = Vec::new();
    for i in 0..120 {
        let t = f64::from(i);
        geoms.push(Geometry::Point(Point::new(
            -60.0 + t,
            f64::from(i % 5) * 0.01,
        )));
        geoms.push(Geometry::LineString(LineString::from(vec![
            (-60.0 + t, 10.0),
            (-59.0 + t, 10.0),
        ])));
        geoms.push(square(20.0 + t * 0.011, 30.0, 0.005));
        geoms.push(square(-60.0 + t, 45.0, 0.02 * (1.0 + t)));
        geoms.push(Geometry::LineString(LineString::from(vec![
            (-60.0 + t, -20.0),
            (-59.9 + t, -20.0 + 0.05 * t),
        ])));
    }
    geoms[5] = Geometry::LineString(LineString::new(vec![]));
    geoms
}

/// The front half's tables, ready for pass 2, and the row groups (here: the
/// file rows) they are addressed over.
#[derive(Debug)]
struct Tables {
    min_levels: Vec<u8>,
    kinds: Option<Vec<FeatureKind>>,
    carriers: Vec<CarrierRows>,
    chains: Vec<Option<CoalesceTable>>,
    emitted: Vec<EmitLevel>,
    rows: Vec<usize>,
}

fn tables(input: &Path, options: &ConvertOptions) -> Tables {
    let source = ConvertSource::single(crate::input::InputSource::from_path(input).unwrap());
    let diagnostics = crate::diagnostics::Diagnostics::default();
    let options =
        super::super::convert::normalize_convert_options(&source, options, &diagnostics).unwrap();
    let front = run_front_half(
        &source,
        &options,
        &mut RssTracker::new(false, "test"),
        &diagnostics,
        None,
    )
    .unwrap();
    let rows = front.preflight.selected_row_groups.as_ref().map_or_else(
        || (0..front.plan.tables.min_levels.len()).collect(),
        |s| s.parts()[0].clone(),
    );
    let mut t = front.plan.tables;
    let (planned, mut skipped) = partition_emitted_levels(&t.level_specs, &t.counts);
    let (kept, _) = apply_level_ceiling(
        &planned,
        options.zoom_ceiling,
        &mut skipped,
        &mut t.cluster_tables,
        &mut t.carriers,
    )
    .unwrap();
    let (chains, _) = pass2_coalesce(
        t.coalesce_build,
        CoalescePlan {
            planned: &planned,
            kept,
            finest: t.finest,
        },
    )
    .unwrap();
    let mut emitted = planned;
    emitted.truncate(kept);
    assert_eq!(rows.len(), t.min_levels.len());
    Tables {
        min_levels: t.min_levels,
        kinds: t.kinds,
        carriers: t.carriers,
        chains,
        emitted,
        rows,
    }
}

impl Tables {
    /// The levels from emitted level `from` on, as a shard lists them.
    fn levels(&self, from: usize) -> Vec<u8> {
        self.emitted[from..].iter().map(|e| e.orig).collect()
    }

    fn row_levels<'a>(&'a self, from: usize, emitted: &'a [u8]) -> RowLevels<'a> {
        RowLevels {
            min_levels: &self.min_levels,
            kinds: self.kinds.as_deref(),
            carriers: &self.carriers,
            chains: &self.chains[from..],
            emitted,
        }
    }
}

fn options() -> ConvertOptions {
    ConvertOptions {
        levels: LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 7,
        },
        ..Default::default()
    }
}

/// Assert that `shard`, whose rows are `whole`'s rows `shard.rows`, gives them
/// what the monolith draws at the levels both write: `whole`'s
/// from emitted level `from` on, the shard's from `shard_from`. How many
/// chains and squares the shard draws.
fn shard_agrees(whole: &Tables, from: usize, shard: &Tables, shard_from: usize) -> [usize; 2] {
    let mut seen = [0; 2];
    let levels = whole.levels(from);
    assert_eq!(levels, shard.levels(shard_from));
    let a = whole.row_levels(from, &levels);
    let b = shard.row_levels(shard_from, &levels);
    for (local, &g) in shard.rows.iter().enumerate() {
        for j in 0..levels.len() {
            let draw = b.draw(local, j);
            assert_eq!(draw, a.draw(g, j), "row {g} level {j}");
            seen[0] += usize::from(draw == Some(Draw::Chain));
            seen[1] += usize::from(draw == Some(Draw::Square));
        }
    }
    seen
}

/// A shard replays the plan with its chains and carriers trimmed to the rows
/// it reads and the zooms it writes. At every level it writes, its rows must
/// be in the state the monolith's are in, over the same levels.
#[test]
fn a_shard_answers_as_the_monolith_at_every_level_it_writes() {
    const PIVOT: u8 = 5;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    let plan = dir.path().join("convert.plan");
    super::super::testutil::write_one_row_groups(&input, &fixture(), true, None);
    let whole = tables(
        &input,
        &ConvertOptions {
            save_plan: Some(plan.clone()),
            ..options()
        },
    );
    let (mut chains, mut squares, mut trimmed) = (0, 0, 0);
    // z5 tiles over the dust at (20, 30) and the chains at lat 10.
    for (x, y) in [(17, 13), (13, 15)] {
        let id = crate::pmtiles_writer::tile_id(PIVOT, x, y);
        let shard = tables(
            &input,
            &ConvertOptions {
                plan: Some(plan.clone()),
                shard: Some(crate::shard::TileRange::new(PIVOT, id, id).unwrap()),
                ..options()
            },
        );
        assert!(shard.rows.len() < whole.rows.len(), "the shard prunes rows");
        trimmed += whole.rows.len() - shard.rows.len();
        let written = |t: &Tables| {
            t.emitted
                .iter()
                .position(|e| e.zoom.unwrap() >= PIVOT)
                .unwrap()
        };
        let [c, q] = shard_agrees(&whole, written(&whole), &shard, written(&shard));
        chains += c;
        squares += q;
    }
    assert!(
        chains > 0 && squares > 0,
        "{chains} {squares}, trimmed {trimmed}"
    );
}

/// Any tables pass 1 could hand over, and more: carriers and chain keys may
/// name any row, assigned or not, of any kind. The second value is a shard's
/// share of the rows and the first level it writes.
fn any_tables() -> impl Strategy<Value = (Tables, (Vec<bool>, usize))> {
    let some_rows = |n: usize| prop::collection::vec(prop::bool::weighted(0.2), n);
    (1..7usize, 0..30usize).prop_flat_map(move |(planned, n)| {
        let level = prop_oneof![9 => 0..planned as u8, 1 => Just(UNASSIGNED_LEVEL)];
        let kind = prop::sample::select(vec![
            FeatureKind::Point,
            FeatureKind::Line,
            FeatureKind::Polygon,
        ]);
        let emitted =
            prop::sample::subsequence((0..planned as u8).collect::<Vec<_>>(), 1..=planned);
        (
            prop::collection::vec(level, n),
            prop::option::of(prop::collection::vec(kind, n)),
            prop::collection::vec(some_rows(n), planned),
            prop::collection::vec(prop::option::of(some_rows(n)), planned),
            emitted,
            (
                prop::collection::vec(any::<bool>(), n),
                any::<prop::sample::Index>(),
            ),
        )
            .prop_map(
                |(min_levels, kinds, carriers, chains, emitted, (kept, pivot))| {
                    let named =
                        |rows: Vec<bool>| rows.into_iter().enumerate().filter(|r| r.1).map(|r| r.0);
                    let chain = |rows| named(rows).map(|g| (g, (Default::default(), 1))).collect();
                    let pivot = pivot.index(emitted.len());
                    let tables = Tables {
                        rows: (0..min_levels.len()).collect(),
                        carriers: carriers
                            .into_iter()
                            .map(|c| named(c).collect::<Vec<_>>().into())
                            .collect(),
                        // Only lines are coalesced, so without kinds nothing is.
                        chains: chains
                            .into_iter()
                            .take(emitted.len())
                            .map(|c| c.filter(|_| kinds.is_some()).map(chain))
                            .collect(),
                        emitted: emitted
                            .into_iter()
                            .map(|orig| EmitLevel {
                                orig,
                                gsd: 1.0,
                                zoom: None,
                                hint: 0,
                            })
                            .collect(),
                        min_levels,
                        kinds,
                    };
                    (tables, (kept, pivot))
                },
            )
    })
}

impl Tables {
    /// The tables a shard holds that reads the rows `kept` and writes from
    /// emitted level `pivot` on: moved to its rows as
    /// `rebase_plan_for_shard` moves them, with nothing for coarser levels.
    fn shard(&self, kept: &[bool], pivot: usize) -> Self {
        let rows: Vec<usize> = (0..kept.len()).filter(|&g| kept[g]).collect();
        let local = |g: usize| rows.binary_search(&g).ok();
        let first = usize::from(self.emitted[pivot].orig);
        let carriers = self
            .carriers
            .iter()
            .enumerate()
            .map(|(level, c)| match level < first {
                true => CarrierRows::default(),
                false => c.iter().filter_map(local).collect::<Vec<_>>().into(),
            });
        let chains = self.chains.iter().enumerate().map(|(j, table)| {
            let keys = table.as_ref()?.keys().copied();
            let keys = keys.filter(|_| j >= pivot).filter_map(local);
            Some(keys.map(|g| (g, (Default::default(), 1))).collect())
        });
        Self {
            min_levels: rows.iter().map(|&g| self.min_levels[g]).collect(),
            kinds: self
                .kinds
                .as_ref()
                .map(|k| rows.iter().map(|&g| k[g]).collect()),
            carriers: carriers.collect(),
            chains: chains.collect(),
            emitted: self.emitted.clone(),
            rows,
        }
    }
}

proptest! {
    #[test]
    fn any_shard_answers_as_the_monolith((whole, (kept, pivot)) in any_tables()) {
        let shard = whole.shard(&kept, pivot);
        shard_agrees(&whole, pivot, &shard, pivot);
    }
}
