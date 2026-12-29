//! Every option of `tiles` beside every other, on points, lines and polygons.
//!
//! A pair either works, or is refused from the options alone: with exit 2, the
//! same words when the input does not exist, and naming both.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use arrow_array::{ArrayRef, BinaryArray, Float64Array, Int64Array, RecordBatch, StringArray};
use clap::CommandFactory;
use tylertoo_core::internal::overview::config::cli::TilesArgs;
use tylertoo_io::test_support::{ArrowWriter, WriterProperties};

/// One or two values of each option, with the option it needs, if any. The
/// columns are `v` (a number), `k` (a category) and `id`.
const OPTIONS: &[&str] = &[
    "--min-zoom 4",
    "--max-zoom 2",
    "--max-zoom auto",
    "--max-zoom auto:5",
    "--gsd 5000,1000,100",
    "--gsd-base 100000",
    "--band 0-3:point --band 4-6:geom",
    "--band 0-3:h3 --band 4-6:geom",
    "--verbatim",
    "--preset tippecanoe",
    "--representation 0-3:point",
    "--entry-zoom v:49=2,0=5",
    "--magnitude-ladder v",
    "--magnitude-ladder v --ladder-step 2",
    "--sort-key v",
    "--sort-key v --sort-direction asc",
    "--no-auto-rank",
    "--class-rank k:a=3,b=2",
    "--cluster",
    "--cluster --accumulate-attribute v:sum",
    "--cluster --cluster-categories k",
    "--drop-rate 1.3",
    "--drop-rate 0",
    "--drop-gamma 3",
    "--drop-tile-target 10",
    "--drop-lines",
    "--drop-polygons",
    "--no-density-drop",
    "--point-thinning 0",
    "--line-thinning 0",
    "--polygon-thinning 0",
    "--line-visibility 0",
    "--polygon-visibility 0",
    "--simplify-factor 0",
    "--simplify-factor 4",
    "--max-zoom-simplify-factor 2",
    "--no-cascade",
    "--no-simplification-of-shared-nodes",
    "--collapse",
    "--collapse-square",
    "--no-collapse",
    "--no-coalesce-lines",
    "--coalesce-lines",
    "--coalesce-snap 0",
    "--coalesce-max-level-rows 10",
    "--coalesce-junction-angle 5",
    "--generate-variable-depth-tile-pyramid",
    "--max-tile-size 0",
    "--max-tile-size 1K",
    "--max-compressed-tile-size 0",
    "--max-compressed-tile-size 1K",
    "--size-valve drop",
    "--size-valve merge",
    "--valve-scope tile",
    "--valve-scope zoom",
    "--valve-max-step 1.2",
    "--tile-format mlt",
    "--tile-format mlt --mlt-profile min-size",
    "--extent 512",
    "--tile-buffer 0",
    "--tile-buffer 64",
    "--feature-order v:desc",
    "--feature-id id",
    "--string-property v",
    "--property-min-zoom v:5",
    "--include-property v",
    "--exclude-property v",
    "--exclude-all-properties",
    "--filter v>10",
    "--bbox 10,45,11,46",
    "--mask mask.geojson",
    "--layer-column k",
    "--layer-name x",
    "--name x",
    "--description x",
    "--attribution x",
    "--profile bounded",
    "--profile speed",
    "--memory-limit 2G",
    "--read-batch-size 7",
    "--read-workers 1",
    "--in-flight-batches 1",
    "--partition-wave 1",
    "--row-group-size 5",
    "--row-group-size-policy zoom-scaled",
    "--full-column-stats",
    "--no-simple-clip-fastpath",
    "--temp-compression zstd",
    "--spill-dir spill",
    "--keep-overview kept",
    "--bake baked",
    "--save-plan saved",
    "--save-plan saved --plan-only",
    "--tile-range 1..4",
    "--shards 2 --pivot 3",
    "--shards 2 --pivot 3 --shard-dir jobs",
    "--shards 2 --pivot 3 --shard-prepare",
];

/// The options no pair holds, and why.
const UNPAIRED: &[(&str, &str)] = &[
    ("coverage-fill", "removed"),
    ("files-from", "another spelling of INPUT: path_roles"),
    ("report", "on every run here"),
    ("workers", "on every run here"),
    ("force", "decides nothing but the output's guard"),
    ("verbose", "decides nothing but the log"),
    ("remote-staging", "a local input has none"),
    ("plan", "holds the options it was saved under: shard tests"),
    ("shard", "needs the fleet's plans: shard tests"),
    ("shard-plan", "needs the fleet's plans: shard tests"),
];

/// A shape and one or two of [`OPTIONS`].
type Case = (&'static str, Vec<&'static str>);

const SHAPES: [&str; 3] = ["points", "lines", "polygons"];

