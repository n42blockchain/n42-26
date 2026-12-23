//! What a block's execution produced, by block hash, for deferred execution
//! (Profile 1, A10/AM25; `deferred-execution-design.md` section 3.1).
//!
//! Header N carries N−1's execution result in five fields: stateRoot (the
//! QMDB root after N−1), receiptsRoot (gov5's native receipts root),
//! logsBloom, gasUsed (the block's gas, under EIP-8037 `max(regular,
//! state)`, not the receipts' cumulative) and requestsHash (N−1's EIP-7685
//! requests hash). A leader needs result(parent) to assemble a header and a
//! validator needs it to check one; both read it here. Every path that
//! executes a block — the leader's build, the engine's state-root job —
//! files the block's result under its hash.
//!
//! The registry is in memory (the last [`KEEP`] blocks) and, once a sidecar
//! is installed, also in a durable append-only log: one fixed-size record per
//! block, each with its own checksum, fsynced before [`ExecutedFieldsRegistry::insert`]
//! returns. That is before the block's first forkchoice update, so a restart
//! finds the result of every block reth may have persisted. A torn tail
//! record (a crash mid-append) is cut off on open. The log is bound to the
//! chain's genesis hash.
//!
//! The log is the truth and the memory a cache of it: a look-up memory cannot
//! answer reads the record. A result must therefore stay in the log as long as
//! a block may be built on or checked against its block, and that is decided
//! by one mark, the oldest of the last [`HEADS`] applied heads
//! ([`note_applied_head`]); a head need not be committed, so nothing is dropped
//! before that many are known. A block's result is
//! filed after its parent's ([`ExecutedFieldsRegistry::insert_child`] refuses
//! it otherwise) and keeps its place when it is filed again, so the results of every block above the head (the
//! locked one, committed ones not executed yet, their ancestors) come after
//! the head's own record. A compaction drops only records from before the
//! mark's, and keeps [`KEEP_DURABLE`] of those. While no block commits the log
//! grows by one record for each executed block and loses none.
//!
//! Pinned blocks are exempt: genesis, and the pivot of a
//! CP1 checkpoint start (the node's QMDB execution base, whose result no
//! later block re-derives). They are never evicted from memory, and a
//! compaction rewrites them first. Pins are given when the log is opened,
//! before any record is loaded, so a restart keeps them however many blocks
//! followed.
//!
//! Semantics follow n42-rs `qmdb-reth/src/executed_fields.rs`; the
//! persistence is new. Unlike n42-rs there are no partial entries (both
//! halves are filed together by the state-root job) and no reading of fields
//! from a descendant's header on a voting node.

use alloy_primitives::{B256, Bloom};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// A block's execution result, as its child's header carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutedFields {
    /// The state root after the block (the QMDB root on this chain).
    pub state_root: B256,
    /// gov5's native receipts root of the block's receipts.
    pub receipts_root: B256,
    /// The OR of the block's receipt blooms.
    pub logs_bloom: Bloom,
    /// The block's gas: the execution result's `gas_used`
    /// (EIP-8037 `max(regular, state)`).
    pub gas_used: u64,
    /// The block's EIP-7685 requests hash (`sha256("")` without requests).
    pub requests_hash: B256,
}

impl ExecutedFields {
    /// The five carried fields as a header holds them. For genesis these
    /// are its own result (A6: the alloc's QMDB root, the empty receipts
    /// root, a zero bloom, no gas); for any later header they are its
    /// parent's. A header without a requests hash reads as `sha256("")`.
    pub fn carried_by(header: &alloy_consensus::Header) -> Self {
        Self {
            state_root: header.state_root,
            receipts_root: header.receipts_root,
            logs_bloom: header.logs_bloom,
            gas_used: header.gas_used,
            requests_hash: header
                .requests_hash
                .unwrap_or(n42_chainspec::profile1::PROFILE1_REQUESTS_HASH),
        }
    }

    /// Names the first field in which `self` (what a header carries) and
    /// `expected` differ, for logs and refusals.
    pub fn first_difference(&self, expected: &Self) -> Option<&'static str> {
        if self.state_root != expected.state_root {
            Some("stateRoot")
        } else if self.receipts_root != expected.receipts_root {
            Some("receiptsRoot")
        } else if self.logs_bloom != expected.logs_bloom {
            Some("logsBloom")
        } else if self.gas_used != expected.gas_used {
            Some("gasUsed")
        } else if self.requests_hash != expected.requests_hash {
            Some("requestsHash")
        } else {
            None
        }
    }
}

/// Blocks kept in memory, pinned blocks besides.
pub const KEEP: usize = 256;

/// The last applied heads whose results stay in the log: after a crash the
/// execution layer can come back at a head some blocks below the last one.
pub const HEADS: usize = 128;

/// Records a compaction keeps from before the oldest of the last [`HEADS`]
/// applied heads, pinned blocks besides.
pub const KEEP_DURABLE: usize = 1024;

/// The log is rewritten once it holds this many records from before that head.
const COMPACT_AT: usize = 4 * KEEP_DURABLE;

const MAGIC: &[u8; 8] = b"N42EXF01";
const FILE_HEADER_LEN: usize = MAGIC.len() + 32;
/// hash, state root, receipts root, bloom, gas used (BE), requests hash.
const BODY_LEN: usize = 32 + 32 + 32 + 256 + 8 + 32;
const CHECKSUM_LEN: usize = 8;
/// One record on disk.
pub const RECORD_LEN: usize = BODY_LEN + CHECKSUM_LEN;

/// Why the registry refused an entry or its log.
#[derive(Debug, thiserror::Error)]
pub enum ExecutedFieldsError {
    /// The log could not be read or written.
    #[error("executed-fields log {path}: {source}")]
    Io {
        /// The log.
        path: PathBuf,
        /// The failure.
        #[source]
        source: std::io::Error,
    },
    /// The file is not an executed-fields log.
    #[error("executed-fields log {0}: not an executed-fields log")]
    NotALog(PathBuf),
    /// The log belongs to another chain.
    #[error("executed-fields log {path} is for genesis {found}, this chain's is {expected}")]
    OtherChain {
        /// The log.
        path: PathBuf,
        /// The genesis the log is bound to.
        found: B256,
        /// This chain's genesis.
        expected: B256,
    },
    /// A block already filed with a different result: execution is not
    /// deterministic here, or two paths disagree. The first entry is kept.
    #[error("block {hash}: executed fields already filed differ in {field}")]
    Conflict {
        /// The block.
        hash: B256,
        /// The first differing field.
        field: &'static str,
    },
    /// A block's result was to be filed before its parent's.
    #[error("block {hash}: the result of its parent {parent} is not filed")]
    ParentMissing {
        /// The block.
        hash: B256,
        /// Its parent.
        parent: B256,
    },
}

