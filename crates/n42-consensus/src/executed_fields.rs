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
//! chain's genesis hash and compacted to its last [`KEEP_DURABLE`] records.
//!
//! Pinned blocks are exempt from both bounds: genesis, and the pivot of a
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
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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

/// Blocks kept in memory: a validator needs the parent, a leader the
/// parent, a restart the persisted head; a few views of forks besides.
/// Pinned blocks come on top of these.
pub const KEEP: usize = 256;

/// Applied heads held besides [`KEEP`], and as many committed blocks. More
/// than one: after a crash the execution layer can come back at a head some
/// blocks below the last one applied.
pub const HELD: usize = 128;

/// Records the durable log is compacted to, pinned and held blocks besides.
pub const KEEP_DURABLE: usize = 1024;

/// The log is rewritten to [`KEEP_DURABLE`] records once it holds this many.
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
    /// The blocks with a record: a look-up of any other need not read the log.
    known: HashSet<B256>,
    /// An append failed and may have left half a record behind.
    unfinished: bool,
}

impl Sidecar {
    /// Cuts the file back to its last whole record: half a one (a full disk)
    /// would make every later one unreadable.
    fn cut_unfinished(&mut self) -> std::io::Result<()> {
        let good = (FILE_HEADER_LEN + self.records * RECORD_LEN) as u64;
        self.file.set_len(good)?;
        self.file.seek(SeekFrom::Start(good)).map(drop)
    }

    fn io(&self, source: std::io::Error) -> ExecutedFieldsError {
        ExecutedFieldsError::Io {
            path: self.path.clone(),
            source,
        }
    }

    fn append(&mut self, hash: &B256, fields: &ExecutedFields) -> Result<(), ExecutedFieldsError> {
        if self.unfinished {
            self.cut_unfinished().map_err(|error| self.io(error))?;
            self.unfinished = false;
        }
        let record = encode_record(hash, fields);
        if let Err(error) = self
            .file
            .write_all(&record)
            .and_then(|()| self.file.sync_data())
        {
            self.unfinished = true;
            return Err(self.io(error));
        }
        self.records += 1;
        self.known.insert(*hash);
        Ok(())
    }
}

/// Writes a fresh log holding `entries` at `path` (via a temporary file and
/// a rename) and opens it for appending.
fn write_log(
    path: &Path,
    genesis_hash: B256,
    entries: &[(B256, ExecutedFields)],
) -> Result<Sidecar, ExecutedFieldsError> {
    let io = |source| ExecutedFieldsError::Io {
        path: path.to_path_buf(),
        source,
    };
    let temporary = path.with_extension("log.tmp");
    {
        let mut file = File::create(&temporary).map_err(io)?;
        let mut bytes = Vec::with_capacity(FILE_HEADER_LEN + entries.len() * RECORD_LEN);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(genesis_hash.as_slice());
        for (hash, fields) in entries {
            bytes.extend_from_slice(&encode_record(hash, fields));
        }
        file.write_all(&bytes).and_then(|()| file.sync_all()).map_err(io)?;
    }
    std::fs::rename(&temporary, path).map_err(io)?;
    // The rename is durable only once its directory is: a failed directory
    // fsync is an error like a failed file fsync.
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|source| ExecutedFieldsError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
    let file = OpenOptions::new().append(true).open(path).map_err(io)?;
    Ok(Sidecar {
        path: path.to_path_buf(),
        file,
        genesis_hash,
        records: entries.len(),
        known: entries.iter().map(|(hash, _)| *hash).collect(),
        unfinished: false,
    })
}

/// The whole records of the log at `path`, oldest first.
fn read_records(path: &Path) -> Result<Vec<(B256, ExecutedFields)>, ExecutedFieldsError> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .map_err(|source| ExecutedFieldsError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(bytes
        .get(FILE_HEADER_LEN..)
        .unwrap_or_default()
        .chunks(RECORD_LEN)
        .filter_map(decode_record)
        .collect())
}

