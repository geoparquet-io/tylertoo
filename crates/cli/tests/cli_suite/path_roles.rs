//! No run writes over a file it reads, or writes one file twice, however the
//! paths are spelled.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

fn fixture(name: &str) -> std::path::PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/streaming");
    let path = path.join(name);
    assert!(
        std::fs::metadata(&path).unwrap().len() > 1000,
        "git lfs pull"
    );
    path
}

fn run(dir: &Path, args: &[String]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tylertoo"))
        .current_dir(dir)
        .env("RUST_LOG", "error")
        .args(args)
        .output()
        .unwrap()
}

fn words(args: &str) -> Vec<String> {
    args.split_whitespace().map(String::from).collect()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every file under `dir`, by path.
fn contents(dir: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() && !path.is_symlink() {
            found.extend(contents(&path));
        } else if let Ok(bytes) = std::fs::read(&path) {
            found.insert(path, bytes);
        }
    }
    found
}

/// A directory with real inputs of every kind a command reads.
fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::create_dir_all(at("parts")).unwrap();
    for to in ["in.parquet", "parts/a.parquet", "parts/b.parquet"] {
        std::fs::copy(fixture("sharding-grid.parquet"), at(to)).unwrap();
    }
    std::fs::write(at("list.txt"), "parts/a.parquet\nparts/b.parquet\n").unwrap();
    for made in [
        "overview in.parquet levels.parquet --max-zoom 3 --save-plan levels.plan",
        "tiles in.parquet a.pmtiles --max-zoom 3",
        "tiles in.parquet b.pmtiles --max-zoom 3 --layer-name b",
        "shard-plan in.parquet -o fleet.json --shards 2 --pivot 2",
    ] {
        let out = run(dir.path(), &words(made));
        assert!(out.status.success(), "{made}\n{}", stderr(&out));
    }
    dir
}

/// Other names for the file at `name` in `dir`, which need not exist.
fn spellings(dir: &Path, name: &str) -> Vec<String> {
    let _ = std::os::unix::fs::symlink(".", dir.join("here"));
    let flat = name.replace('/', "-");
    let (link, chain) = (format!("link-{flat}"), format!("chain-{flat}"));
    let _ = std::os::unix::fs::symlink(name, dir.join(&link));
    let _ = std::os::unix::fs::symlink(&link, dir.join(&chain));
    let mut all = vec![
        name.to_string(),
        format!("./{name}"),
        format!("parts/../{name}"),
        format!("here/{name}"),
        dir.join(name).to_str().unwrap().to_string(),
        link,
        chain,
    ];
    if dir.join(name).is_file() {
        let hard = format!("hard-{flat}");
        let _ = std::fs::hard_link(dir.join(name), dir.join(&hard));
        all.push(hard);
    }
    all
}