fn encode_record(hash: &B256, fields: &ExecutedFields) -> [u8; RECORD_LEN] {
    let mut record = [0u8; RECORD_LEN];
    let mut at = 0;
    for part in [
        hash.as_slice(),
        fields.state_root.as_slice(),
        fields.receipts_root.as_slice(),
        fields.logs_bloom.as_slice(),
        &fields.gas_used.to_be_bytes(),
        fields.requests_hash.as_slice(),
    ] {
        record[at..at + part.len()].copy_from_slice(part);
        at += part.len();
    }
    let checksum = blake3::hash(&record[..BODY_LEN]);
    record[BODY_LEN..].copy_from_slice(&checksum.as_bytes()[..CHECKSUM_LEN]);
    record
}

fn decode_record(record: &[u8]) -> Option<(B256, ExecutedFields)> {
    if record.len() != RECORD_LEN
        || blake3::hash(&record[..BODY_LEN]).as_bytes()[..CHECKSUM_LEN] != record[BODY_LEN..]
    {
        return None;
    }
    let b256 = |at: usize| B256::from_slice(&record[at..at + 32]);
    let mut gas = [0u8; 8];
    gas.copy_from_slice(&record[352..360]);
    Some((
        b256(0),
        ExecutedFields {
            state_root: b256(32),
            receipts_root: b256(64),
            logs_bloom: Bloom::from_slice(&record[96..352]),
            gas_used: u64::from_be_bytes(gas),
            requests_hash: b256(360),
        },
    ))
}

#[derive(Debug)]
struct Sidecar {
    path: PathBuf,
    file: File,
    genesis_hash: B256,
    records: usize,
    /// The number of each block's record: a look-up reads that one only, and
    /// none for a block without a record.
    index: HashMap<B256, usize>,
    /// The directory's entry for the file is synced. Until then a crash can
    /// bring back the file before the last rewrite, so nothing more is filed.
    named: bool,
}

impl Sidecar {
    /// Makes the rename that put the file in place durable.
    fn sync_name(&mut self) -> Result<(), ExecutedFieldsError> {
        if !self.named {
            let dir = self
                .path
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            File::open(dir)
                .and_then(|dir| dir.sync_all())
                .map_err(|source| ExecutedFieldsError::Io {
                    path: dir.to_path_buf(),
                    source,
                })?;
            self.named = true;
        }
        Ok(())
    }

    fn io(&self, source: std::io::Error) -> ExecutedFieldsError {
        ExecutedFieldsError::Io {
            path: self.path.clone(),
            source,
        }
    }

    /// Writes the record of `hash` and syncs it. The place follows from the
    /// count of whole records, so what a failed write left behind (half a
    /// record on a full disk) is written over by the next one. A block that has
    /// a record already (one that can't be read) gets it at the same place.
    fn write(&mut self, hash: &B256, fields: &ExecutedFields) -> Result<(), ExecutedFieldsError> {
        self.sync_name()?;
        let number = self.index.get(hash).copied().unwrap_or(self.records);
        self.file
            .write_all_at(&encode_record(hash, fields), record_offset(number))
            .and_then(|()| self.file.sync_data())
            .map_err(|error| self.io(error))?;
        self.index.insert(*hash, number);
        self.records = self.records.max(number + 1);
        Ok(())
    }

    /// The result in the record of `hash`; `None` if it has none.
    fn read(&self, hash: &B256) -> Result<Option<ExecutedFields>, ExecutedFieldsError> {
        let Some(number) = self.index.get(hash) else {
            return Ok(None);
        };
        let mut record = [0u8; RECORD_LEN];
        self.file
            .read_exact_at(&mut record, record_offset(*number))
            .map_err(|error| self.io(error))?;
        match decode_record(&record) {
            Some((found, fields)) if found == *hash => Ok(Some(fields)),
            _ => Err(self.io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("record {number} is damaged"),
            ))),
        }
    }
}

const fn record_offset(number: usize) -> u64 {
    (FILE_HEADER_LEN + number * RECORD_LEN) as u64
}

/// Writes a fresh log holding `entries` at `path` (via a temporary file and
/// a rename). The caller makes the rename durable ([`Sidecar::sync_name`]).
fn write_log(
    path: &Path,
    genesis_hash: B256,
    entries: &[(B256, ExecutedFields)],
) -> Result<Sidecar, ExecutedFieldsError> {
    let mut bytes = Vec::with_capacity(FILE_HEADER_LEN + entries.len() * RECORD_LEN);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(genesis_hash.as_slice());
    for (hash, fields) in entries {
        bytes.extend_from_slice(&encode_record(hash, fields));
    }
    let temporary = path.with_extension("log.tmp");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temporary, path)?;
            Ok(file)
        })
        .map_err(|source| ExecutedFieldsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(Sidecar {
        path: path.to_path_buf(),
        file,
        genesis_hash,
        records: entries.len(),
        index: entries
            .iter()
            .enumerate()
            .map(|(number, (hash, _))| (*hash, number))
            .collect(),
        named: false,
    })
}

/// The executed-fields registry: the last [`KEEP`] results in memory and,
/// with a sidecar, every result durably. Pinned blocks are kept in both
/// whatever their age.
#[derive(Debug, Default)]
pub struct ExecutedFieldsRegistry {
    by_hash: HashMap<B256, ExecutedFields>,
    /// The unpinned blocks in memory, oldest first: the eviction order.
    order: VecDeque<B256>,
    /// Blocks never evicted nor compacted away (genesis, a CP1 pivot): a
    /// handful, so a vector.
    pinned: Vec<B256>,
    /// The last [`HEADS`] applied heads, oldest first.
    heads: VecDeque<B256>,
    sidecar: Option<Sidecar>,
}

impl ExecutedFieldsRegistry {
    /// An in-memory registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens (or creates) the durable log at `path` for the chain with
    /// `genesis_hash`, loading its records. A torn or corrupt tail is cut off
    /// at the last whole record; a log of another chain is refused. Genesis
    /// is pinned.
    pub fn open(path: &Path, genesis_hash: B256) -> Result<Self, ExecutedFieldsError> {
        Self::open_pinned(path, genesis_hash, &[])
    }

