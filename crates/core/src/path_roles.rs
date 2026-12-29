//! What a run reads and writes, and the one rule over it: no write may land
//! on a file the run reads, or on another of its writes.

use std::path::{Path, PathBuf};

use crate::input_set::ConvertSource;
use crate::overview::config::ConfigError;
use crate::overview::tiles::TilesInput;

/// The environment variables that name a file a run writes.
const DUMPS: [&str; 2] = ["TYLERTOO_PROFILE_JSON", crate::tile_trace::ENV];

/// The paths of one run, each under the option that names it.
#[derive(Debug, Default)]
pub struct PathRoles {
    reads: Vec<(&'static str, PathBuf)>,
    /// Inputs that may stand for several files: a directory, a glob, a manifest.
    inputs: Vec<(&'static str, TilesInput)>,
    writes: Vec<(&'static str, PathBuf)>,
    owned: Vec<Owned>,
}

/// A directory in which the run replaces or removes the entries `is_ours` names.
#[derive(Debug)]
struct Owned {
    option: &'static str,
    dir: PathBuf,
    is_ours: fn(&str) -> bool,
}

impl PathRoles {
    /// A run of `input`.
    #[must_use]
    pub fn of(input: &TilesInput) -> Self {
        Self::default().input(input)
    }

    /// Add an input, with every local file it stands for.
    #[must_use]
    pub fn input(self, input: &TilesInput) -> Self {
        let option = match input {
            TilesInput::Path(_) => "INPUT",
            TilesInput::Manifest(_) | TilesInput::ManifestIn { .. } => "--files-from",
        };
        self.input_of(option, input)
    }

    /// [`Self::input`], named by `option`.
    #[must_use]
    pub fn input_of(mut self, option: &'static str, input: &TilesInput) -> Self {
        self.inputs.push((option, input.clone()));
        self
    }

    /// Add the files of an input that is already open.
    #[must_use]
    pub(crate) fn source(self, source: &ConvertSource) -> Self {
        let mut local = Vec::new();
        for part in source.parts() {
            match part {
                crate::input::InputSource::Local(path) => local.push(path),
                #[cfg(feature = "remote")]
                crate::input::InputSource::Remote(_) => {}
            }
        }
        self.reads("INPUT", local)
    }

    /// Add files `option` has the run read.
    #[must_use]
    pub fn reads<P: Into<PathBuf>>(
        mut self,
        option: &'static str,
        paths: impl IntoIterator<Item = P>,
    ) -> Self {
        self.reads
            .extend(paths.into_iter().map(|path| (option, path.into())));
        self
    }

    /// Add files `option` has the run write.
    #[must_use]
    pub fn writes<P: Into<PathBuf>>(
        mut self,
        option: &'static str,
        paths: impl IntoIterator<Item = P>,
    ) -> Self {
        self.writes
            .extend(paths.into_iter().map(|path| (option, path.into())));
        self
    }

    /// Add a PMTiles output, with the files its writer keeps beside it.
    #[must_use]
    pub fn archive(self, option: &'static str, path: &Path) -> Self {
        self.writes(option, [path])
            .writes(option, crate::pmtiles_writer::working_paths(path))
    }

    /// Add a directory in which the run replaces or removes the entries
    /// `is_ours` names.
    #[must_use]
    pub(crate) fn owns(
        mut self,
        option: &'static str,
        dir: &Path,
        is_ours: fn(&str) -> bool,
    ) -> Self {
        self.owned.push(Owned {
            option,
            dir: dir.to_path_buf(),
            is_ours,
        });
        self
    }

    /// Refuse a run that would overwrite what it reads or writes.
    ///
    /// Files are compared by identity, so a relative path, a symlink and a
    /// hard link all count as the file they reach. A device or a pipe holds
    /// nothing to lose and is never refused.
    ///
    /// # Errors
    ///
    /// [`ConfigError::PathOverwritten`] or [`ConfigError::PathInDirectory`],
    /// naming both options.
    pub fn check(&self) -> Result<(), ConfigError> {
        let dumps = (DUMPS.iter())
            .filter_map(|&name| Some((name, PathBuf::from(std::env::var_os(name)?))))
            .filter(|(_, path)| !path.as_os_str().is_empty());
        let named: Vec<_> = self.writes.iter().cloned().chain(dumps).collect();
        let writes: Vec<_> = (named.iter())
            .filter(|(_, path)| !is_sink(path))
            .map(|(option, path)| (*option, path, Identity::of(path)))
            .collect();
        for (i, (option, path, identity)) in writes.iter().enumerate() {
            let other = writes[..i]
                .iter()
                .find(|(other, _, id)| other != option && id == identity);
            if let Some((other, other_path, _)) = other {
                return Err(overwritten(option, path, other, other_path, false));
            }
        }
        // A file that is not there yet is no file of a listing.
        let listed = (writes.iter()).any(|(_, _, id)| !matches!(id, Identity::Path(_)));
        let reads = self.reads.iter().cloned().chain(
            self.inputs
                .iter()
                .flat_map(|(option, input)| files_of(input, listed).map(move |p| (*option, p))),
        );
        for (option, path) in reads {
            let identity = Identity::of(&path);
            if let Some((write, written, _)) = writes.iter().find(|(_, _, id)| *id == identity) {
                return Err(overwritten(write, written, option, &path, true));
            }
            self.check_owned(option, &path)?;
        }
        for (option, path, _) in writes {
            self.check_owned(option, path)?;
        }
        Ok(())
    }

    fn check_owned(&self, option: &'static str, path: &Path) -> Result<(), ConfigError> {
        for owned in &self.owned {
            let (at, dir) = (resolved(path), resolved(&owned.dir));
            let Ok(inside) = at.strip_prefix(&dir) else {
                continue;
            };
            let entry = inside.iter().next().unwrap_or_default();
            if (owned.is_ours)(&entry.to_string_lossy()) {
                return Err(ConfigError::PathInDirectory {
                    option,
                    path: path.into(),
                    owner: owned.option,
                    dir: owned.dir.as_path().into(),
                });
            }
        }
        Ok(())
    }
}

fn overwritten(
    option: &'static str,
    path: &Path,
    other: &'static str,
    other_path: &Path,
    read: bool,
) -> ConfigError {
    ConfigError::PathOverwritten {
        option,
        path: path.into(),
        other,
        other_path: other_path.into(),
        read,
    }
}

/// The local paths `input` names, and with `listed` the files they stand for.
fn files_of(input: &TilesInput, listed: bool) -> impl Iterator<Item = PathBuf> {
    let (path, files) = match input {
        TilesInput::Path(path) => (
            ConvertSource::local_path(path),
            if listed {
                ConvertSource::local_files(path)
            } else {
                Vec::new()
            },
        ),
        TilesInput::Manifest(path) => (Some(path.clone()), manifest(path, "".as_ref(), listed)),
        TilesInput::ManifestIn {
            manifest: path,
            dir,
        } => (Some(path.clone()), manifest(path, dir, listed)),
    };
    path.into_iter().chain(files)
}

fn manifest(path: &Path, dir: &Path, listed: bool) -> Vec<PathBuf> {
    let text = listed.then(|| std::fs::read_to_string(path).ok()).flatten();
    crate::input_set::manifest_entries(&text.unwrap_or_default())
        .into_iter()
        .filter_map(|(_, entry)| ConvertSource::local_path(entry.as_ref()))
        .map(|entry| dir.join(entry))
        .collect()
}

/// Whether `path` is a device or a pipe.
fn is_sink(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_file() && !m.is_dir())
}

/// What makes two paths one file.
#[derive(Debug, PartialEq, Eq)]
enum Identity {
    #[cfg(unix)]
    Inode(u64, u64),
    #[cfg(not(unix))]
    File(same_file::Handle),
    #[cfg(not(unix))]
    Existing(PathBuf),
    /// Not there yet: where it would be.
    Path(PathBuf),
}

impl Identity {
    fn of(path: &Path) -> Self {
        #[cfg(unix)]
        if let Ok(m) = std::fs::metadata(path) {
            use std::os::unix::fs::MetadataExt;
            return Self::Inode(m.dev(), m.ino());
        }
        #[cfg(not(unix))]
        {
            if let Some(handle) = std::fs::metadata(path)
                .ok()
                .filter(std::fs::Metadata::is_file)
                .and_then(|_| same_file::Handle::from_path(path).ok())
            {
                return Self::File(handle);
            }
            if let Ok(path) = path.canonicalize() {
                return Self::Existing(path);
            }
        }
        Self::Path(resolved(path))
    }
}

/// `path` without links or dots, as far as the filesystem knows it: neither
/// the file, its directory nor what a link points to need exist.
fn resolved(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    let mut missing = Vec::new();
    // The kernel follows 40 links at most, over the whole path.
    let mut links = 0..40;
    let mut real = loop {
        if let Ok(real) = path.canonicalize() {
            break real;
        }
        let target = std::fs::read_link(&path).ok();
        if let Some(target) = target.filter(|_| links.next().is_some()) {
            path = parent_of(&path).join(target);
        } else if let Some(name) = path.file_name() {
            missing.push(name.to_owned());
            path = parent_of(&path).to_path_buf();
        } else {
            break std::path::absolute(&path).unwrap_or(path);
        }
    };
    real.extend(missing.iter().rev());
    real
}

fn parent_of(path: &Path) -> &Path {
    (path.parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_links_cannot_be_read_and_written_or_written_twice() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let alias = dir.path().join("alias");
        std::fs::write(&input, b"original").unwrap();
        std::fs::hard_link(&input, &alias).unwrap();

        for (roles, read) in [
            (PathRoles::default().reads("INPUT", [&input]), true),
            (PathRoles::default().writes("--other", [&input]), false),
        ] {
            assert!(matches!(
                roles.writes("--output", [&alias]).check(),
                Err(ConfigError::PathOverwritten { read: actual, .. }) if actual == read
            ));
        }
    }

    #[test]
    fn a_checked_output_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        let replacement = dir.path().join("replacement");
        std::fs::write(&output, b"original").unwrap();
        std::fs::write(&replacement, b"replacement").unwrap();

        let roles = PathRoles::default().writes("--output", [&output]);
        roles.check().unwrap();
        std::fs::rename(replacement, &output).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"replacement");
    }
}