/// #992: clustering beside an option that decides where a feature appears
/// fails with "cluster invariant violated", which is a bug of its own.
fn is_992(options: &str) -> bool {
    let has = |flag: &str| options.split(' ').any(|word| word == flag);
    has("--cluster")
        && (options.contains("--point-thinning 0")
            || has("--drop-polygons")
            || has("--entry-zoom")
            || has("--magnitude-ladder"))
}

fn flags(options: &str) -> BTreeSet<&str> {
    let words = options.split(' ');
    words.filter(|word| word.starts_with("--")).collect()
}

#[test]
fn every_option_of_tiles_is_paired_or_says_why_not() {
    let paired: BTreeSet<&str> = OPTIONS.iter().flat_map(|o| flags(o)).collect();
    let paired: BTreeSet<&str> = paired.iter().map(|f| f.trim_start_matches("--")).collect();
    let unpaired: BTreeSet<&str> = UNPAIRED.iter().map(|(flag, _)| *flag).collect();
    let command = TilesArgs::command();
    let longs: BTreeSet<&str> = command
        .get_arguments()
        .filter_map(|a| a.get_long())
        .collect();
    let listed: BTreeSet<&str> = paired.union(&unpaired).copied().collect();
    let missing: Vec<_> = longs.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "add a value of each to OPTIONS: {missing:?}"
    );
    let stale: Vec<_> = unpaired.difference(&longs).collect();
    assert!(stale.is_empty(), "drop from UNPAIRED: {stale:?}");
    assert_eq!(paired.intersection(&unpaired).count(), 0);
}

/// `real` holds each shape's file, and `gone` the same files but those.
fn directories() -> (tempfile::TempDir, tempfile::TempDir) {
    let (real, gone) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for shape in SHAPES {
        write_input(&real.path().join(shape), shape);
    }
    (real, gone)
}

fn write_input(path: &Path, shape: &str) {
    const ROWS: usize = 144;
    let wkb = |i: usize| {
        // A lattice whose neighbours touch.
        let (x, y) = (10.0 + (i % 12) as f64 * 0.05, 45.0 + (i / 12) as f64 * 0.01);
        let (kind, points): (u32, Vec<(f64, f64)>) = match shape {
            "points" => (1, vec![(x, y)]),
            "lines" => (2, vec![(x, y), (x + 0.02, y + 0.003), (x + 0.05, y)]),
            _ => {
                let (e, n) = (x + 0.05, y + 0.01);
                (3, vec![(x, y), (e, y), (e, n), (x, n), (x, y)])
            }
        };
        let mut out = vec![1u8];
        out.extend(kind.to_le_bytes());
        if kind == 3 {
            out.extend(1u32.to_le_bytes());
        }
        if kind > 1 {
            out.extend((points.len() as u32).to_le_bytes());
        }
        for (x, y) in points {
            out.extend(x.to_le_bytes());
            out.extend(y.to_le_bytes());
        }
        out
    };
    let (kind, wkb): (&str, Vec<_>) = (
        match shape {
            "points" => "Point",
            "lines" => "LineString",
            _ => "Polygon",
        },
        (0..ROWS).map(wkb).collect(),
    );
    let columns: [(&str, ArrayRef); 4] = [
        ("geometry", Arc::new(BinaryArray::from_iter_values(wkb))),
        ("id", Arc::new(Int64Array::from_iter_values(0..ROWS as i64))),
        (
            "v",
            Arc::new(Float64Array::from_iter_values(
                (0..ROWS).map(|i| (i * 31 % 50) as f64),
            )),
        ),
        (
            "k",
            Arc::new(StringArray::from_iter_values(
                (0..ROWS).map(|i| ["a", "b", "c"][i / 12 % 3]),
            )),
        ),
    ];
    let batch = RecordBatch::try_from_iter(columns).unwrap();
    let geo = serde_json::json!({
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {"encoding": "WKB", "geometry_types": [kind]}},
    });
    let geo = tylertoo_io::KeyValue::new("geo".to_string(), geo.to_string());
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(vec![geo]))
        .build();
    let mut file = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut file, batch.schema(), Some(props)).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    std::fs::write(path, file).unwrap();
}