    /// [`Self::open`], with `pinned` pinned besides genesis: their records
    /// are loaded into memory whatever their position in the log and are
    /// never evicted, and every compaction rewrites them.
    pub fn open_pinned(
        path: &Path,
        genesis_hash: B256,
        pinned: &[B256],
    ) -> Result<Self, ExecutedFieldsError> {
        let mut registry = Self::new();
        registry.pin(genesis_hash);
        for hash in pinned {
            registry.pin(*hash);
        }
        if !path.exists() {
            let mut sidecar = write_log(path, genesis_hash, &[])?;
            sidecar.sync_name()?;
            registry.sidecar = Some(sidecar);
            return Ok(registry);
        }
        let io = |source| ExecutedFieldsError::Io {
            path: path.to_path_buf(),
            source,
        };
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|mut file| file.read_to_end(&mut bytes))
            .map_err(io)?;
        if bytes.len() < FILE_HEADER_LEN || &bytes[..MAGIC.len()] != MAGIC {
            return Err(ExecutedFieldsError::NotALog(path.to_path_buf()));
        }
        let found = B256::from_slice(&bytes[MAGIC.len()..FILE_HEADER_LEN]);
        if found != genesis_hash {
            return Err(ExecutedFieldsError::OtherChain {
                path: path.to_path_buf(),
                found,
                expected: genesis_hash,
            });
        }
        let mut index = HashMap::new();
        let mut records = 0;
        let mut good = FILE_HEADER_LEN;
        for record in bytes[FILE_HEADER_LEN..].chunks(RECORD_LEN) {
            let Some((hash, fields)) = decode_record(record) else {
                break;
            };
            registry.insert_in_memory(hash, fields);
            // An older log can hold a block twice: the first place counts,
            // before all of the block's descendants.
            index.entry(hash).or_insert(records);
            records += 1;
            good += RECORD_LEN;
        }
        let file = OpenOptions::new().read(true).write(true).open(path).map_err(io)?;
        if good != bytes.len() {
            tracing::warn!(
                target: "n42::executed_fields",
                path = %path.display(),
                kept = records,
                cut_bytes = bytes.len() - good,
                "executed-fields log has a torn or corrupt tail; cut at the last whole record"
            );
            file.set_len(good as u64)
                .and_then(|()| file.sync_all())
                .map_err(io)?;
        }
        registry.sidecar = Some(Sidecar {
            path: path.to_path_buf(),
            file,
            genesis_hash,
            records,
            index,
            // Not known of the last process: the first filing syncs it.
            named: false,
        });
        Ok(registry)
    }

    /// Exempts block `hash` from eviction and compaction.
    fn pin(&mut self, hash: B256) {
        if !self.pinned.contains(&hash) {
            self.pinned.push(hash);
            self.order.retain(|held| *held != hash);
        }
    }

    /// Whether block `hash` is pinned.
    pub fn is_pinned(&self, hash: &B256) -> bool {
        self.pinned.contains(hash)
    }

    fn insert_in_memory(&mut self, hash: B256, fields: ExecutedFields) {
        if self.by_hash.insert(hash, fields).is_none() && !self.pinned.contains(&hash) {
            self.order.push_back(hash);
        }
        while self.order.len() > KEEP {
            if let Some(old) = self.order.pop_front() {
                self.by_hash.remove(&old);
            }
        }
    }

    /// Files `fields` as the result of block `hash`; with a sidecar the
    /// record is on disk when this returns. Filing the same result again is
    /// a no-op; a different one is refused and the first is kept. A record
    /// that can't be read is written anew.
    pub fn insert(&mut self, hash: B256, fields: ExecutedFields) -> Result<(), ExecutedFieldsError> {
        if let Some(known) = self.get(&hash) {
            return match known.first_difference(&fields) {
                None => Ok(()),
                Some(field) => Err(ExecutedFieldsError::Conflict { hash, field }),
            };
        }
        if let Some(sidecar) = &mut self.sidecar {
            sidecar.write(&hash, &fields)?;
        }
        self.insert_in_memory(hash, fields);
        // The result is filed; a rewrite that fails is tried again at the next.
        if let Err(error) = self.compact_if_due() {
            tracing::error!(target: "n42::executed_fields", %error, "the executed-fields log could not be compacted");
        }
        Ok(())
    }

    /// [`Self::insert`] for a block with a parent, whose result must be here
    /// already: the order of the log is what a compaction goes by.
    pub fn insert_child(
        &mut self,
        hash: B256,
        parent: B256,
        fields: ExecutedFields,
    ) -> Result<(), ExecutedFieldsError> {
        if self.get(&parent).is_none() {
            return Err(ExecutedFieldsError::ParentMissing { hash, parent });
        }
        self.insert(hash, fields)
    }

    /// Marks block `hash` as an applied head: only records from before the
    /// oldest of the last [`HEADS`] are ever dropped from the log.
    pub fn note_applied_head(&mut self, hash: B256) {
        self.heads.retain(|head| *head != hash);
        self.heads.push_back(hash);
        if self.heads.len() > HEADS {
            self.heads.pop_front();
        }
    }

    /// Whether `hash` is one of the last [`HEADS`] applied heads.
    pub fn is_applied_head(&self, hash: &B256) -> bool {
        self.heads.contains(hash)
    }

    /// Drops the records [`Self::note_applied_head`] allows to drop.
    ///
    /// Nothing before [`HEADS`] heads are known, which are few after a start: a
    /// head need not be committed (a locked block is imported again to build on
    /// it), and the blocks that follow can leave it for another child of the
    /// committed one. Nothing either while one of the heads is a pinned block: a
    /// CP1 start can file the pivot again after its descendants.
    fn compact_if_due(&mut self) -> Result<(), ExecutedFieldsError> {
        let Some(sidecar) = &self.sidecar else {
            return Ok(());
        };
        if self.heads.len() < HEADS || self.heads.iter().any(|head| self.pinned.contains(head)) {
            return Ok(());
        }
        let head = self.heads.iter().filter_map(|head| sidecar.index.get(head)).min();
        let Some(head) = head.copied().filter(|head| *head >= COMPACT_AT) else {
            return Ok(());
        };
        let (path, genesis_hash) = (sidecar.path.clone(), sidecar.genesis_hash);
        let from = head - KEEP_DURABLE;
        let mut bytes = vec![0; (sidecar.records - from) * RECORD_LEN];
        sidecar
            .file
            .read_exact_at(&mut bytes, record_offset(from))
            .map_err(|error| sidecar.io(error))?;
        // The pinned blocks first, from memory (where they always are once
        // filed), then the rest in its order.
        let mut keep: Vec<_> = self
            .pinned
            .iter()
            .filter_map(|hash| Some((*hash, self.by_hash.get(hash).copied()?)))
            .collect();
        // Of a block an older log holds twice only the first record.
        keep.extend(
            (from..)
                .zip(bytes.chunks(RECORD_LEN))
                .filter_map(|(number, record)| Some((number, decode_record(record)?)))
                .filter(|(number, (hash, _))| {
                    sidecar.index.get(hash) == Some(number) && !self.pinned.contains(hash)
                })
                .map(|(_, record)| record),
        );
        self.sidecar.insert(write_log(&path, genesis_hash, &keep)?).sync_name()
    }

    /// The result filed for block `hash`, from memory or from the log. A
    /// record that can't be read is an ERROR in the node's log.
    pub fn get(&self, hash: &B256) -> Option<ExecutedFields> {
        if let Some(fields) = self.by_hash.get(hash) {
            return Some(*fields);
        }
        self.sidecar.as_ref()?.read(hash).unwrap_or_else(|error| {
            tracing::error!(target: "n42::executed_fields", %hash, %error,
                "this node has executed the block and can't read its result");
            None
        })
    }

    /// Blocks held in memory.
    pub fn len(&self) -> usize {
        self.by_hash.len()
    }

    /// Whether nothing is held in memory.
    pub fn is_empty(&self) -> bool {
        self.by_hash.is_empty()
    }

    /// Records in the durable log (`None` without one).
    pub fn durable_records(&self) -> Option<usize> {
        self.sidecar.as_ref().map(|sidecar| sidecar.records)
    }
}

