//! What `--save-plan DIR` writes and `--plan DIR` reads under
//! `--layer-column` (#839): each layer's staged rows and convert plan, and
//! an index, written last, that names the layers.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{LayerColumnError, Staged, MAX_LAYERS};
use crate::input_set::ConvertSource;
use crate::overview::convert::{ConvertOptions, InvalidOption};
use crate::overview::plan_state::{Fingerprint, SelectionRule};
use crate::overview::tiles::TilesError;

const INDEX: &str = "layers.json";
const FORMAT_VERSION: u32 = 1;
/// The largest index read: [`MAX_LAYERS`] names, however long, and the input's parts.
const MAX_INDEX_BYTES: u64 = 256 << 20;
/// The prefix of everything the split stages under a temporary name.
pub(super) const TEMP_PREFIX: &str = ".tylertoo-layer-";
/// Row groups of a kept split, small enough that a shard skips some.
pub(super) const ROW_GROUP_ROWS: usize = if cfg!(test) { 50 } else { 65_536 };

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    format_version: u32,
    /// The original input and the options, the routing column's among them.
    fingerprint: Fingerprint,
    /// In name order: layer `i` is `layer-<i>.parquet` and `layer-<i>.plan`.
    layers: Vec<Entry>,
    filtered_rows: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    rows: u64,
    /// Whether the layer draws at any zoom, and so has a plan.
    planned: bool,
}

/// What a run does with its plan directory.
#[derive(Debug, Clone)]
pub(super) enum PlanDir {
    Save(PathBuf),
    Load(PathBuf),
}

impl PlanDir {
    pub(super) fn of(convert: &ConvertOptions) -> Option<Self> {
        let save = convert.save_plan.clone().map(Self::Save);
        save.or_else(|| convert.plan.clone().map(Self::Load))
    }

    /// `convert` with layer `i`'s own plan in place of the directory.
    pub(super) fn plan_layer(&self, i: usize, convert: &mut ConvertOptions) {
        match self {
            Self::Save(dir) => convert.save_plan = Some(file(dir, i, "plan")),
            Self::Load(dir) => convert.plan = Some(file(dir, i, "plan")),
        }
    }
}

fn file(dir: &Path, i: usize, extension: &str) -> PathBuf {
    dir.join(format!("layer-{i:03}.{extension}"))
}

fn refused(flag: &str, dir: &Path, what: impl std::fmt::Display) -> TilesError {
    let message = format!("--{flag} {}: {what}", dir.display());
    TilesError::Convert(if flag == "plan" {
        InvalidOption::plan(message)
    } else {
        InvalidOption::save_plan(message)
    })
}

/// The run as the index records it. `convert` still has the caller's filter
/// and properties; `column` is the routing column.
pub(super) fn fingerprint(
    source: &ConvertSource,
    convert: &ConvertOptions,
    column: &str,
    dir: &PlanDir,
) -> Result<Fingerprint, TilesError> {
    let flag = match dir {
        PlanDir::Save(_) => "save-plan",
        PlanDir::Load(_) => "plan",
    };
    let mut run = Fingerprint::capture(source, None, convert, flag).map_err(TilesError::Convert)?;
    run.options.insert("layer_column".into(), column.into());
    Ok(run)
}

/// Whether a run of this module wrote the entry `name`.
fn is_ours(name: &str) -> bool {
    let numbered = |rest: &str| {
        let (i, extension) = rest.split_once('.').unwrap_or((rest, ""));
        i.len() == 3
            && i.bytes().all(|b| b.is_ascii_digit())
            && matches!(extension, "parquet" | "plan")
    };
    name == INDEX
        || name.starts_with(TEMP_PREFIX)
        || name.strip_prefix("layer-").is_some_and(numbered)
}

/// Make `dir` an empty directory, or refuse it. An earlier run's files are
/// removed, the index first; a directory that holds anything else is refused.
pub(super) fn prepare(dir: &Path, source: &ConvertSource) -> Result<(), TilesError> {
    let bad = |what: String| refused("save-plan", dir, what);
    let real = std::fs::canonicalize(dir);
    let inside = source.parts().iter().any(|part| {
        let part = std::fs::canonicalize(part.display_name());
        matches!((&real, part), (Ok(dir), Ok(part)) if part.starts_with(dir))
    });
    if inside {
        return Err(bad("the directory holds the input".into()));
    }
    if dir.exists() && !dir.is_dir() {
        return Err(bad(
            "with --layer-column the plan is a directory, and this is a file".into(),
        ));
    }
    if !dir.exists() {
        std::fs::create_dir(dir).map_err(|e| bad(format!("cannot create the directory: {e}")))?;
    }
    let io = |e: std::io::Error| bad(e.to_string());
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        if !is_ours(&entry.file_name().to_string_lossy()) {
            return Err(bad(format!(
                "the directory holds {:?}, which no plan has; give it a directory of its own",
                entry.file_name()
            )));
        }
        found.push(entry);
    }
    found.sort_by_key(|entry| entry.file_name() != INDEX);
    for entry in found {
        if entry.file_type().map_err(io)?.is_dir() {
            std::fs::remove_dir_all(entry.path()).map_err(io)?;
        } else {
            std::fs::remove_file(entry.path()).map_err(io)?;
        }
    }
    crate::atomic_output::probe_directory(dir).map_err(io)
}