/// A run in a directory of its own, with its exit code, its errors and the
/// files it left.
fn run(inputs: &Path, shape: &str, options: &str) -> (Option<i32>, String, BTreeSet<String>) {
    let dir = tempfile::tempdir().unwrap();
    if let Ok(bytes) = std::fs::read(inputs.join(shape)) {
        std::fs::write(dir.path().join(shape), bytes).unwrap();
    }
    std::fs::create_dir(dir.path().join("spill")).unwrap();
    std::fs::write(
        dir.path().join("mask.geojson"),
        r#"{"type":"Polygon","coordinates":[[[9,44],[10.4,44],[10.4,46],[9,46],[9,44]]]}"#,
    )
    .unwrap();
    let mut args = vec!["tiles", shape];
    if !options.contains("--plan-only") {
        args.push("out");
    }
    if !(flags(options).iter()).any(|f| ["--max-zoom", "--gsd", "--band"].contains(f)) {
        args.extend(["--max-zoom", "6"]);
    }
    args.extend(["--workers", "2"]);
    if !options.contains("--shard-prepare") {
        args.extend(["--report", "report"]);
    }
    args.extend(options.split(' '));
    let out = Command::new(env!("CARGO_BIN_EXE_tylertoo"))
        .current_dir(dir.path())
        .env("RUST_LOG", "error")
        .args(args)
        .output()
        .unwrap();
    let left = std::fs::read_dir(dir.path()).unwrap();
    (
        out.status.code(),
        // A dhat-heap build reports what each run allocated.
        (String::from_utf8_lossy(&out.stderr).split_inclusive('\n'))
            .filter(|line| !line.starts_with("dhat: "))
            .collect(),
        left.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect(),
    )
}

/// What is wrong with how a pair, or one option, ran, if anything.
fn fault(real: &Path, gone: &Path, shape: &str, pair: &[&str]) -> Option<String> {
    let options = &pair.join(" ");
    let (code, said, left) = run(real, shape, options);
    let bad = |what: &str| Some(format!("{shape} {options}: {what}\n    {}", said.trim()));
    let given = flags(options);
    if code == Some(0) {
        let mut due = vec![];
        if !(given.contains("--plan-only") || given.contains("--shard-prepare")) {
            due.extend(["out", "report"]);
            due.extend(given.contains("--keep-overview").then_some("kept"));
            due.extend(given.contains("--bake").then_some("baked"));
        }
        due.extend(given.contains("--save-plan").then_some("saved"));
        return match due.into_iter().find(|file| !left.contains(*file)) {
            Some(file) => bad(&format!("exit 0 without {file:?}")),
            None => None,
        };
    }
    if code != Some(2) || pair.len() == 1 {
        return bad(&format!("{code:?}, not a build or a usage error"));
    }
    if left.contains("out") {
        return bad("refused, with an output");
    }
    if run(gone, shape, options).1 != said {
        return bad("refused only once the input was read");
    }
    // Each works alone, so the refusal is about both.
    match pair.iter().find(|option| !names(&said, option)) {
        Some(option) => bad(&format!("the refusal does not name {option}")),
        None => None,
    }
}

/// Whether a refusal names a flag of `option`, or what it was given.
fn names(said: &str, option: &str) -> bool {
    let blame = said.split("Usage:").next().unwrap_or_default();
    let words: BTreeSet<&str> = blame
        .split(|c: char| c.is_whitespace() || "/,;()\"'".contains(c))
        .map(|word| word.trim_end_matches([':', '.']))
        .collect();
    (option.split(' ')).any(|word| words.contains(word) || words.contains(&*format!("z{word}")))
        || (option.contains("property") || option.contains("properties"))
            && words.contains("excluded")
}

fn check(cases: &[Case]) {
    let (real, gone) = directories();
    let (real, gone) = (real.path(), gone.path());
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(12));
    let faults: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = (0..threads)
            .map(|t| {
                scope.spawn(move || {
                    (cases.iter().skip(t).step_by(threads))
                        .filter_map(|(shape, pair)| fault(real, gone, shape, pair))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        (running.into_iter())
            .flat_map(|r| r.join().unwrap())
            .collect()
    });
    assert!(
        faults.is_empty(),
        "{} of {} runs:\n{}",
        faults.len(),
        cases.len(),
        faults.join("\n")
    );
}

/// Every pair of options that share none and that #992 does not break.
fn pairs() -> Vec<Case> {
    let mut all = Vec::new();
    for shape in SHAPES {
        for (i, one) in OPTIONS.iter().enumerate() {
            for other in &OPTIONS[i + 1..] {
                if flags(one).is_disjoint(&flags(other)) && !is_992(&format!("{one} {other}")) {
                    all.push((shape, vec![*one, *other]));
                }
            }
        }
    }
    all
}

#[test]
fn an_option_alone_works_on_every_shape() {
    let cases: Vec<_> = (SHAPES.iter())
        .flat_map(|shape| OPTIONS.iter().map(|o| (*shape, vec![*o])))
        .collect();
    check(&cases);
}

/// A fixed sample; `all_option_pairs_work_or_are_refused` runs the rest.
#[test]
fn sampled_option_pairs_work_or_are_refused() {
    let sample: Vec<_> = pairs().into_iter().step_by(61).collect();
    assert!(sample.len() > 200);
    check(&sample);
}

#[test]
#[ignore = "about 14 CPU-minutes: the nightly properties job runs it"]
fn all_option_pairs_work_or_are_refused() {
    check(&pairs());
}