static REGISTRY: Mutex<Option<ExecutedFieldsRegistry>> = Mutex::new(None);
/// Signalled on every filing, for [`wait_for_executed_fields`].
static FILED: Condvar = Condvar::new();

fn with_registry<T>(f: impl FnOnce(&mut ExecutedFieldsRegistry) -> T) -> T {
    let mut guard = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    f(guard.get_or_insert_with(ExecutedFieldsRegistry::new))
}

/// Drops the process registry, as a process exit does: for tests that play
/// a node's restart in one process, where [`install_executed_fields_log`]
/// would otherwise carry the earlier in-memory entries over.
#[doc(hidden)]
pub fn reset_executed_fields_registry_for_tests() {
    *REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// Installs the process registry over the durable log at `path` and seeds
/// genesis with its own fields (`genesis` is the genesis header, A6).
/// Returns the number of records loaded. Done once at start-up, before any
/// block is executed; the in-memory entries filed so far are kept.
pub fn install_executed_fields_log(
    path: &Path,
    genesis_hash: B256,
    genesis: &alloy_consensus::Header,
) -> Result<usize, ExecutedFieldsError> {
    install_executed_fields_log_pinned(path, genesis_hash, genesis, &[])
}

/// [`install_executed_fields_log`] with `pinned` pinned besides genesis
/// (see [`ExecutedFieldsRegistry::open_pinned`]): a CP1 node pins its pivot.
pub fn install_executed_fields_log_pinned(
    path: &Path,
    genesis_hash: B256,
    genesis: &alloy_consensus::Header,
    pinned: &[B256],
) -> Result<usize, ExecutedFieldsError> {
    // A long log takes a while to scan; say so before the start-up waits on it.
    tracing::info!(
        target: "n42::profile1",
        path = %path.display(),
        bytes = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0),
        pinned = pinned.len(),
        "scanning the executed-fields log"
    );
    let opened = ExecutedFieldsRegistry::open_pinned(path, genesis_hash, pinned)?;
    let loaded = opened.durable_records().unwrap_or_default();
    with_registry(|registry| {
        let earlier: Vec<_> = registry
            .pinned
            .iter()
            .chain(registry.order.iter())
            .filter_map(|hash| Some((*hash, registry.by_hash.get(hash).copied()?)))
            .collect();
        *registry = opened;
        for (hash, fields) in earlier {
            registry.insert(hash, fields)?;
        }
        registry.insert(genesis_hash, ExecutedFields::carried_by(genesis))
    })?;
    FILED.notify_all();
    Ok(loaded)
}

/// Files the result of block `hash` in the process registry (durably once
/// a log is installed).
pub fn remember_executed_fields(
    hash: B256,
    fields: ExecutedFields,
) -> Result<(), ExecutedFieldsError> {
    let filed = with_registry(|registry| registry.insert(hash, fields));
    FILED.notify_all();
    filed
}

/// Files the result of a block this node executed on `parent` (see
/// [`ExecutedFieldsRegistry::insert_child`]). Every execution goes this way;
/// [`remember_executed_fields`] is for a block without a parent here (a pivot).
pub fn remember_executed_child(
    hash: B256,
    parent: B256,
    fields: ExecutedFields,
) -> Result<(), ExecutedFieldsError> {
    let filed = with_registry(|registry| registry.insert_child(hash, parent, fields));
    FILED.notify_all();
    filed
}

/// The result filed for block `hash` in the process registry.
pub fn executed_fields(hash: &B256) -> Option<ExecutedFields> {
    with_registry(|registry| registry.get(hash))
}

/// Marks block `hash` as an applied head in the process registry (see
/// [`ExecutedFieldsRegistry::note_applied_head`]). Every place that moves the
/// executed head calls it; a missed call only lets the log grow.
pub fn note_applied_head(hash: B256) {
    with_registry(|registry| registry.note_applied_head(hash));
}

/// Whether the process registry knows `hash` as an applied head: for the
/// callers' tests.
#[doc(hidden)]
pub fn is_applied_head(hash: &B256) -> bool {
    with_registry(|registry| registry.is_applied_head(hash))
}

/// [`executed_fields`], waiting up to `timeout` for it to be filed: a
/// leader's parent may still be importing when its build starts (design
/// section 1.3: wait, never guess).
pub fn wait_for_executed_fields(hash: &B256, timeout: Duration) -> Option<ExecutedFields> {
    let deadline = Instant::now() + timeout;
    let mut guard = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if let Some(found) = guard.as_ref().and_then(|registry| registry.get(hash)) {
            return Some(found);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        guard = FILED
            .wait_timeout(guard, deadline - now)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

/// A block this node refused because a field it carries is not this node's
/// result for its parent (A10). Kept so that a later commit of the block can
/// be recognised as a deferred-execution fault (E12) with its evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CarriedMismatch {
    /// The refused block's parent.
    pub parent: B256,
    /// The first field that differs (`stateRoot`, `receiptsRoot`, ...).
    pub field: &'static str,
    /// What the block carries.
    pub carried: ExecutedFields,
    /// This node's result for the parent.
    pub expected: ExecutedFields,
}

/// How many refused blocks are remembered.
const MISMATCHES_KEPT: usize = 256;

static MISMATCHES: Mutex<VecDeque<(B256, CarriedMismatch)>> = Mutex::new(VecDeque::new());

/// Remembers that block `hash` was refused for carrying `mismatch`.
pub fn record_carried_mismatch(hash: B256, mismatch: CarriedMismatch) {
    let mut kept = MISMATCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if kept.iter().any(|(known, _)| *known == hash) {
        return;
    }
    if kept.len() >= MISMATCHES_KEPT {
        kept.pop_front();
    }
    kept.push_back((hash, mismatch));
}

/// The mismatch block `hash` was refused for, if it was refused here.
pub fn carried_mismatch(hash: &B256) -> Option<CarriedMismatch> {
    MISMATCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(known, _)| known == hash)
        .map(|(_, mismatch)| *mismatch)
}

/// Why a node may not resume from its head (design 3.8).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RestartError {
    /// The head is above genesis and its result is not in the log.
    #[error(
        "no executed result for head {number} ({hash}): its child would carry it and it is never \
         taken from a header; re-import the head from a peer's committed range into an empty \
         datadir, or restore executed_fields.log from this node's backup"
    )]
    HeadResultMissing {
        /// Head number.
        number: u64,
        /// Head hash.
        hash: B256,
    },
}

