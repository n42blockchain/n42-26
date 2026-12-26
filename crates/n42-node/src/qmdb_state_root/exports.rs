//! The whole tree, written to a file now and then while the node runs, and the start
//! from the newest of these files that is sound.
//!
//! The base a store starts on is the snapshot the node was imported from, its origin,
//! or an export further up the same chain. The origin's base file, the checkpoint and
//! the log are not touched for that: an export only shortens what is replayed. The
//! node's own chain and its commits are looked at by the caller, see [`BaseCheck`].

use super::*;

/// How far below the head a base lies at least. It is the undo window, so an ordinary
/// change of branch never needs the base.
#[cfg(not(any(test, feature = "test-qmdb-limit")))]
pub const BASE_MARGIN: u64 = RETAINED_UNDO_RECORDS as u64;
#[cfg(any(test, feature = "test-qmdb-limit"))]
pub const BASE_MARGIN: u64 = 8;

/// A block a store can start on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QmdbBase {
    pub identity: QmdbBaseIdentity,
    pub hash: B256,
    pub root: B256,
}

impl QmdbBase {
    fn of(header: &QmdbLeafFormHeader) -> Self {
        Self {
            identity: QmdbBaseIdentity {
                chain_id: header.chain_id,
                genesis_hash: B256::from(header.genesis_hash),
                block_number: header.block_number,
            },
            hash: B256::from(header.block_hash),
            root: B256::from(header.root),
        }
    }
}

/// Says why the node's own chain does not carry an export's block, if it does not. The
/// flag says whether the committed head descends from the block.
pub type BaseCheck<'a> = &'a dyn Fn(&QmdbBase, bool) -> Result<(), String>;

/// The base a start took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseAtStart {
    pub base: QmdbBase,
    pub from_export: bool,
    /// Blocks in the log above the base, along its longest line.
    pub above: usize,
    /// How many more blocks the store takes on this base.
    pub room: usize,
    /// Each export that was not taken, and why.
    pub refused: Vec<String>,
}

/// What the checkpoint and its log hold.
pub(super) struct StoredBlocks {
    pub(super) base_block_hash: B256,
    pub(super) base_root: B256,
    pub(super) blocks: HashMap<B256, IndexedQmdbBlock>,
    /// Where the log ends if a record behind that was cut off.
    pub(super) torn_at: Option<u64>,
}

/// Reads the checkpoint at `path` and its log, `None` before the first start.
pub(super) fn read_stored_blocks(
    path: &Path,
) -> Result<Option<StoredBlocks>, Gov5QmdbStateRootError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Gov5QmdbStateRootError::Persistence(error.to_string())),
    };
    let persisted: PersistedQmdbBranchState =
        bincode::deserialize_from(std::io::BufReader::new(file))
            .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    if persisted.version != PERSISTED_BRANCH_STATE_VERSION {
        return Err(Gov5QmdbStateRootError::PersistedBaseMismatch);
    }
    let mut blocks = persisted
        .blocks
        .into_iter()
        .map(|(hash, block)| (hash, IndexedQmdbBlock::resident(block)))
        .collect();
    let torn_at = load_wal(&wal_path(path), &mut blocks)?;
    Ok(Some(StoredBlocks {
        base_block_hash: persisted.base_block_hash,
        base_root: persisted.base_root,
        blocks,
        torn_at,
    }))
}

/// The stem of the export of block `number`.
fn export_stem(checkpoint_path: &Path, number: u64) -> PathBuf {
    let mut stem = rolling_checkpoint_path(checkpoint_path).into_os_string();
    stem.push(format!(".{number}"));
    PathBuf::from(stem)
}

/// The header of every export beside `checkpoint_path`, the newest block first, and
/// the files whose header does not read. A program before this one wrote its only
/// export without a number in the name.
#[allow(clippy::type_complexity)]
fn exports(
    checkpoint_path: &Path,
) -> std::io::Result<(Vec<(QmdbBase, PathBuf)>, Vec<(PathBuf, String)>)> {
    let stem = rolling_checkpoint_path(checkpoint_path);
    let stem = stem.file_name().unwrap_or_default().to_string_lossy();
    let dir = match checkpoint_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let (mut found, mut unreadable) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let number = (name.strip_prefix(&*stem)).and_then(|name| name.strip_suffix(".base.qmdb"));
        let ours = number.is_some_and(|number| {
            number.is_empty()
                || (number.strip_prefix('.')).is_some_and(|n| n.parse::<u64>().is_ok())
        });
        if !ours {
            continue;
        }
        let header = std::fs::File::open(&path)
            .map_err(|error| error.to_string())
            .and_then(|file| {
                QmdbLeafTree::read_leaf_form_header(file).map_err(|error| error.to_string())
            });
        match header {
            Ok(header) => found.push((QmdbBase::of(&header), path)),
            Err(error) => unreadable.push((path, error)),
        }
    }
    found.sort_by_key(|(base, _)| std::cmp::Reverse(base.identity.block_number));
    Ok((found, unreadable))
}