/// Each run below puts a write, `@`, on a file the run already names.
#[test]
fn a_write_never_lands_on_another_path_of_the_run() {
    // The file at stake, the two options, and the run.
    let cases = [
        ("in.parquet", "OUTPUT", "INPUT", "tiles in.parquet @"),
        (
            "in.parquet",
            "--keep-overview",
            "INPUT",
            "tiles in.parquet o.pmtiles --keep-overview @",
        ),
        (
            "in.parquet",
            "--save-plan",
            "INPUT",
            "tiles in.parquet o.pmtiles --save-plan @",
        ),
        (
            "in.parquet",
            "--bake",
            "INPUT",
            "tiles in.parquet o.pmtiles --bake @",
        ),
        (
            "in.parquet",
            "--bake",
            "--mask",
            "tiles parts/a.parquet o.pmtiles --mask in.parquet --bake @",
        ),
        (
            "levels.plan",
            "--bake",
            "--plan",
            "tiles in.parquet o.pmtiles --plan levels.plan --bake @",
        ),
        (
            "o.baked",
            "--report",
            "--bake",
            "tiles in.parquet o.pmtiles --bake o.baked --report @",
        ),
        (
            "o.baked",
            "--bake",
            "--keep-overview",
            "tiles in.parquet o.pmtiles --keep-overview o.baked --bake @",
        ),
        (
            "a.pmtiles",
            "--output",
            "ARCHIVE",
            "bake in.parquet a.pmtiles -o @",
        ),
        (
            "in.parquet",
            "--save-plan",
            "INPUT",
            "tiles in.parquet --plan-only --save-plan @",
        ),
        (
            "in.parquet",
            "--report",
            "INPUT",
            "tiles in.parquet o.pmtiles --report @",
        ),
        (
            "in.parquet",
            "OUTPUT",
            "--mask",
            "tiles parts/a.parquet @ --mask in.parquet",
        ),
        (
            "levels.plan",
            "OUTPUT",
            "--plan",
            "tiles in.parquet @ --plan levels.plan",
        ),
        (
            "fleet.json",
            "OUTPUT",
            "--shard-plan",
            "tiles in.parquet @ --shard 0/2 --shard-plan fleet.json",
        ),
        (
            "fleet.json",
            "--report",
            "--shard-plan",
            "tiles in.parquet o.pmtiles --shard coarse --shard-plan fleet.json --report @",
        ),
        ("parts/b.parquet", "OUTPUT", "INPUT", "tiles parts @"),
        (
            "parts/b.parquet",
            "OUTPUT",
            "INPUT",
            "tiles parts/*.parquet @",
        ),
        (
            "parts/b.parquet",
            "--report",
            "INPUT",
            "tiles parts o.pmtiles --report @",
        ),
        (
            "parts/b.parquet",
            "OUTPUT",
            "--files-from",
            "tiles --files-from list.txt @",
        ),
        (
            "list.txt",
            "--report",
            "--files-from",
            "tiles --files-from list.txt o.pmtiles --report @",
        ),
        (
            "in.parquet",
            "OUTPUT",
            "INPUT",
            "tiles in.parquet @ --shards 2 --pivot 2",
        ),
        (
            "in.parquet",
            "--keep-overview",
            "INPUT",
            "tiles in.parquet o.pmtiles --shards 2 --pivot 2 --keep-overview @",
        ),
        ("in.parquet", "OUTPUT", "INPUT", "overview in.parquet @"),
        (
            "in.parquet",
            "--save-plan",
            "INPUT",
            "overview in.parquet o.parquet --save-plan @",
        ),
        ("parts/a.parquet", "OUTPUT", "INPUT", "overview parts @"),
        (
            "levels.parquet",
            "OUTPUT",
            "INPUT",
            "export-pmtiles levels.parquet @",
        ),
        (
            "levels.parquet",
            "--report",
            "INPUT",
            "export-pmtiles levels.parquet o.pmtiles --report @",
        ),
        ("a.pmtiles", "OUTPUT", "INPUT", "decode a.pmtiles @"),
        (
            "a.pmtiles",
            "--report",
            "INPUT",
            "decode a.pmtiles o.parquet --report @",
        ),
        (
            "a.pmtiles",
            "OUTPUT",
            "INPUT",
            "merge @ a.pmtiles b.pmtiles",
        ),
        (
            "b.pmtiles",
            "--report",
            "INPUT",
            "merge o.pmtiles a.pmtiles b.pmtiles --report @",
        ),
        (
            "a.pmtiles",
            "OUTPUT",
            "--band",
            "pyramid @ --band 0-3:a.pmtiles:a",
        ),
        (
            "levels.parquet",
            "--report",
            "--band",
            "pyramid o.pmtiles --band 0-3:levels.parquet:a --report @",
        ),
        (
            "parts/a.parquet",
            "OUTPUT",
            "--band",
            "pyramid @ --band 0-3:parts:a",
        ),
        (
            "in.parquet",
            "--output",
            "INPUT",
            "shard-plan in.parquet --shards 2 -o @",
        ),
        (
            "parts/a.parquet",
            "--output",
            "--files-from",
            "shard-plan --files-from list.txt --shards 2 -o @",
        ),
        // Two writes.
        (
            "o.pmtiles",
            "--report",
            "OUTPUT",
            "tiles in.parquet o.pmtiles --report @",
        ),
        (
            "o.pmtiles",
            "--keep-overview",
            "OUTPUT",
            "tiles in.parquet o.pmtiles --keep-overview @",
        ),
        (
            "o.pmtiles",
            "--save-plan",
            "OUTPUT",
            "tiles in.parquet o.pmtiles --save-plan @",
        ),
        (
            "k.parquet",
            "--save-plan",
            "--keep-overview",
            "tiles in.parquet o.pmtiles --keep-overview k.parquet --save-plan @",
        ),
        (
            "o.parquet",
            "--save-plan",
            "OUTPUT",
            "overview in.parquet o.parquet --save-plan @",
        ),
        (
            "o.pmtiles",
            "--report",
            "OUTPUT",
            "pyramid o.pmtiles --band 0-3:a.pmtiles:a --report @",
        ),
        // Files the run keeps beside or for its output.
        (
            "o.pmtiles.partial",
            "--report",
            "OUTPUT",
            "tiles in.parquet o.pmtiles --report @",
        ),
        (
            "o.pmtiles.build/r.json",
            "--report",
            "--shards",
            "tiles in.parquet o.pmtiles --shards 2 --pivot 2 --report @",
        ),
        (
            "scratch/k.parquet",
            "--keep-overview",
            "--shard-dir",
            "tiles in.parquet o.pmtiles --shards 2 --pivot 2 --shard-dir scratch --keep-overview @",
        ),
    ];
    let dir = workspace();
    std::thread::scope(|scope| {
        for (file, one, other, args) in cases {
            for (i, spelling) in spellings(dir.path(), file).into_iter().enumerate() {
                let mut args = words(&args.replace('@', &spelling));
                args.push("--force".into());
                if ["--plan-only", "bake"]
                    .iter()
                    .any(|a| args.iter().any(|b| a == b))
                    && i % 2 == 0
                {
                    args.pop();
                }
                let dir = dir.path();
                scope.spawn(move || {
                    let out = run(dir, &args);
                    let text = stderr(&out);
                    assert_eq!(out.status.code(), Some(2), "{args:?}\n{text}");
                    assert!(
                        text.contains(one) && text.contains(other) && !text.contains("use --force"),
                        "{args:?} must name {one} and {other}\n{text}"
                    );
                });
            }
        }
    });
    let intact = contents(dir.path());
    for name in ["in.parquet", "parts/a.parquet", "parts/b.parquet"] {
        let read = &intact[&dir.path().join(name)];
        assert!(
            *read == std::fs::read(fixture("sharding-grid.parquet")).unwrap(),
            "{name}"
        );
    }
    let made = |name: &str| intact.keys().any(|p| p.ends_with(name));
    assert!(!made("o.pmtiles") && !made("o.parquet") && !made("k.parquet"));
}