/// Move the finished split to its names in `dir`.
pub(super) fn keep(dir: &Path, staged: &mut [Staged]) -> Result<(), TilesError> {
    for (i, layer) in staged.iter_mut().enumerate() {
        let to = file(dir, i, "parquet");
        std::fs::rename(&layer.path, &to).map_err(|e| LayerColumnError::Stage {
            layer: layer.name.clone(),
            dir: dir.to_path_buf(),
            message: e.to_string(),
        })?;
        layer.path = to;
        layer.temp = None;
    }
    Ok(())
}

/// Write the index: from here on, `dir` is a plan. A layer that draws
/// nothing at any zoom keeps no plan.
pub(super) fn finish(
    dir: &Path,
    fingerprint: Fingerprint,
    staged: &[Staged],
    filtered_rows: u64,
) -> Result<(), TilesError> {
    let io = |e: std::io::Error| refused("save-plan", dir, format!("cannot write {INDEX}: {e}"));
    for (i, _) in staged.iter().enumerate().filter(|(_, l)| !l.planned) {
        match std::fs::remove_file(file(dir, i, "plan")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
            _ => {}
        }
    }
    let index = Index {
        format_version: FORMAT_VERSION,
        fingerprint,
        layers: staged
            .iter()
            .map(|l| Entry {
                name: l.name.clone(),
                rows: l.rows,
                planned: l.planned,
            })
            .collect(),
        filtered_rows,
    };
    let json = serde_json::to_string_pretty(&index).map_err(|e| io(e.into()))?;
    let temp = crate::atomic_output::reserve_path(TEMP_PREFIX, ".json", Some(dir)).map_err(io)?;
    std::fs::write(&temp, format!("{json}\n")).map_err(io)?;
    std::fs::rename(&temp, dir.join(INDEX)).map_err(io)
}

/// The split `dir` holds, refused unless `current` is the run it was made for.
pub(super) fn load(dir: &Path, current: &Fingerprint) -> Result<(Vec<Staged>, u64), TilesError> {
    use std::io::Read;
    let bad = |what: String| refused("plan", dir, what);
    if !dir.is_dir() {
        return Err(bad(
            "with --layer-column the plan is the directory that --save-plan wrote".into(),
        ));
    }
    let mut json = String::new();
    std::fs::File::open(dir.join(INDEX))
        .and_then(|f| f.take(MAX_INDEX_BYTES).read_to_string(&mut json))
        .map_err(|e| {
            bad(format!(
                "cannot read {INDEX}: {e}. The run that writes the plan writes that file last, \
                 so it did not finish"
            ))
        })?;
    let version = serde_json::from_str::<serde_json::Value>(&json)
        .map_err(|e| bad(format!("{INDEX} is damaged: {e}")))?["format_version"]
        .as_u64();
    if version != Some(FORMAT_VERSION.into()) {
        return Err(bad(format!(
            "{INDEX} is format {}, and this tylertoo reads format {FORMAT_VERSION}. Write the \
             plan again with this version",
            version.map_or_else(|| "unknown".into(), |v| v.to_string())
        )));
    }
    let index: Index =
        serde_json::from_str(&json).map_err(|e| bad(format!("{INDEX} is damaged: {e}")))?;
    index
        .fingerprint
        .verify_with(current, SelectionRule::Identical)
        .map_err(TilesError::Convert)?;
    let ordered = index.layers.windows(2).all(|w| w[0].name < w[1].name);
    let named = index
        .layers
        .iter()
        .all(|l| super::layer_name(Some(&l.name)) == l.name);
    if index.layers.len() > MAX_LAYERS
        || !ordered
        || !named
        || !index.layers.iter().any(|l| l.planned)
    {
        return Err(bad(format!("{INDEX} is damaged: not a list of layers")));
    }
    let staged = index
        .layers
        .into_iter()
        .enumerate()
        .map(|(i, l)| Staged {
            name: l.name,
            path: file(dir, i, "parquet"),
            rows: l.rows,
            planned: l.planned,
            temp: None,
        })
        .collect();
    Ok((staged, index.filtered_rows))
}