/// The blocks the exports beside `checkpoint_path` are of, by their headers alone.
pub fn exported_blocks(checkpoint_path: &Path) -> std::io::Result<Vec<QmdbBase>> {
    let (found, _) = exports(checkpoint_path)?;
    Ok(found.into_iter().map(|(base, _)| base).collect())
}

/// The exports to remove once one of `block` is written: all but the newest that `block`
/// descends from, as the new one may be too close to the head for the next start, and
/// but the base this run stands on, the one export that was read to its end. A file that
/// does not read, or a directory that does not list, may be sound: nothing of it goes.
pub(super) fn superseded(
    checkpoint_path: &Path,
    blocks: &HashMap<B256, IndexedQmdbBlock>,
    base: B256,
    block: B256,
) -> Vec<PathBuf> {
    let (found, _) = exports(checkpoint_path).unwrap_or_default();
    let exported = found.iter().map(|(export, _)| export.hash).collect();
    let below = newest_below(blocks, &exported, base, block);
    (found.into_iter())
        .filter(|(export, _)| export.hash != base && Some(export.hash) != below)
        .map(|(_, file)| file)
        .collect()
}

/// Writes the export of `base` and then removes the files `old`. Until the new file is
/// whole, synced and in the directory, nothing is removed.
pub(super) fn write_export(
    checkpoint_path: &Path,
    tree: &QmdbLeafTree,
    base: &QmdbBase,
    old: &[PathBuf],
) -> Result<(), Gov5QmdbStateRootError> {
    let number = base.identity.block_number;
    let path = base_file_path(&export_stem(checkpoint_path, number));
    // One name for all: what a kill left of an earlier one is written over.
    let tmp = base_file_path(&rolling_checkpoint_path(checkpoint_path)).with_extension("qmdb.tmp");
    write_base_file_as(
        &path,
        &tmp,
        tree,
        base.identity,
        number,
        base.hash,
        base.root,
        qualification_abort_at,
    )?;
    qualification_abort_at("qmdb_export_in_place");
    let failed = |error: std::io::Error| Gov5QmdbStateRootError::Persistence(error.to_string());
    // By name: the new one may have replaced one of the same height.
    for file in (old.iter()).filter(|file| file.file_name() != path.file_name()) {
        std::fs::remove_file(file).map_err(failed)?;
        qualification_abort_at("qmdb_export_removed");
    }
    n42_jmt::snapshot::sync_parent_directory(&path).map_err(failed)
}

/// The newest of these exports that `block` descends from, looked for down to `base`.
fn newest_below(
    blocks: &HashMap<B256, IndexedQmdbBlock>,
    exported: &HashSet<B256>,
    base: B256,
    block: B256,
) -> Option<B256> {
    let mut cursor = block;
    while cursor != base && !exported.is_empty() {
        cursor = blocks.get(&cursor)?.parent_hash;
        if exported.contains(&cursor) {
            return Some(cursor);
        }
    }
    None
}

/// The end of the longest line of blocks above `base`, and its length.
fn longest_line(blocks: &HashMap<B256, IndexedQmdbBlock>, base: B256) -> (B256, usize) {
    let mut children: HashMap<B256, Vec<B256>> = HashMap::with_capacity(blocks.len());
    for (hash, block) in blocks {
        children.entry(block.parent_hash).or_default().push(*hash);
    }
    let (mut last, mut length) = (base, 0);
    let mut level = vec![base];
    loop {
        // Each block has one parent, so no level comes back to a block of an earlier one.
        level = (level.iter())
            .flat_map(|hash| children.remove(hash).unwrap_or_default())
            .collect();
        let Some(hash) = level.iter().min() else {
            return (last, length);
        };
        (last, length) = (*hash, length + 1);
    }
}

/// How far `block` is above `base`, `None` if it does not descend from it.
fn height_above(
    blocks: &HashMap<B256, IndexedQmdbBlock>,
    base: B256,
    block: B256,
) -> Option<usize> {
    let mut cursor = block;
    for height in 0..=blocks.len() {
        if cursor == base {
            return Some(height);
        }
        cursor = blocks.get(&cursor)?.parent_hash;
    }
    None
}