/// Four outputs and the input, each on one of five files: the run works when
/// all five differ, writes each kind of file where it was asked to, and is
/// refused otherwise.
#[test]
fn every_assignment_of_paths_is_refused_or_keeps_every_file() {
    const ROLES: [&str; 4] = ["OUTPUT", "--report", "--keep-overview", "--save-plan"];
    let source = std::fs::read(fixture("sharding-grid.parquet")).unwrap();
    let cases: Vec<[usize; 4]> = (0..625)
        .map(|n: usize| [n % 5, n / 5 % 5, n / 25 % 5, n / 125])
        .collect();
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get().min(12));
    let accepted: usize = std::thread::scope(|scope| {
        let mut running = Vec::new();
        for chunk in cases.chunks(cases.len().div_ceil(workers)) {
            let source = &source;
            running.push(scope.spawn(move || {
                let mut accepted = 0;
                for files in chunk {
                    let dir = tempfile::tempdir().unwrap();
                    std::fs::create_dir(dir.path().join("parts")).unwrap();
                    std::fs::write(dir.path().join("f0"), source).unwrap();
                    for old in 1..5 {
                        std::fs::write(dir.path().join(format!("f{old}")), "old").unwrap();
                    }
                    let path = |role: usize| {
                        let all = spellings(dir.path(), &format!("f{}", files[role]));
                        all[(files.iter().sum::<usize>() + role) % all.len()].clone()
                    };
                    let mut args = words("tiles f0");
                    args.push(path(0));
                    args.extend(words("--max-zoom 2 --force --workers 2"));
                    for (role, option) in ROLES.iter().enumerate().skip(1) {
                        args.extend([(*option).to_string(), path(role)]);
                    }
                    let out = run(dir.path(), &args);
                    let distinct = (0..4).all(|i| files[i] != 0 && !files[..i].contains(&files[i]));
                    let text = stderr(&out);
                    let code = if distinct { 0 } else { 2 };
                    assert_eq!(out.status.code(), Some(code), "{args:?}\n{text}");
                    assert!(
                        std::fs::read(dir.path().join("f0")).unwrap() == *source,
                        "{args:?}"
                    );
                    if !distinct {
                        continue;
                    }
                    accepted += 1;
                    for (role, magic) in [&b"PMTiles"[..], b"{", b"PAR1"].iter().enumerate() {
                        let written = std::fs::read(dir.path().join(path(role))).unwrap();
                        assert!(written.starts_with(magic), "{}: {args:?}", ROLES[role]);
                    }
                    let plan = std::fs::read(dir.path().join(path(3))).unwrap();
                    assert!(plan.len() > 3 && !plan.starts_with(b"old"), "{args:?}");
                }
                accepted
            }));
        }
        running.into_iter().map(|r| r.join().unwrap()).sum()
    });
    assert_eq!(accepted, 24);
}

