//! FMT_03_TOMBSTONE (`N42QMDB\x03`): the canonical tombstone snapshot that a
//! CP1 checkpoint start imports (n42-rs `docs/CP1_CHECKPOINT_START.md`
//! section 5, `docs/QMDB_COMPACTION_DESIGN.md` section 6).
//!
//! Layout: the v1 header plus `tombstones u64`, then one record per slot in
//! contiguous slot order, then a Blake3 digest of everything before it.
//!
//! | kind | rest | meaning |
//! | --- | --- | --- |
//! | 0 | `[key 32][len u32][value]` | dead slot with its payload (accepted, never written) |
//! | 1 | `[key 32][len u32][value]` | live slot |
//! | 2 | `[leaf_hash 32]` | dead slot, payload dropped |
//! | 3 | `[count u16][leaf_root 32]` | a full twig of dead slots, at a twig start, `count == 2048` |
//!
//! Every record is a `[slot u64][kind u8]` prefix and the rest. The header's
//! `tombstones` counts kind-2 and kind-3 records (a kind-3 record counts once).
//!
//! The reader streams the file into the split tree: it never holds more than
//! a batch of twig heaps and their live entries. Nothing is taken from the
//! file on trust except a dead slot's leaf hash and a dead twig's leaf root,
//! which the recomputed root commits to. Every twig's leaf root, its active
//! bits, every twig root and the upper tree are recomputed, and the result
//! must equal the header's root. A dead slot's leaf hash is never zero: zero is
//! the leaf of a slot that was not appended. Binding the root to a committed
//! header, and the append position to the one the exporter names, is the
//! caller's job.

use super::{DigestReader, LeafTreeBuilder, OpenTwig, QmdbLeafFormHeader, QmdbLeafFormIoError};
use super::{GENESIS_PREFIX_LEAVES, QmdbLeafTree};
use crate::qmdb_compat::BITS_BYTES;
use crate::{Hash, NULL_HASH, TWIG_SIZE, hash_leaf, null_level};
use std::io::Read;

/// FMT_03_TOMBSTONE's magic.
pub const FMT03_MAGIC: &[u8; 8] = b"N42QMDB\x03";
const KIND_DEAD: u8 = 0;
const KIND_LIVE: u8 = 1;
const KIND_TOMBSTONE: u8 = 2;
const KIND_DEAD_TWIG: u8 = 3;
const MAX_VALUE_SIZE: usize = 16 << 20;
/// Twigs folded together on all cores.
const BATCH_TWIGS: usize = 256;

/// What an FMT_03 stream held, by record kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QmdbFmt03Counts {
    pub live: u64,
    pub dead_with_payload: u64,
    pub tombstones: u64,
    pub dead_twigs: u64,
}

/// One twig being read: its leaf hashes, its bits, and its live entries.
struct PendingTwig {
    id: usize,
    leaves: Vec<Hash>,
    bits: [u8; BITS_BYTES],
    live: Vec<(u64, Hash, Vec<u8>)>,
    leaf_root: Hash,
}

impl PendingTwig {
    fn new(id: usize) -> Self {
        Self {
            id,
            leaves: Vec::with_capacity(TWIG_SIZE),
            bits: [0u8; BITS_BYTES],
            live: Vec::new(),
            leaf_root: [0u8; 32],
        }
    }
}

fn inconsistent(message: String) -> QmdbLeafFormIoError {
    QmdbLeafFormIoError::Inconsistent(message)
}

/// Folds each pending twig's leaves into its leaf root, on all cores.
fn fold(batch: &mut [PendingTwig]) {
    if batch.is_empty() {
        return;
    }
    let nulls = null_level();
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(batch.len());
    let chunk = batch.len().div_ceil(threads);
    std::thread::scope(|scope| {
        for part in batch.chunks_mut(chunk) {
            let nulls = &nulls;
            scope.spawn(move || {
                let mut heap = OpenTwig::new(0, nulls);
                for twig in part {
                    // Unused leaves of an open twig stay null.
                    heap.nodes[TWIG_SIZE..].fill(NULL_HASH);
                    heap.nodes[TWIG_SIZE..TWIG_SIZE + twig.leaves.len()]
                        .copy_from_slice(&twig.leaves);
                    heap.recompute();
                    twig.leaf_root = heap.nodes[1];
                }
            });
        }
    });
}

/// Pushes a folded batch, each twig followed by its live entries.
fn flush(
    batch: &mut Vec<PendingTwig>,
    builder: &mut LeafTreeBuilder,
) -> Result<(), QmdbLeafFormIoError> {
    fold(batch);
    for twig in batch.drain(..) {
        builder.push_folded_twig(twig.id, twig.leaf_root, twig.bits, &twig.leaves)?;
        for (slot, key, value) in twig.live {
            builder.push_live_in_pushed_twig(slot, key, value)?;
        }
    }
    Ok(())
}

impl QmdbLeafTree {
    /// Reads an FMT_03_TOMBSTONE stream into the split tree, recomputing the
    /// root, which must equal the header's. The stream must end right after
    /// its digest. The caller checks chain id, genesis hash, block and root
    /// against what it trusts.
    pub fn read_fmt03<R: Read>(
        reader: R,
    ) -> Result<(Self, QmdbLeafFormHeader, QmdbFmt03Counts), QmdbLeafFormIoError> {
        Self::read_fmt03_checked(reader, true)
    }