/// A restarting node needs its own result for its head: the first block it
/// builds or checks carries it (design 3.8). It is never adopted from a
/// header (this node's or a peer's); genesis is filed from its own header
/// when the log is installed.
pub fn require_head_result(number: u64, hash: B256) -> Result<ExecutedFields, RestartError> {
    executed_fields(&hash).ok_or(RestartError::HeadResultMissing { number, hash })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(tag: u8) -> ExecutedFields {
        ExecutedFields {
            state_root: B256::repeat_byte(tag),
            receipts_root: B256::repeat_byte(tag.wrapping_add(1)),
            logs_bloom: Bloom::repeat_byte(tag.wrapping_add(2)),
            gas_used: u64::from(tag) * 21_000,
            requests_hash: B256::repeat_byte(tag.wrapping_add(3)),
        }
    }

    fn hash(n: u64) -> B256 {
        B256::left_padding_from(&n.to_be_bytes())
    }

    const GENESIS: B256 = B256::repeat_byte(0x99);

    #[test]
    fn insert_get_and_conflict() {
        let mut registry = ExecutedFieldsRegistry::new();
        registry.insert(hash(1), fields(1)).unwrap();
        assert_eq!(registry.get(&hash(1)), Some(fields(1)));
        registry.insert(hash(1), fields(1)).unwrap();
        let mut other = fields(1);
        other.gas_used += 1;
        assert!(matches!(
            registry.insert(hash(1), other),
            Err(ExecutedFieldsError::Conflict { field: "gasUsed", .. })
        ));
        assert_eq!(registry.get(&hash(1)), Some(fields(1)), "the first result is kept");
        assert_eq!(registry.get(&hash(2)), None);
    }

    #[test]
    fn memory_keeps_the_newest() {
        let mut registry = ExecutedFieldsRegistry::new();
        for n in 0..(KEEP as u64 + 10) {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        assert_eq!(registry.len(), KEEP);
        assert!(!registry.by_hash.contains_key(&hash(9)));
        assert!(registry.by_hash.contains_key(&hash(10)));
        assert!(registry.by_hash.contains_key(&hash(KEEP as u64 + 9)));
    }

    #[test]
    fn every_field_is_named_on_difference() {
        let base = fields(1);
        let mut each = [base; 5];
        each[0].state_root = B256::ZERO;
        each[1].receipts_root = B256::ZERO;
        each[2].logs_bloom = Bloom::ZERO;
        each[3].gas_used = 0;
        each[4].requests_hash = B256::ZERO;
        let names: Vec<_> = each
            .iter()
            .map(|changed| changed.first_difference(&base).unwrap())
            .collect();
        assert_eq!(names, ["stateRoot", "receiptsRoot", "logsBloom", "gasUsed", "requestsHash"]);
        assert_eq!(base.first_difference(&base), None);
    }

    #[test]
    fn the_log_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        {
            let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
            for n in 1..=5 {
                registry.insert(hash(n), fields(n as u8)).unwrap();
            }
            assert_eq!(registry.durable_records(), Some(5));
        }
        let registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.durable_records(), Some(5));
        for n in 1..=5 {
            assert_eq!(registry.get(&hash(n)), Some(fields(n as u8)));
        }
        assert_eq!(
            std::fs::metadata(&path).unwrap().len() as usize,
            FILE_HEADER_LEN + 5 * RECORD_LEN
        );
    }

    #[test]
    fn a_torn_or_corrupt_tail_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        {
            let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
            for n in 1..=3 {
                registry.insert(hash(n), fields(n as u8)).unwrap();
            }
        }
        // A crash mid-append: half a record.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&encode_record(&hash(4), &fields(4))[..RECORD_LEN / 2]).unwrap();
        drop(file);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.durable_records(), Some(3));
        assert_eq!(registry.get(&hash(4)), None);
        // Appends continue on the cut log.
        registry.insert(hash(4), fields(4)).unwrap();
        drop(registry);
        // A flipped byte in the last record: that record and everything
        // after it is cut.
        let mut bytes = std::fs::read(&path).unwrap();
        let last = FILE_HEADER_LEN + 3 * RECORD_LEN;
        bytes[last + 40] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.durable_records(), Some(3));
        assert_eq!(registry.get(&hash(3)), Some(fields(3)));
        assert_eq!(registry.get(&hash(4)), None);
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, last);
    }

    #[test]
    fn another_chains_log_or_a_foreign_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        drop(ExecutedFieldsRegistry::open(&path, GENESIS).unwrap());
        assert!(matches!(
            ExecutedFieldsRegistry::open(&path, B256::repeat_byte(1)),
            Err(ExecutedFieldsError::OtherChain { .. })
        ));
        let foreign = dir.path().join("foreign.log");
        std::fs::write(&foreign, b"not a log at all, but long enough to have a header").unwrap();
        assert!(matches!(
            ExecutedFieldsRegistry::open(&foreign, GENESIS),
            Err(ExecutedFieldsError::NotALog(_))
        ));
    }

    /// The CP1 incident (devlog-239): the pivot is the log's first record
    /// and more than [`KEEP`] blocks follow it. Reopened with the pivot
    /// pinned, it is still held in memory; genesis is pinned on any open.
    #[test]
    fn a_pinned_pivot_is_found_after_more_than_keep_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let pivot = hash(0xc0_0001);
        {
            let mut registry = ExecutedFieldsRegistry::open_pinned(&path, GENESIS, &[pivot]).unwrap();
            registry.insert(pivot, fields(0xc1)).unwrap();
            for n in 1..=(KEEP as u64 + 44) {
                registry.insert(hash(n), fields(n as u8)).unwrap();
            }
            assert_eq!(registry.get(&pivot), Some(fields(0xc1)), "never evicted while running");
            assert_eq!(registry.durable_records(), Some(KEEP + 45));
        }
        let registry = ExecutedFieldsRegistry::open_pinned(&path, GENESIS, &[pivot]).unwrap();
        assert_eq!(registry.durable_records(), Some(KEEP + 45));
        assert_eq!(registry.get(&pivot), Some(fields(0xc1)), "the pivot after a restart");
        assert!(registry.is_pinned(&pivot) && registry.is_pinned(&GENESIS));
        assert_eq!(registry.len(), KEEP + 1, "KEEP unpinned blocks plus the pivot");
        assert!(!registry.by_hash.contains_key(&hash(44)));
        assert!(registry.by_hash.contains_key(&hash(45)));
        // Without the pin the pivot is in the log only.
        let unpinned = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert!(!unpinned.by_hash.contains_key(&pivot));
        assert_eq!(unpinned.get(&pivot), Some(fields(0xc1)));
    }

    /// More than [`COMPACT_AT`] records: the compaction rewrites the pinned
    /// pivot and genesis first, so the file and the memory still hold them,
    /// through a reopen and a second compaction.
    #[test]
    fn compaction_keeps_the_pinned_pivot_on_disk_and_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let pivot = hash(0xc0_0002);
        let first_record_hash = |path: &Path| {
            let bytes = std::fs::read(path).unwrap();
            decode_record(&bytes[FILE_HEADER_LEN..FILE_HEADER_LEN + RECORD_LEN]).unwrap().0
        };
        let mut registry = ExecutedFieldsRegistry::open_pinned(&path, GENESIS, &[pivot]).unwrap();
        registry.insert(GENESIS, fields(0x99)).unwrap();
        registry.insert(pivot, fields(0xc2)).unwrap();
        for n in 1..=(COMPACT_AT as u64 + 200) {
            registry.insert(hash(n), fields(n as u8)).unwrap();
            registry.note_applied_head(hash(n));
        }
        // Compacted once: genesis, the pivot, then the newest records.
        assert!(registry.durable_records().unwrap() < COMPACT_AT);
        assert_eq!(registry.get(&pivot), Some(fields(0xc2)));
        assert_eq!(registry.get(&GENESIS), Some(fields(0x99)));
        assert_eq!(first_record_hash(&path), GENESIS);
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open_pinned(&path, GENESIS, &[pivot]).unwrap();
        assert_eq!(registry.get(&pivot), Some(fields(0xc2)), "the pivot after compaction and a restart");
        assert_eq!(registry.get(&GENESIS), Some(fields(0x99)));
        // A second compaction keeps them again, once each.
        for n in (COMPACT_AT as u64 + 201)..=(3 * COMPACT_AT as u64) {
            registry.insert(hash(n), fields(n as u8)).unwrap();
            registry.note_applied_head(hash(n));
        }
        let records = registry.durable_records().unwrap();
        assert!(records <= COMPACT_AT + HEADS);
        drop(registry);
        let bytes = std::fs::read(&path).unwrap();
        let held: Vec<_> = bytes[FILE_HEADER_LEN..]
            .chunks(RECORD_LEN)
            .filter_map(decode_record)
            .map(|(hash, _)| hash)
            .collect();
        assert_eq!(held.len(), records);
        assert_eq!(held.iter().filter(|hash| **hash == pivot).count(), 1);
        assert_eq!(held.iter().filter(|hash| **hash == GENESIS).count(), 1);
        let registry = ExecutedFieldsRegistry::open_pinned(&path, GENESIS, &[pivot]).unwrap();
        assert_eq!(registry.get(&pivot), Some(fields(0xc2)));
        assert_eq!(registry.get(&hash(3 * COMPACT_AT as u64)), Some(fields((3 * COMPACT_AT) as u8)));
    }

    /// A genesis-started node: genesis is pinned, so the re-seeding at every
    /// install finds it in memory and appends nothing however long the
    /// chain is (before the pin, each restart after [`KEEP`] blocks appended
    /// a duplicate genesis record).
    #[test]
    fn genesis_is_pinned_and_not_refiled_on_restart() {
        let _global = GLOBAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let genesis = alloy_consensus::Header { number: 0, gas_limit: 0x2391, ..Default::default() };
        let genesis_hash = genesis.hash_slow();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("executed_fields.log");
        install_executed_fields_log(&log, genesis_hash, &genesis).unwrap();
        for n in 1..=(KEEP as u64 + 10) {
            remember_executed_fields(hash(0x2391_0000 + n), fields(n as u8)).unwrap();
        }
        // (Entries other tests left in the process registry are carried
        // into the log by the first install; count what is on disk.)
        let before = std::fs::metadata(&log).unwrap().len() as usize;
        let records = (before - FILE_HEADER_LEN) / RECORD_LEN;
        assert!(records > KEEP + 10);
        let loaded = install_executed_fields_log(&log, genesis_hash, &genesis).unwrap();
        assert_eq!(loaded, records);
        assert_eq!(executed_fields(&genesis_hash), Some(ExecutedFields::carried_by(&genesis)));
        assert_eq!(
            std::fs::metadata(&log).unwrap().len() as usize,
            before,
            "no duplicate genesis record"
        );
    }

    /// A log at `dir` with results 1..=`blocks`, each an applied head.
    fn heads_log(dir: &Path, blocks: u64) -> (PathBuf, ExecutedFieldsRegistry) {
        let path = dir.join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        for n in 1..=blocks {
            registry.insert(hash(n), fields(n as u8)).unwrap();
            registry.note_applied_head(hash(n));
        }
        (path, registry)
    }

    /// Blocks commit: the log keeps the last heads and [`KEEP_DURABLE`] before
    /// them, and drops what is older.
    #[test]
    fn the_log_drops_what_is_older_than_the_last_heads() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = 2 * COMPACT_AT as u64;
        let (path, registry) = heads_log(dir.path(), blocks);
        assert!(registry.durable_records().unwrap() <= COMPACT_AT + HEADS);
        for registry in [registry, ExecutedFieldsRegistry::open(&path, GENESIS).unwrap()] {
            assert_eq!(registry.get(&hash(1)), None);
            for n in blocks - (HEADS + KEEP_DURABLE) as u64 + 2..=blocks {
                assert_eq!(registry.get(&hash(n)), Some(fields(n as u8)));
            }
        }
        assert!(!dir.path().join("executed_fields.log.tmp").exists());
    }

    /// No block commits for very long: siblings on the head, then a child A of
    /// the head and very many children of A. Whatever was built on the head
    /// stays, in this process and after a restart: the head's result, A's (the
    /// parent of the next locked block) and that of a child nobody uses.
    #[test]
    fn a_stall_costs_no_result_from_the_head_on() {
        let dir = tempfile::tempdir().unwrap();
        // The next record already makes a compaction due.
        let head = (COMPACT_AT + HEADS) as u64;
        let (path, mut registry) = heads_log(dir.path(), head);
        let (parent, unused) = (hash(0xa000_0001), hash(0xa000_0002));
        let stall = 2 * COMPACT_AT as u64;
        for n in 1..=stall {
            registry.insert(hash(0x1000_0000 + n), fields(n as u8)).unwrap();
        }
        registry.insert(parent, fields(0xa1)).unwrap();
        registry.insert(unused, fields(0xa2)).unwrap();
        for n in 1..=stall {
            registry.insert(hash(0x2000_0000 + n), fields(n as u8)).unwrap();
        }
        let after_restart = |registry: &ExecutedFieldsRegistry| {
            assert!(!registry.by_hash.contains_key(&parent), "in the log only");
            assert_eq!(registry.get(&hash(head)), Some(fields(head as u8)));
            assert_eq!(registry.get(&parent), Some(fields(0xa1)));
            assert_eq!(registry.get(&unused), Some(fields(0xa2)));
        };
        after_restart(&registry);
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        registry.note_applied_head(hash(head));
        after_restart(&registry);
        // The restarted node goes on without a commit.
        for n in 1..=COMPACT_AT as u64 {
            registry.insert(hash(0x3000_0000 + n), fields(n as u8)).unwrap();
        }
        after_restart(&registry);
    }

    /// A stall, a restart, and heads replayed above the block the execution
    /// layer has persisted: the start names that block before the replay, so a
    /// compaction keeps it for the next crash, which comes back to it.
    #[test]
    fn a_crash_after_a_replay_finds_the_persisted_head_again() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut registry) = heads_log(dir.path(), 1);
        for n in 2..=2 * COMPACT_AT as u64 {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        let persisted = 0x5000;
        registry.insert(hash(persisted), fields(5)).unwrap();
        registry.note_applied_head(hash(persisted));
        for n in 1..=2 * KEEP_DURABLE as u64 {
            registry.insert(hash(0x1000_0000 + n), fields(n as u8)).unwrap();
        }
        assert_eq!(registry.get(&hash(2)), Some(fields(2)), "not compacted yet");
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        registry.note_applied_head(hash(persisted));
        for n in 1..HEADS as u64 {
            registry.insert(hash(0x2000_0000 + n), fields(n as u8)).unwrap();
            registry.note_applied_head(hash(0x2000_0000 + n));
        }
        registry.insert(hash(0x3000_0000), fields(3)).unwrap();
        assert_eq!(registry.get(&hash(2)), None, "compacted");
        drop(registry);
        let registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.get(&hash(persisted)), Some(fields(5)));
        for n in 1..HEADS as u64 {
            assert!(registry.get(&hash(0x2000_0000 + n)).is_some());
        }
    }

    /// The order a compaction goes by: no result before its parent's.
    #[test]
    fn a_result_is_refused_before_its_parents() {
        let mut registry = ExecutedFieldsRegistry::new();
        assert!(matches!(
            registry.insert_child(hash(2), hash(1), fields(2)),
            Err(ExecutedFieldsError::ParentMissing { .. })
        ));
        assert_eq!(registry.get(&hash(2)), None);
        registry.insert(hash(1), fields(1)).unwrap();
        registry.insert_child(hash(2), hash(1), fields(2)).unwrap();
        assert_eq!(registry.get(&hash(2)), Some(fields(2)));
    }

    /// The pivot filed again after its descendants (a CP1 start whose log had
    /// lost it): as long as it is a head, its place says nothing.
    #[test]
    fn nothing_is_dropped_while_a_pinned_block_is_a_head() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let pivot = hash(0xc0_0003);
        let mut registry = ExecutedFieldsRegistry::open_pinned(&path, GENESIS, &[pivot]).unwrap();
        for n in 1..=(COMPACT_AT + KEEP_DURABLE) as u64 {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        registry.insert(pivot, fields(0xc3)).unwrap();
        registry.note_applied_head(pivot);
        for n in 1..HEADS as u64 {
            registry.insert(hash(0x1000_0000 + n), fields(1)).unwrap();
            registry.note_applied_head(hash(0x1000_0000 + n));
        }
        registry.insert(hash(0x2000_0000), fields(1)).unwrap();
        assert_eq!(registry.get(&hash(1)), Some(fields(1)));
        // One more head, and the pivot is none any longer.
        registry.note_applied_head(hash(0x2000_0000));
        registry.insert(hash(0x2000_0001), fields(1)).unwrap();
        assert_eq!(registry.get(&hash(1)), None);
        assert_eq!(registry.get(&pivot), Some(fields(0xc3)));
    }

    /// The locked block, imported again to build on it, is the head a restart
    /// begins with, long after the committed one was filed. The others then go
    /// on with another child of the committed block, whose result is needed.
    #[test]
    fn a_restart_on_an_uncommitted_head_keeps_the_committed_ones_result() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut registry) = heads_log(dir.path(), 1);
        for n in 2..=COMPACT_AT as u64 {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        let locked = hash(0x5000);
        registry.insert_child(locked, hash(1), fields(5)).unwrap();
        registry.note_applied_head(locked);
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        registry.note_applied_head(locked);
        registry.insert_child(hash(0x5001), locked, fields(6)).unwrap();
        assert_eq!(registry.get(&hash(1)), Some(fields(1)));
    }

    /// Of a block an older log holds twice the first place counts, also after a
    /// compaction.
    #[test]
    fn a_compaction_keeps_the_first_of_two_records() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = COMPACT_AT as u64;
        let (path, registry) = heads_log(dir.path(), blocks);
        drop(registry);
        // What main wrote for a block executed again after it left memory.
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        let twice = hash(blocks - 10);
        file.write_all_at(
            &encode_record(&twice, &fields((blocks - 10) as u8)),
            record_offset(COMPACT_AT),
        )
        .unwrap();
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        for n in 1..=HEADS as u64 + 1 {
            registry.insert(hash(0x1000_0000 + n), fields(1)).unwrap();
            registry.note_applied_head(hash(0x1000_0000 + n));
        }
        assert_eq!(registry.get(&hash(1)), None, "compacted");
        let index = &registry.sidecar.as_ref().unwrap().index;
        assert_eq!(index[&twice] + 1, index[&hash(blocks - 9)]);
        assert_eq!(registry.durable_records(), Some(index.len()));
    }

    /// Nothing is filed while the file's name in its directory is not synced:
    /// a crash could bring the file before the last rewrite back.
    #[test]
    fn nothing_is_filed_until_the_files_name_is_synced() {
        let dir = tempfile::tempdir().unwrap();
        let (path, registry) = heads_log(dir.path(), 1);
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        let sidecar = registry.sidecar.as_mut().unwrap();
        assert!(!sidecar.named, "not known after a start");
        // A directory that can't be opened.
        sidecar.path = dir.path().join("gone").join("executed_fields.log");
        for _ in 0..2 {
            assert!(registry.insert(hash(2), fields(2)).is_err());
            assert_eq!(registry.get(&hash(2)), None);
        }
        registry.sidecar.as_mut().unwrap().path = path;
        registry.insert(hash(2), fields(2)).unwrap();
        assert!(registry.sidecar.as_ref().unwrap().named);
        assert_eq!(registry.durable_records(), Some(2));
    }

    /// The rewrite of the log fails: the result is filed all the same, and the
    /// rewrite is made up for.
    #[test]
    fn a_failed_compaction_costs_no_result() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut registry) = heads_log(dir.path(), (COMPACT_AT + HEADS) as u64);
        // A directory in the temporary file's place.
        let temporary = path.with_extension("log.tmp");
        std::fs::create_dir(&temporary).unwrap();
        registry.insert(hash(0x1000_0001), fields(1)).unwrap();
        assert_eq!(registry.durable_records(), Some(COMPACT_AT + HEADS + 1));
        assert_eq!(
            ExecutedFieldsRegistry::open(&path, GENESIS).unwrap().get(&hash(0x1000_0001)),
            Some(fields(1))
        );
        std::fs::remove_dir(&temporary).unwrap();
        registry.insert(hash(0x1000_0002), fields(2)).unwrap();
        assert!(registry.durable_records().unwrap() < COMPACT_AT, "compacted");
        drop(registry);
        let registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.get(&hash(0x1000_0001)), Some(fields(1)));
        assert_eq!(registry.get(&hash(0x1000_0002)), Some(fields(2)));
    }

    /// Without a known head nothing is dropped.
    #[test]
    fn a_log_without_a_known_head_only_grows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        for n in 0..HEADS as u64 {
            registry.note_applied_head(hash(0xdead_0000 + n));
        }
        for n in 0..COMPACT_AT as u64 + 10 {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        assert_eq!(registry.durable_records(), Some(COMPACT_AT + 10));
        assert_eq!(registry.get(&hash(0)), Some(fields(0)));
    }

    /// A result only the log has is compared like one in memory.
    #[test]
    fn a_result_in_the_log_only_is_not_filed_twice() {
        let dir = tempfile::tempdir().unwrap();
        let (_path, mut registry) = heads_log(dir.path(), KEEP as u64 + 1);
        assert!(!registry.by_hash.contains_key(&hash(1)));
        registry.insert(hash(1), fields(1)).unwrap();
        assert_eq!(registry.durable_records(), Some(KEEP + 1));
        assert!(matches!(
            registry.insert(hash(1), fields(2)),
            Err(ExecutedFieldsError::Conflict { .. })
        ));
        assert_eq!(registry.get(&hash(1)), Some(fields(1)));
    }

    /// A damaged record gives no result, never a wrong one; the block executed
    /// again writes it at its old place, before its descendants.
    #[test]
    fn a_damaged_record_is_written_anew_at_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut registry) = heads_log(dir.path(), KEEP as u64 + 1);
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(&[0xff; 8], record_offset(0) + 40).unwrap();
        assert_eq!(registry.get(&hash(1)), None);
        registry.insert(hash(1), fields(1)).unwrap();
        assert_eq!(registry.durable_records(), Some(KEEP + 1));
        drop(registry);
        let registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.sidecar.as_ref().unwrap().index[&hash(1)], 0);
        assert_eq!(registry.get(&hash(1)), Some(fields(1)));
    }

    /// The next record is written over what a failed write left behind.
    #[test]
    fn a_record_after_a_failed_one_is_readable() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut registry) = heads_log(dir.path(), 1);
        // A file opened for reading refuses the write.
        let writable = std::mem::replace(
            &mut registry.sidecar.as_mut().unwrap().file,
            File::open(&path).unwrap(),
        );
        assert!(registry.insert(hash(2), fields(2)).is_err());
        assert_eq!(registry.get(&hash(2)), None);
        // What a full disk leaves behind.
        writable.write_all_at(&[7; RECORD_LEN / 2], record_offset(1)).unwrap();
        registry.sidecar.as_mut().unwrap().file = writable;
        registry.insert(hash(2), fields(2)).unwrap();
        drop(registry);
        let registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.durable_records(), Some(2));
        assert_eq!(registry.get(&hash(2)), Some(fields(2)));
    }

    /// Genesis's own fields from the V1 genesis (A6): its QMDB alloc root,
    /// the empty receipts root, a zero bloom, no gas, `sha256("")`.
    /// Serialises the tests that install the process registry.
    static GLOBAL: Mutex<()> = Mutex::new(());

    #[test]
    fn the_genesis_entry_is_the_v1_genesis_header() {
        let _global = GLOBAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let (spec, _, genesis) = n42_chainspec::profile1::profile1_chain_spec(&json).unwrap();
        let carried = ExecutedFields::carried_by(&genesis.header);
        assert_eq!(carried.state_root, genesis.header.state_root);
        assert_eq!(carried.receipts_root, alloy_consensus::EMPTY_ROOT_HASH);
        assert_eq!(carried.logs_bloom, Bloom::ZERO);
        assert_eq!(carried.gas_used, 0);
        assert_eq!(carried.requests_hash, n42_chainspec::profile1::PROFILE1_REQUESTS_HASH);

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("executed_fields.log");
        install_executed_fields_log(&log, spec.genesis_hash(), &genesis.header).unwrap();
        assert_eq!(executed_fields(&spec.genesis_hash()), Some(carried));
        // Waiting for a block filed by another thread.
        let later = hash(0xfeed);
        let filer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            remember_executed_fields(later, fields(5)).unwrap();
        });
        assert_eq!(wait_for_executed_fields(&later, Duration::from_secs(5)), Some(fields(5)));
        filer.join().unwrap();
        assert_eq!(wait_for_executed_fields(&hash(0xdead), Duration::from_millis(10)), None);
        drop(dir);
    }

    /// Design 3.8: a restart resumes only from a head whose result is in the
    /// log. A clean restart has it; a head whose record was torn by a crash
    /// (it was never made valid, so its block is re-imported) or a lost log
    /// refuses the start; genesis always has its own.
    #[test]
    fn a_restart_needs_the_heads_own_result() {
        let _global = GLOBAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let genesis = alloy_consensus::Header::default();
        let genesis_hash = genesis.hash_slow();
        // What an earlier test in this process may leave behind: a full
        // in-memory window. The install below plays a fresh process, so the
        // registry is dropped first; carried over, these entries would evict
        // the head's record (the order-dependent failure this guards).
        let earlier = tempfile::tempdir().unwrap();
        let earlier_log = earlier.path().join("executed_fields.log");
        install_executed_fields_log(&earlier_log, genesis_hash, &genesis).unwrap();
        for n in 1..=(KEEP as u64 + 1) {
            remember_executed_fields(hash(0x3800_0000 + n), fields(n as u8)).unwrap();
        }
        reset_executed_fields_registry_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("executed_fields.log");
        let (head, torn) = (hash(0x3801), hash(0x3802));
        {
            let mut registry = ExecutedFieldsRegistry::open(&log, genesis_hash).unwrap();
            registry.insert(head, fields(1)).unwrap();
            registry.insert(torn, fields(2)).unwrap();
        }
        // The crash tore the last record.
        let len = std::fs::metadata(&log).unwrap().len();
        OpenOptions::new().write(true).open(&log).unwrap().set_len(len - 9).unwrap();

        install_executed_fields_log(&log, genesis_hash, &genesis).unwrap();
        assert_eq!(require_head_result(5, head), Ok(fields(1)), "clean restart");
        assert_eq!(
            require_head_result(6, torn),
            Err(RestartError::HeadResultMissing { number: 6, hash: torn }),
            "a torn head record refuses the start"
        );
        assert_eq!(require_head_result(0, genesis_hash), Ok(ExecutedFields::carried_by(&genesis)));
        // The header of the head's child is never a source: only filing is.
        let lost = hash(0x3803);
        assert!(require_head_result(9, lost).is_err());
        remember_executed_fields(torn, fields(2)).unwrap();
        assert_eq!(require_head_result(6, torn), Ok(fields(2)), "re-imported and filed");
    }
}