impl Gov5QmdbStateRootStore {
    /// Opens the store of a node that started from a snapshot, `origin`, on the newest
    /// export that is whole, passes `check` and is at least [`BASE_MARGIN`] below the
    /// `committed` head on its line; a node that has not run that block yet takes the
    /// end of the log's longest line for it. Without such an export the store opens on
    /// the origin's tree. Where the log is longer than the store may hold above that,
    /// the start is refused before anything is written.
    pub fn persistent_on_newest_base(
        origin: QmdbBase,
        origin_tree: impl FnOnce() -> Result<QmdbLeafTree, Gov5QmdbStateRootError>,
        max_replay_depth: usize,
        path: PathBuf,
        committed: Option<B256>,
        check: BaseCheck<'_>,
    ) -> Result<(Self, BaseAtStart), Gov5QmdbStateRootError> {
        let stored = read_stored_blocks(&path)?;
        let mut refused = Vec::new();
        let mut taken = None;
        let mut newest = None;
        let mut length = 0;
        if let Some(stored) = &stored {
            if (stored.base_block_hash, stored.base_root) != (origin.hash, origin.root) {
                return Err(Gov5QmdbStateRootError::PersistedBaseMismatch);
            }
            let longest;
            (longest, length) = longest_line(&stored.blocks, origin.hash);
            let committed = committed.and_then(|hash| {
                height_above(&stored.blocks, origin.hash, hash).map(|height| (hash, height))
            });
            let (end, top) = committed.unwrap_or((longest, length));
            let (found, unreadable) = exports(&path)
                .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
            for (file, error) in unreadable {
                refused.push(format!("{}: {error}", file.display()));
            }
            // Where on that line each export's block stands.
            let mut heights = HashMap::new();
            let wanted: HashSet<B256> = found.iter().map(|(base, _)| base.hash).collect();
            let (mut cursor, mut height) = (end, top);
            while height > 0 && heights.len() < wanted.len() {
                if wanted.contains(&cursor) {
                    heights.insert(cursor, height);
                }
                cursor = stored.blocks[&cursor].parent_hash;
                height -= 1;
            }
            for (base, file) in found {
                let sound = (heights.get(&base.hash).copied())
                    .ok_or_else(|| format!("its block is not on the line of {end} in the log"));
                let sound = sound.and_then(|height| {
                    sound_export(&origin, &base, height, &stored.blocks[&base.hash])?;
                    newest = newest.max(Some(height));
                    Ok(height)
                });
                if taken.is_some() {
                    continue;
                }
                let tree = sound.and_then(|height| {
                    if ((top - height) as u64) < BASE_MARGIN {
                        return Err(format!(
                            "its block is {} below {end}, and {BASE_MARGIN} are needed",
                            top - height
                        ));
                    }
                    check(&base, committed.is_some())?;
                    let (tree, _) =
                        Self::read_base_file(&file).map_err(|error| error.to_string())?;
                    Ok((base, tree, height))
                });
                match tree {
                    Ok(found) => taken = Some(found),
                    Err(why) => refused.push(format!(
                        "block {} {}: {why}",
                        base.identity.block_number, base.hash
                    )),
                }
            }
        }
        let from_export = taken.is_some();
        let (base, tree, height) = match taken {
            Some((base, tree, height)) => (base, Some(tree), height),
            None => (origin, None, 0),
        };
        let above = length - height;
        // One block more than the limit can stand in a log, but none can follow it.
        let Some(room) = max_replay_depth
            .saturating_add(1)
            .checked_sub(above)
            .filter(|n| *n > 0)
        else {
            return Err(Gov5QmdbStateRootError::NoBaseInReach {
                above,
                limit: max_replay_depth,
                refused: if refused.is_empty() {
                    "there is none".to_owned()
                } else {
                    refused.join("; ")
                },
            });
        };
        let tree = tree.map_or_else(origin_tree, Ok)?;
        let mut store =
            Self::persistent_on(base.hash, base.root, tree, max_replay_depth, path, stored)?
                .with_identity(base.identity);
        let exported = newest.map_or(0, |newest: usize| newest.saturating_sub(height));
        store.exported_depth = AtomicU64::new(exported as u64);
        let start = BaseAtStart {
            base,
            from_export,
            above,
            room,
            refused,
        };
        Ok((store, start))
    }
}

/// Holds an export's own words against the origin and the log.
fn sound_export(
    origin: &QmdbBase,
    base: &QmdbBase,
    height: usize,
    block: &IndexedQmdbBlock,
) -> Result<(), String> {
    let identity = QmdbBaseIdentity {
        block_number: origin.identity.block_number.saturating_add(height as u64),
        ..origin.identity
    };
    if base.identity != identity {
        return Err(format!(
            "it names {:?}, and the log has its block as {identity:?}",
            base.identity
        ));
    }
    if base.root != block.root {
        return Err(format!(
            "it names root {}, and the log has {}",
            base.root, block.root
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "exports_tests.rs"]
mod tests;
