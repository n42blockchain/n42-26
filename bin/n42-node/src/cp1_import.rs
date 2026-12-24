//! The marker of an unfinished CP1 import.
//!
//! The import writes it, synced, into the datadir and the node's data
//! directory before anything else, and removes it as its last step, once
//! every file and directory under both is synced. A killed import therefore
//! leaves a directory that neither a node start nor a second import takes.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// Present while an import has not finished.
pub const IMPORT_MARKER: &str = "cp1-import-unfinished";

/// Refuses directories an import did not finish. Reads only.
pub fn refuse_unfinished_import(dirs: &[&Path]) -> eyre::Result<()> {
    for dir in dirs {
        // Anything but "not there" counts as there.
        match dir.join(IMPORT_MARKER).symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => eyre::bail!(
                "the import into {} did not finish ({IMPORT_MARKER}): delete the directory and import again",
                dir.display()
            ),
        }
    }
    Ok(())
}

fn sync(path: &Path) -> eyre::Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| eyre::eyre!("syncing {}: {error}", path.display()))
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if parent != Path::new("") => parent,
        _ => Path::new("."),
    }
}

/// Creates `dir` and its missing parents, each entry synced.
#[allow(dead_code)]
pub fn create_dir_synced(dir: &Path) -> eyre::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    create_dir_synced(parent(dir))?;
    std::fs::create_dir(dir).map_err(|error| eyre::eyre!("{}: {error}", dir.display()))?;
    sync(parent(dir))
}

/// The markers of a running import. Dropping it leaves them in place.
/// (Used by the init binary, not by the node.)
#[derive(Debug)]
#[allow(dead_code)]
pub struct Unfinished {
    dirs: Vec<PathBuf>,
}

#[allow(dead_code)]
impl Unfinished {
    /// Marks `dirs`, which exist.
    pub fn mark(dirs: &[&Path]) -> eyre::Result<Self> {
        refuse_unfinished_import(dirs)?;
        for dir in dirs {
            // With one directory given twice, the second write is the same.
            let path = dir.join(IMPORT_MARKER);
            std::fs::write(&path, "delete this directory and import again\n")?;
            sync(&path)?;
            sync(dir)?;
        }
        Ok(Self {
            dirs: dirs.iter().map(|dir| dir.to_path_buf()).collect(),
        })
    }

    /// Syncs everything under the marked directories and `others`, then
    /// removes the markers. `step` is told what is done.
    pub fn finish(self, others: &[PathBuf], step: impl Fn(&str)) -> eyre::Result<()> {
        for dir in self.dirs.iter().chain(others) {
            if dir.exists() {
                sync_tree(dir)?;
            }
        }
        step("synced");
        for dir in &self.dirs {
            match std::fs::remove_file(dir.join(IMPORT_MARKER)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => sync(dir)?,
            }
            step("a marker removed");
        }
        Ok(())
    }
}

/// Syncs the files under `dir`, then each directory, `dir` and its entry in
/// its parent included.
#[allow(dead_code)]
fn sync_tree(dir: &Path) -> eyre::Result<()> {
    fn walk(dir: &Path) -> eyre::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk(&entry.path())?;
            } else if kind.is_file() || (kind.is_symlink() && entry.path().is_file()) {
                sync(&entry.path())?;
            }
        }
        sync(dir)
    }
    walk(dir)?;
    sync(parent(dir))
}