    /// [`Self::read_fmt03`]; `check_root` is off only in tests that need a
    /// stream's root before they can write it into the header.
    fn read_fmt03_checked<R: Read>(
        reader: R,
        check_root: bool,
    ) -> Result<(Self, QmdbLeafFormHeader, QmdbFmt03Counts), QmdbLeafFormIoError> {
        let mut reader = DigestReader::new(reader);
        let mut magic = [0u8; 8];
        reader.read_exact(&mut magic)?;
        if &magic != FMT03_MAGIC {
            return Err(QmdbLeafFormIoError::WrongMagic);
        }
        let chain_id = reader.u64()?;
        let genesis_hash = reader.hash()?;
        let block_number = reader.u64()?;
        let block_hash = reader.hash()?;
        let root = reader.hash()?;
        let next_slot = reader.u64()?;
        let entry_count = reader.u64()?;
        let claimed_tombstones = reader.u64()?;
        if entry_count != next_slot {
            return Err(inconsistent(format!(
                "{entry_count} entries but next slot {next_slot}"
            )));
        }
        let twig_count = next_slot.div_ceil(TWIG_SIZE as u64);
        let mut builder = LeafTreeBuilder::new(next_slot, twig_count)?;
        let mut counts = QmdbFmt03Counts::default();
        let mut genesis_prefix_leaves = Vec::new();
        let mut batch: Vec<PendingTwig> = Vec::with_capacity(BATCH_TWIGS);
        let mut current = PendingTwig::new(0);
        let mut expected = 0u64;
        while expected < entry_count {
            let slot = reader.u64()?;
            if slot != expected {
                return Err(inconsistent(format!(
                    "slot log is not contiguous: expected slot {expected}, got {slot}"
                )));
            }
            let local = slot as usize % TWIG_SIZE;
            match reader.byte()? {
                kind @ (KIND_DEAD | KIND_LIVE) => {
                    let key = reader.hash()?;
                    let len = reader.u32()? as usize;
                    if len > MAX_VALUE_SIZE {
                        return Err(inconsistent(format!("slot {slot} has a {len}-byte value")));
                    }
                    let mut value = vec![0u8; len];
                    reader.read_exact(&mut value)?;
                    current.leaves.push(hash_leaf(&key, &value));
                    if kind == KIND_LIVE {
                        current.bits[local / 8] |= 1 << (local % 8);
                        current.live.push((slot, key, value));
                        counts.live += 1;
                    } else {
                        counts.dead_with_payload += 1;
                    }
                }
                KIND_TOMBSTONE => {
                    counts.tombstones += 1;
                    if counts.tombstones + counts.dead_twigs > claimed_tombstones {
                        return Err(inconsistent(format!(
                            "more tombstone records than the header's {claimed_tombstones}"
                        )));
                    }
                    let leaf = reader.hash()?;
                    if leaf == NULL_HASH {
                        return Err(inconsistent(format!(
                            "dead slot {slot} has a zero leaf hash"
                        )));
                    }
                    current.leaves.push(leaf);
                }
                KIND_DEAD_TWIG => {
                    let count = u64::from(reader.u16()?);
                    let leaf_root = reader.hash()?;
                    let inside = slot
                        .checked_add(count)
                        .is_some_and(|end| end <= entry_count);
                    if local != 0 || count != TWIG_SIZE as u64 || !inside {
                        return Err(inconsistent(format!(
                            "dead twig record at slot {slot} with count {count} is not one whole twig"
                        )));
                    }
                    counts.dead_twigs += 1;
                    if counts.tombstones + counts.dead_twigs > claimed_tombstones {
                        return Err(inconsistent(format!(
                            "more tombstone records than the header's {claimed_tombstones}"
                        )));
                    }
                    // Taken on its leaf root; its bits are zero.
                    flush(&mut batch, &mut builder)?;
                    builder.push_twig(current.id, leaf_root, [0u8; BITS_BYTES], None)?;
                    current = PendingTwig::new(current.id + 1);
                    expected += count;
                    continue;
                }
                kind => {
                    return Err(inconsistent(format!("slot {slot} has record kind {kind}")));
                }
            }
            expected += 1;
            if current.leaves.len() == TWIG_SIZE || expected == entry_count {
                if current.id == 0 {
                    genesis_prefix_leaves
                        .extend(current.leaves.iter().take(GENESIS_PREFIX_LEAVES).copied());
                }
                let next = PendingTwig::new(current.id + 1);
                batch.push(std::mem::replace(&mut current, next));
                if batch.len() == BATCH_TWIGS {
                    flush(&mut batch, &mut builder)?;
                }
            }
        }
        flush(&mut batch, &mut builder)?;
        if counts.tombstones + counts.dead_twigs != claimed_tombstones {
            return Err(inconsistent(format!(
                "{} tombstone records, header says {claimed_tombstones}",
                counts.tombstones + counts.dead_twigs
            )));
        }
        let computed = reader.finish_digest();
        let mut stored = [0u8; 32];
        reader.inner.read_exact(&mut stored)?;
        if computed != stored {
            return Err(QmdbLeafFormIoError::DigestMismatch);
        }
        let mut trailing = [0u8; 1];
        if reader.inner.read(&mut trailing)? != 0 {
            return Err(inconsistent("trailing bytes after the digest".into()));
        }
        let mut tree = builder.finish(counts.live)?;
        if check_root && tree.root() != root {
            return Err(inconsistent(
                "the recomputed root differs from the header's".into(),
            ));
        }
        Ok((
            tree,
            QmdbLeafFormHeader {
                chain_id,
                genesis_hash,
                block_number,
                block_hash,
                root,
                next_slot,
                twigs: twig_count,
                live: counts.live,
                genesis_prefix_leaves,
            },
            counts,
        ))
    }
}

#[cfg(test)]
mod tests;