/// The executed-fields registry: the last [`KEEP`] results in memory and,
/// with a sidecar, every result durably. Pinned blocks are kept in both
/// whatever their age, and so are the last [`HELD`] heads and the last
/// [`HELD`] committed blocks: while no block commits, every executed sibling files a result, and
/// the head's own must outlast them all (without it no child can be checked,
/// and a restart refuses).
#[derive(Debug, Default)]
pub struct ExecutedFieldsRegistry {
    /// Each result with its number in the order of filing.
    by_hash: HashMap<B256, (u64, ExecutedFields)>,
    /// The number of the next result.
    next: u64,
    /// The blocks in memory neither pinned nor held, by filing number: the
    /// eviction order, which a block released from its hold rejoins at its
    /// own place.
    order: BTreeMap<u64, B256>,
    /// Blocks never evicted nor compacted away (genesis, a CP1 pivot): a
    /// handful, so a vector.
    pinned: Vec<B256>,
    /// The last [`HELD`] applied heads, oldest first.
    heads: VecDeque<B256>,
    /// The last [`HELD`] committed blocks, oldest first. One may be named
    /// here before its result is filed. Apart from the heads: blocks commit
    /// without execution, and while it stalls they must not push the head out.
    commits: VecDeque<B256>,
    /// The locked block: a parent of the next block though it is neither
    /// committed nor the applied head. Apart from the heads for the same
    /// reason as the commits.
    lock: Option<B256>,
    sidecar: Option<Sidecar>,
}