/// What the rule must let through: a new file in the input's directory, one
/// input read twice, and a sink that keeps nothing.
#[test]
fn paths_that_share_no_file_are_accepted() {
    let dir = workspace();
    for args in [
        "tiles parts parts/new.pmtiles --max-zoom 2",
        "overview in.parquet parts/c.levels --max-zoom 2 --mask in.parquet",
        "tiles in.parquet sink.pmtiles --max-zoom 2 --report /dev/null",
        "pyramid p.pmtiles --band 0-1:in.parquet:a --band 2-3:in.parquet:b",
        "shard-plan parts -o parts/fleet.json --shards 2 --pivot 2",
    ] {
        let out = run(dir.path(), &words(args));
        assert!(out.status.success(), "{args}\n{}", stderr(&out));
    }
}

/// Links that never end are no file of the run, and a long chain is followed.
#[cfg(unix)]
#[test]
fn links_are_followed_as_far_as_they_can_be_opened() {
    use std::os::unix::fs::symlink;
    let dir = workspace();
    let at = |name: &str| dir.path().join(name);
    std::fs::create_dir(at("l")).unwrap();
    symlink("loop/child", at("l/loop")).unwrap();
    symlink("b/x", at("a")).unwrap();
    symlink("a/x", at("b")).unwrap();
    // macOS follows 32.
    for (first, last) in [("in", "in.parquet"), ("old", "p.pmtiles"), ("new", "gone")] {
        symlink(last, at(&format!("{first}0"))).unwrap();
        for i in 1..30 {
            symlink(format!("{first}{}", i - 1), at(&format!("{first}{i}"))).unwrap();
        }
    }
    let deep = "d/".repeat(10_000) + "out";
    for (args, code) in [
        ("tiles in.parquet l/loop/x --force --max-zoom 2", 2),
        ("overview in.parquet l/loop --force --max-zoom 2", 1),
        // An archive replaces the link itself.
        ("tiles in.parquet l/loop --force --max-zoom 2", 0),
        ("tiles in.parquet a --force --max-zoom 2", 0),
        (&*format!("tiles in.parquet {deep} --max-zoom 2"), 2),
        ("tiles in.parquet in29 --force --max-zoom 2", 2),
        (
            "tiles in.parquet new29 --report gone --force --max-zoom 2",
            2,
        ),
        ("tiles in.parquet old29 --force --max-zoom 2", 0),
    ] {
        let out = run(dir.path(), &words(args));
        let args = &args[..args.len().min(80)];
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args}\n{:.300}",
            stderr(&out)
        );
    }
}

/// Baking into the input is allowed, since stripping gives it back.
#[test]
fn a_file_can_be_baked_and_stripped_in_place() {
    let dir = workspace();
    let source = std::fs::read(dir.path().join("in.parquet")).unwrap();
    for spelling in spellings(dir.path(), "in.parquet") {
        for args in [
            format!("bake in.parquet a.pmtiles -o {spelling} --force"),
            format!("stats {spelling}"),
            format!("bake --strip {spelling} -o in.parquet --force"),
        ] {
            let out = run(dir.path(), &words(&args));
            assert!(out.status.success(), "{args}\n{}", stderr(&out));
        }
        assert!(std::fs::read(dir.path().join("in.parquet")).unwrap() == source);
    }
}

/// The private input stays private, and no umask narrows a shared one.
#[test]
fn a_bake_in_place_keeps_the_mode_of_its_input() {
    use std::os::unix::fs::PermissionsExt;
    let dir = workspace();
    let file = dir.path().join("in.parquet");
    for mode in [0o600, 0o400, 0o666] {
        std::fs::set_permissions(&file, PermissionsExt::from_mode(mode)).unwrap();
        for args in [
            "bake in.parquet a.pmtiles -o in.parquet --force",
            "bake --strip in.parquet -o in.parquet --force",
        ] {
            let out = run(dir.path(), &words(args));
            assert!(out.status.success(), "{args}\n{}", stderr(&out));
            let now = std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
            assert_eq!(now, mode, "{args}: {now:o} from {mode:o}");
        }
    }
}

/// The disk fills in the data, then in the archive.
#[test]
fn a_bake_that_cannot_write_names_its_output() {
    let dir = workspace();
    let data = std::fs::metadata(dir.path().join("in.parquet")).unwrap();
    for blocks in [1, data.len() / 512 + 1] {
        let bake = format!(
            "trap '' XFSZ; ulimit -f {blocks}; exec '{}' bake in.parquet a.pmtiles -o out.parquet",
            env!("CARGO_BIN_EXE_tylertoo")
        );
        let out = Command::new("sh")
            .current_dir(dir.path())
            .args(["-c", &bake])
            .output()
            .unwrap();
        let text = stderr(&out);
        assert!(text.starts_with("Error: out.parquet: "), "{blocks}: {text}");
    }
}