/// Makes `hash` the newest of `held`; returns the block this pushes out.
fn push_held(held: &mut VecDeque<B256>, hash: B256) -> Option<B256> {
    held.retain(|known| *known != hash);
    held.push_back(hash);
    (held.len() > HELD).then(|| held.pop_front()).flatten()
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
            registry.sidecar = Some(write_log(path, genesis_hash, &[])?);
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
        let mut records = 0;
        let mut known = HashSet::new();
        let mut good = FILE_HEADER_LEN;
        for record in bytes[FILE_HEADER_LEN..].chunks(RECORD_LEN) {
            let Some((hash, fields)) = decode_record(record) else {
                break;
            };
            registry.insert_in_memory(hash, fields);
            known.insert(hash);
            records += 1;
            good += RECORD_LEN;
        }
        let mut file = OpenOptions::new().write(true).open(path).map_err(io)?;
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
        file.seek(SeekFrom::End(0)).map_err(io)?;
        registry.sidecar = Some(Sidecar {
            path: path.to_path_buf(),
            file,
            genesis_hash,
            records,
            known,
            unfinished: false,
        });
        Ok(registry)
    }

    /// Exempts block `hash` from eviction and compaction.
    fn pin(&mut self, hash: B256) {
        if !self.pinned.contains(&hash) {
            self.pinned.push(hash);
            self.reorder(hash);
        }
    }

    /// Whether neither eviction nor compaction may take block `hash`.
    fn is_kept(&self, hash: &B256) -> bool {
        self.is_pinned(hash) || self.is_held(hash)
    }

    /// Puts block `hash` into the eviction order or takes it out, as it is
    /// kept or not.
    fn reorder(&mut self, hash: B256) {
        let Some((number, _)) = self.by_hash.get(&hash) else {
            return;
        };
        if self.is_kept(&hash) {
            self.order.remove(number);
        } else {
            self.order.insert(*number, hash);
        }
    }

    /// Holds the result of `hash`, a committed block, against eviction and
    /// compaction until [`HELD`] newer ones have committed.
    pub fn hold_commit(&mut self, hash: B256) {
        let released = push_held(&mut self.commits, hash);
        self.held_changed(hash, released);
    }

    /// Holds the result of `hash`, an applied head, against eviction and
    /// compaction until [`HELD`] newer heads were applied.
    pub fn hold_head(&mut self, hash: B256) {
        let released = push_held(&mut self.heads, hash);
        self.held_changed(hash, released);
    }

    /// Holds the result of `hash`, the locked block, against eviction and
    /// compaction until the lock moves, read back from the log if need be. The
    /// block it moved from becomes the newest in the eviction order: the new
    /// one is its descendant, and may not have been checked against it yet.
    pub fn hold_lock_from_log(
        &mut self,
        hash: B256,
    ) -> Result<Option<ExecutedFields>, ExecutedFieldsError> {
        let released = self.lock.replace(hash).filter(|old| *old != hash);
        if let Some(released) = &released {
            self.renew(released);
        }
        self.held_changed(hash, released);
        self.load_from_log(hash)
    }

    fn held_changed(&mut self, hash: B256, released: Option<B256>) {
        self.reorder(hash);
        if let Some(released) = released {
            self.reorder(released);
        }
        self.evict();
    }

    /// [`Self::hold_head`], with the result read back from the log when memory no
    /// longer has it: the log goes further back than [`KEEP`].
    pub fn hold_head_from_log(
        &mut self,
        hash: B256,
    ) -> Result<Option<ExecutedFields>, ExecutedFieldsError> {
        self.hold_head(hash);
        self.load_from_log(hash)
    }

    /// The result of `hash`, read back into memory from the log if need be.
    fn load_from_log(&mut self, hash: B256) -> Result<Option<ExecutedFields>, ExecutedFieldsError> {
        if !self.by_hash.contains_key(&hash)
            && let Some(sidecar) = &self.sidecar
            && sidecar.known.contains(&hash)
            && let Some(fields) = read_records(&sidecar.path)?
                .into_iter()
                .rev()
                .find_map(|(known, fields)| (known == hash).then_some(fields))
        {
            self.insert_in_memory(hash, fields);
        }
        Ok(self.get(&hash))
    }

    /// Whether block `hash` is held.
    pub fn is_held(&self, hash: &B256) -> bool {
        self.heads.contains(hash) || self.commits.contains(hash) || self.lock == Some(*hash)
    }

    /// Whether block `hash` is pinned.
    pub fn is_pinned(&self, hash: &B256) -> bool {
        self.pinned.contains(hash)
    }

    fn insert_in_memory(&mut self, hash: B256, fields: ExecutedFields) {
        let number = match self.by_hash.get(&hash) {
            Some((number, _)) => *number,
            None => {
                self.next += 1;
                self.next
            }
        };
        self.by_hash.insert(hash, (number, fields));
        self.reorder(hash);
        self.evict();
    }

    fn evict(&mut self) {
        while self.order.len() > KEEP {
            if let Some((_, old)) = self.order.pop_first() {
                self.by_hash.remove(&old);
            }
        }
    }

    /// Files `fields` as the result of block `hash`; with a sidecar the
    /// record is on disk when this returns. Filing the same result again is
    /// a no-op; a different one is refused and the first is kept.
    pub fn insert(&mut self, hash: B256, fields: ExecutedFields) -> Result<(), ExecutedFieldsError> {
        if let Some((_, known)) = self.by_hash.get(&hash) {
            return match known.first_difference(&fields) {
                None => Ok(()),
                Some(field) => Err(ExecutedFieldsError::Conflict { hash, field }),
            };
        }
        if let Some(sidecar) = &mut self.sidecar {
            sidecar.append(&hash, &fields)?;
        }
        self.insert_in_memory(hash, fields);
        self.compact_if_due()
    }

    fn compact_if_due(&mut self) -> Result<(), ExecutedFieldsError> {
        let Some(sidecar) = &self.sidecar else {
            return Ok(());
        };
        if sidecar.records < COMPACT_AT {
            return Ok(());
        }
        let (path, genesis_hash) = (sidecar.path.clone(), sidecar.genesis_hash);
        // From the log, in order: the memory holds less, and a block held
        // since its commit may have left it before.
        let (kept, tail): (Vec<_>, Vec<_>) = read_records(&path)?
            .into_iter()
            .partition(|(hash, _)| self.is_kept(hash));
        // The pinned and the held blocks first, each once, then the newest of
        // the other records, last those in memory in their order there: a
        // restart loads them again. A result the file has lost is written
        // from memory.
        let mut seen = HashSet::new();
        let mut keep: Vec<_> = kept
            .into_iter()
            .rev() // of two records the later one, as a look-up takes it
            .filter(|(hash, _)| seen.insert(*hash))
            .collect();
        keep.reverse();
        for hash in self
            .pinned
            .iter()
            .chain(&self.heads)
            .chain(&self.commits)
            .chain(&self.lock)
        {
            if let Some(fields) = self.get(hash)
                && seen.insert(*hash)
            {
                keep.push((*hash, fields));
            }
        }
        let memory: Vec<_> = self
            .order
            .values()
            .filter_map(|hash| Some((*hash, self.get(hash)?)))
            .collect();
        let tail: Vec<_> = tail
            .into_iter()
            .filter(|(hash, _)| !self.contains(hash))
            .collect();
        let older = KEEP_DURABLE - memory.len();
        keep.extend_from_slice(&tail[tail.len().saturating_sub(older)..]);
        keep.extend_from_slice(&memory);
        self.sidecar = Some(write_log(&path, genesis_hash, &keep)?);
        Ok(())
    }

    /// The result of block `hash`, needed as a parent's: to build or to check
    /// a child. It becomes the newest in the eviction order, so a block whose
    /// children keep coming (the locked one, while no view gets a quorum)
    /// outlasts them, though it is neither committed nor the applied head.
    pub fn get_as_parent(&mut self, hash: &B256) -> Option<ExecutedFields> {
        self.renew(hash);
        self.get(hash)
    }

    /// Makes block `hash` the newest in the eviction order. A kept block is
    /// not in that order; it takes the new number for when it is released.
    fn renew(&mut self, hash: &B256) {
        if let Some((number, _)) = self.by_hash.get_mut(hash) {
            self.next += 1;
            let old = std::mem::replace(number, self.next);
            if self.order.remove(&old).is_some() {
                self.order.insert(self.next, *hash);
            }
        }
    }

    /// The result filed for block `hash`.
    pub fn get(&self, hash: &B256) -> Option<ExecutedFields> {
        self.by_hash.get(hash).map(|(_, fields)| *fields)
    }

    /// Whether a result is filed for block `hash`.
    pub fn contains(&self, hash: &B256) -> bool {
        self.by_hash.contains_key(hash)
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
        let mut earlier: Vec<_> = registry
            .by_hash
            .iter()
            .map(|(hash, (number, fields))| (*number, *hash, *fields))
            .collect();
        earlier.sort_unstable_by_key(|(number, ..)| *number);
        let heads = std::mem::take(&mut registry.heads);
        let commits = std::mem::take(&mut registry.commits);
        let lock = registry.lock.take();
        *registry = opened;
        for hash in commits {
            registry.hold_commit(hash);
            registry.load_from_log(hash)?;
        }
        for hash in heads {
            registry.hold_head_from_log(hash)?;
        }
        if let Some(hash) = lock {
            registry.hold_lock_from_log(hash)?;
        }
        for (_, hash, fields) in earlier {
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

/// The result filed for block `hash` in the process registry.
pub fn executed_fields(hash: &B256) -> Option<ExecutedFields> {
    with_registry(|registry| registry.get(hash))
}

/// The result of block `hash` as the parent of a block to build or to check
/// (see [`ExecutedFieldsRegistry::get_as_parent`]).
pub fn parent_executed_fields(hash: &B256) -> Option<ExecutedFields> {
    with_registry(|registry| registry.get_as_parent(hash))
}

/// Holds the result of a committed block in the process registry (see
/// [`ExecutedFieldsRegistry::hold_commit`]); the block may not be executed yet.
pub fn hold_executed_fields(hash: B256) {
    with_registry(|registry| registry.hold_commit(hash));
}

/// Whether the process registry holds block `hash`: for the callers' tests.
#[doc(hidden)]
pub fn executed_fields_held(hash: &B256) -> bool {
    with_registry(|registry| registry.is_held(hash))
}

/// Holds the result of an applied head in the process registry, read back
/// from the log if need be, and returns it.
pub fn hold_head_result(hash: B256) -> Option<ExecutedFields> {
    found_in_log(hash, with_registry(|registry| registry.hold_head_from_log(hash)))
}

/// Holds the result of the locked block in the process registry (see
/// [`ExecutedFieldsRegistry::hold_lock_from_log`]) and returns it, if this
/// node has executed the block.
pub fn hold_lock_result(hash: B256) -> Option<ExecutedFields> {
    found_in_log(hash, with_registry(|registry| registry.hold_lock_from_log(hash)))
}

fn found_in_log(
    hash: B256,
    found: Result<Option<ExecutedFields>, ExecutedFieldsError>,
) -> Option<ExecutedFields> {
    FILED.notify_all();
    found.unwrap_or_else(|error| {
        tracing::error!(target: "n42::executed_fields", %hash, %error, "could not look for the block's result in the log");
        None
    })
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
/// when the log is installed. The whole log is searched, not only the
/// records a start loads, and the result found is held.
pub fn require_head_result(number: u64, hash: B256) -> Result<ExecutedFields, RestartError> {
    hold_head_result(hash).ok_or(RestartError::HeadResultMissing { number, hash })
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
        assert!(!registry.contains(&hash(9)));
        assert!(registry.contains(&hash(10)));
        assert!(registry.contains(&hash(KEEP as u64 + 9)));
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
        assert!(!registry.contains(&hash(44)));
        assert!(registry.contains(&hash(45)));
        // Without the pin the pivot is evicted on open: the old behaviour.
        let unpinned = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(unpinned.get(&pivot), None);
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
        for n in 1..=(COMPACT_AT as u64 + 100) {
            registry.insert(hash(n), fields(n as u8)).unwrap();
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
        for n in (COMPACT_AT as u64 + 101)..=(3 * COMPACT_AT as u64) {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        let records = registry.durable_records().unwrap();
        assert!(records < COMPACT_AT);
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

    /// Ruling 54: siblings executed while nothing commits push out neither
    /// the head's result nor, after a compaction, its record.
    #[test]
    fn the_heads_result_outlasts_its_executed_children() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let (head, committed) = (hash(0x5401), hash(0x5402));
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        registry.insert(head, fields(0x54)).unwrap();
        registry.hold_head(head);
        // Committed before it is executed here.
        registry.hold_commit(committed);
        registry.insert(committed, fields(0x55)).unwrap();
        for n in 1..=(COMPACT_AT as u64 + KEEP as u64) {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        assert!(
            registry.durable_records().unwrap() < COMPACT_AT,
            "compacted"
        );
        assert_eq!(registry.get(&head), Some(fields(0x54)));
        assert_eq!(registry.get(&committed), Some(fields(0x55)));
        assert_eq!(registry.len(), KEEP + 2);
        drop(registry);

        // The restart loads the newest records only, and finds the head's.
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.get(&head), None);
        assert_eq!(registry.hold_head_from_log(head).unwrap(), Some(fields(0x54)));
        assert_eq!(registry.hold_head_from_log(hash(0x5403)).unwrap(), None);
        for n in 1..=(KEEP as u64 + 1) {
            registry
                .insert(hash(0x10_0000 + n), fields(n as u8))
                .unwrap();
        }
        assert_eq!(registry.get(&head), Some(fields(0x54)));
    }

    #[test]
    fn released_blocks_leave_in_the_order_they_were_filed() {
        let mut registry = ExecutedFieldsRegistry::new();
        let filed = 2_000;
        for n in 1..=filed {
            registry.insert(hash(n), fields(n as u8)).unwrap();
            registry.hold_commit(hash(n));
            registry.hold_head(hash(n));
            registry.hold_head(hash(n));
        }
        // The held blocks and the KEEP filed before them, nothing older.
        let oldest = filed - (KEEP + HELD) as u64 + 1;
        assert!((oldest..=filed).all(|n| registry.contains(&hash(n))));
        assert_eq!(registry.len(), KEEP + HELD);
        assert!(registry.is_held(&hash(filed - HELD as u64 + 1)));
        assert!(!registry.is_held(&hash(filed - HELD as u64)));
        // Released as a commit, still held as a head.
        for n in 1..=(HELD + KEEP + 1) as u64 {
            registry.insert(hash(0x10_0000 + n), fields(n as u8)).unwrap();
            registry.hold_commit(hash(0x10_0000 + n));
        }
        assert!(registry.contains(&hash(filed)));
    }

    /// The locked block is neither committed nor the applied head, and while
    /// no view gets a quorum every proposal is another child of it.
    #[test]
    fn a_parent_in_use_outlasts_its_children() {
        let mut registry = ExecutedFieldsRegistry::new();
        let (locked, unused) = (hash(0x5405), hash(0x5406));
        registry.insert(locked, fields(0x54)).unwrap();
        registry.insert(unused, fields(0x55)).unwrap();
        for n in 1..=(3 * KEEP as u64) {
            assert_eq!(registry.get_as_parent(&locked), Some(fields(0x54)));
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        assert!(!registry.contains(&unused));
        assert_eq!(registry.len(), KEEP);
        assert_eq!(registry.get_as_parent(&unused), None);
    }

    /// The use of a parent is known in memory only. The log keeps its result
    /// through a compaction, and a start finds it by its hash.
    #[test]
    fn a_parent_in_use_is_in_the_log_after_a_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        let locked = hash(0x5405);
        registry.insert(locked, fields(0x54)).unwrap();
        for n in 1..COMPACT_AT as u64 {
            registry.get_as_parent(&locked).unwrap();
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        assert_eq!(registry.durable_records(), Some(KEEP_DURABLE));
        for n in 1..=(KEEP as u64) {
            registry.get_as_parent(&locked).unwrap();
            registry.insert(hash(0x10_0000 + n), fields(n as u8)).unwrap();
        }
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert!(!registry.contains(&locked));
        assert_eq!(registry.hold_head_from_log(locked).unwrap(), Some(fields(0x54)));
    }

    /// A pinned or held result the file has lost (a damaged record) is
    /// written again from memory by the next compaction.
    #[test]
    fn a_compaction_restores_kept_records_the_file_has_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        let head = hash(0x5407);
        registry.insert(GENESIS, fields(1)).unwrap();
        registry.insert(head, fields(0x54)).unwrap();
        registry.hold_head(head);
        let mut bytes = std::fs::read(&path).unwrap();
        for record in 0..2 {
            bytes[FILE_HEADER_LEN + record * RECORD_LEN + 40] ^= 1;
        }
        OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut file| file.write_all(&bytes))
            .unwrap();
        for n in 1..=(COMPACT_AT as u64) {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.get(&GENESIS), Some(fields(1)));
        assert_eq!(registry.hold_head_from_log(head).unwrap(), Some(fields(0x54)));
    }

    /// An append that fails leaves whole records only, and the next one can
    /// be read back.
    #[test]
    fn an_append_after_a_failed_one_is_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        registry.insert(hash(1), fields(1)).unwrap();
        // A file opened for reading refuses the write.
        let writable = std::mem::replace(
            &mut registry.sidecar.as_mut().unwrap().file,
            File::open(&path).unwrap(),
        );
        assert!(registry.insert(hash(2), fields(2)).is_err());
        assert!(!registry.contains(&hash(2)));
        // What a full disk leaves behind.
        let sidecar = registry.sidecar.as_mut().unwrap();
        sidecar.file = writable;
        sidecar.file.write_all(&[7; RECORD_LEN / 2]).unwrap();
        registry.insert(hash(2), fields(2)).unwrap();
        drop(registry);
        let registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.get(&hash(1)), Some(fields(1)));
        assert_eq!(registry.get(&hash(2)), Some(fields(2)));
    }

    /// Blocks commit by their certificates while execution stalls: none of
    /// them may cost the member the result of the head it stands on.
    #[test]
    fn commits_without_execution_do_not_push_the_head_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        let head = 400;
        for n in 1..=head {
            registry.insert(hash(n), fields(n as u8)).unwrap();
            registry.hold_commit(hash(n));
            registry.hold_head(hash(n));
        }
        for n in 1..=(4 * HELD as u64) {
            registry.hold_commit(hash(0x10_0000 + n));
        }
        // Siblings above the head besides, up to a compaction.
        for n in 1..=(COMPACT_AT as u64) {
            registry.insert(hash(0x20_0000 + n), fields(n as u8)).unwrap();
        }
        assert_eq!(registry.get(&hash(head)), Some(fields(head as u8)));
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(
            registry.hold_head_from_log(hash(head)).unwrap(),
            Some(fields(head as u8))
        );
    }

    /// The quorum is back while this node's execution stands still: blocks are
    /// locked and committed, and none becomes the applied head.
    #[test]
    fn locks_without_execution_do_not_push_the_head_out() {
        let mut registry = ExecutedFieldsRegistry::new();
        let head = hash(1);
        registry.insert(head, fields(1)).unwrap();
        registry.hold_head(head);
        for n in 1..=(KEEP as u64 + 1) {
            registry.insert(hash(0x1000 + n), fields(n as u8)).unwrap();
        }
        for n in 1..=(2 * HELD as u64) {
            registry.hold_lock_from_log(hash(0x2000 + n)).unwrap();
            registry.hold_commit(hash(0x2000 + n));
        }
        assert_eq!(registry.get_as_parent(&head), Some(fields(1)));
    }

    /// No view gets a quorum and children of the locked block keep coming; then
    /// one of them is locked before this node has checked it against its
    /// parent, whose result it still needs.
    #[test]
    fn the_block_a_lock_moved_from_is_still_there_for_the_new_one() {
        for used_as_parent in [true, false] {
            let mut registry = ExecutedFieldsRegistry::new();
            let old = hash(1);
            registry.insert(old, fields(1)).unwrap();
            registry.hold_lock_from_log(old).unwrap();
            for n in 1..=(2 * KEEP as u64) {
                if used_as_parent {
                    assert_eq!(registry.get_as_parent(&old), Some(fields(1)));
                }
                registry.insert(hash(0x1000 + n), fields(n as u8)).unwrap();
            }
            assert_eq!(registry.hold_lock_from_log(hash(0x9999)).unwrap(), None);
            assert_eq!(registry.get_as_parent(&old), Some(fields(1)));
            for n in 1..=(KEEP as u64) {
                registry.insert(hash(0x5000 + n), fields(n as u8)).unwrap();
            }
            assert!(!registry.contains(&old), "it is held no longer");
        }
    }

    /// The locked block's result is read back from the log, stays while its
    /// children are executed, and goes once the lock has moved on.
    #[test]
    fn a_lock_holds_its_result_until_it_moves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        let locked = hash(1);
        registry.insert(locked, fields(1)).unwrap();
        for n in 1..=(KEEP as u64) {
            registry.insert(hash(0x1000 + n), fields(n as u8)).unwrap();
        }
        assert!(!registry.contains(&locked), "in the log only");
        assert_eq!(
            registry.hold_lock_from_log(locked).unwrap(),
            Some(fields(1))
        );
        for n in 1..=(COMPACT_AT as u64) {
            registry.insert(hash(0x2000 + n), fields(n as u8)).unwrap();
        }
        assert_eq!(registry.get(&locked), Some(fields(1)));
        drop(registry);
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(
            registry.hold_lock_from_log(locked).unwrap(),
            Some(fields(1)),
            "the compaction kept it"
        );
        assert_eq!(registry.hold_lock_from_log(hash(0x9999)).unwrap(), None);
        assert!(!registry.is_held(&locked));
    }

    /// A block executed long before it commits is in the log only by then.
    #[test]
    fn a_compaction_keeps_a_held_record_that_left_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        let block = hash(0x5404);
        registry.insert(block, fields(0x54)).unwrap();
        for n in 1..=(KEEP as u64) {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        assert!(!registry.contains(&block));
        registry.hold_commit(block);
        for n in 1..=(COMPACT_AT as u64) {
            registry.insert(hash(0x1000 + n), fields(n as u8)).unwrap();
        }
        assert!(registry.durable_records().unwrap() < COMPACT_AT, "compacted");
        assert_eq!(registry.hold_head_from_log(block).unwrap(), Some(fields(0x54)));
    }

    #[test]
    fn the_log_is_compacted_to_its_newest_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executed_fields.log");
        let mut registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        for n in 0..COMPACT_AT as u64 {
            registry.insert(hash(n), fields(n as u8)).unwrap();
        }
        assert_eq!(registry.durable_records(), Some(KEEP_DURABLE));
        registry.insert(hash(COMPACT_AT as u64), fields(7)).unwrap();
        drop(registry);
        let registry = ExecutedFieldsRegistry::open(&path, GENESIS).unwrap();
        assert_eq!(registry.durable_records(), Some(KEEP_DURABLE + 1));
        assert_eq!(registry.get(&hash(COMPACT_AT as u64)), Some(fields(7)));
        assert_eq!(registry.get(&hash(COMPACT_AT as u64 - 1)), Some(fields((COMPACT_AT - 1) as u8)));
        assert!(!dir.path().join("executed_fields.log.tmp").exists());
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
