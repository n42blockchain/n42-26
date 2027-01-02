//! Branch-safe, correctness-first QMDB state-root tracking for Gov5 Engine imports.
//!
//! The store keeps one split QMDB commitment ([`QmdbLeafTree`]: sealed twigs as leaf root plus
//! bits, the open twig in full, the live entries by key) and moves it along the block graph
//! in place. An ephemeral candidate applies its operations under an undo record and reverts;
//! an owned builder delta may retain one bounded prepared calculation until exact admission
//! or the next tree move. A committed block leaves the tree at itself and keeps its undo
//! record so the tree can walk back to a sibling's parent. Normal tip extensions do not clone
//! the full tree; cold branches reload an authenticated base before replay.
//! Per-block operation deltas are retained (and appended to a checksummed WAL) so every
//! retained block can be reached again from the authenticated base, and the tree itself is
//! written out in leaf form as a new base every `N42_QMDB_REBASE_BLOCKS` commits.

use alloy_primitives::B256;
use alloy_rpc_types_engine::ExecutionData;
use n42_twig_core::qmdb_compat::{
    BlockUndo, QmdbCompatTree, QmdbOperation, QmdbOperationError, QmdbProof, QmdbSnapshot,
    QmdbSnapshotError, QmdbUndoError,
};
use n42_twig_core::qmdb_leaf_tree::{
    QmdbLeafFormHeader, QmdbLeafFormIoError, QmdbLeafTree, QmdbLeafTreeError,
};
use n42_tx_types::{N42Primitives, Receipt};
use reth_engine_tree::tree::state_root_strategy::{
    LazyHashedPostState, PreparedStateRootJob, StateRootJob, StateRootJobContext,
    StateRootJobOutcome, StateRootStrategy,
};
use reth_engine_tree::tree::{BasicEngineValidator, TreeConfig};
use reth_evm::{ConfigureEngineEvm, ConfigureEvm};
use reth_node_api::FullNodeComponents;
use reth_node_builder::rpc::{BasicEngineValidatorBuilder, EngineValidatorBuilder};
use reth_primitives_traits::RecoveredBlock;
use reth_provider::{BlockExecutionOutput, ProviderError, ProviderResult};
use reth_storage_overlay::OverlayManager;
use reth_trie::updates::TrieUpdates;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use crate::{
    engine_validator::{N42EngineValidator, N42EngineValidatorBuilder},
    node::N42Node,
    qmdb_read_view::QmdbReadView,
    qmdb_state::gov5_qmdb_operations_with_restored,
};

/// Maximum ancestry replay accepted by the bounded interoperability strategy.
///
/// The production Gov5 bridge retains an authenticated lineage from its
/// bootstrap checkpoint. The previous participant default (65,536, duplicated
/// in the CLI) made a healthy node deterministically fail at block 65,538.
/// Keep one shared default with enough runway for qualification and production
/// replacement windows. Operators can still set a smaller explicit bound for
/// fail-closed testing or a larger audited bound for longer archive horizons.
pub const DEFAULT_QMDB_REPLAY_DEPTH: usize = 1_048_576;

/// Upper bound on hot undo records. The byte budget and retained leaf heaps
/// can shorten this window; older branches rebuild from the authenticated base.
const RETAINED_UNDO_RECORDS: usize = 8_192;
const RETAINED_UNDO_BYTES: usize = 256 * 1024 * 1024;
const RESIDENT_OPERATION_BYTES: usize = 128 * 1024 * 1024;
const PREPARED_CANDIDATE_BYTES: usize = 64 * 1024 * 1024;

/// The largest prepared candidate kept for the import. `N42_QMDB_PREPARED_MB`
/// raises it for bench blocks of more than ~200,000 accounts (common line G);
/// it is read only beside `N42_BENCH_UNSAFE=1` and never lowers the default.
fn prepared_candidate_bytes() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| prepared_candidate_bytes_from(|name| std::env::var(name).ok()))
}

fn prepared_candidate_bytes_from(var: impl Fn(&str) -> Option<String>) -> usize {
    if var("N42_BENCH_UNSAFE").as_deref() != Some("1") {
        return PREPARED_CANDIDATE_BYTES;
    }
    var("N42_QMDB_PREPARED_MB")
        .and_then(|mb| mb.parse::<usize>().ok())
        .and_then(|mb| mb.checked_mul(1024 * 1024))
        .map_or(PREPARED_CANDIDATE_BYTES, |bytes| {
            bytes.max(PREPARED_CANDIDATE_BYTES)
        })
}

/// Committed blocks between two background rewrites of the base file.
pub const DEFAULT_QMDB_REBASE_BLOCKS: u64 = 20_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredQmdbBlock {
    parent_hash: B256,
    root: B256,
    operations: Vec<QmdbOperation>,
}

/// A locator into the immutable, durable WAL prefix. Future WAL compaction
/// must replace these locators before removing or rewriting that prefix.
#[derive(Debug, Clone)]
struct QmdbWalLocation {
    path: Arc<PathBuf>,
    offset: u64,
    payload_len: u32,
    checksum: [u8; 32],
}

#[derive(Debug, Clone)]
struct IndexedQmdbBlock {
    parent_hash: B256,
    root: B256,
    operations: Option<Vec<QmdbOperation>>,
    wal: Option<QmdbWalLocation>,
}

impl IndexedQmdbBlock {
    fn resident(block: StoredQmdbBlock) -> Self {
        Self {
            parent_hash: block.parent_hash,
            root: block.root,
            operations: Some(block.operations),
            wal: None,
        }
    }

    fn resident_bytes(&self) -> usize {
        self.operations.as_ref().map_or(0, |ops| {
            ops.capacity() * std::mem::size_of::<QmdbOperation>()
                + ops
                    .iter()
                    .filter_map(|op| op.value.as_ref())
                    .map(Vec::capacity)
                    .sum::<usize>()
        })
    }

    fn operations(
        &self,
        hash: B256,
    ) -> Result<std::borrow::Cow<'_, [QmdbOperation]>, Gov5QmdbStateRootError> {
        if let Some(operations) = &self.operations {
            return Ok(std::borrow::Cow::Borrowed(operations));
        }
        use std::io::{Read, Seek, SeekFrom};
        let source = self.wal.as_ref().ok_or_else(|| {
            Gov5QmdbStateRootError::Persistence("QMDB operations have no backing record".into())
        })?;
        let read = || -> Result<StoredQmdbBlock, Gov5QmdbStateRootError> {
            let mut file = std::fs::File::open(source.path.as_ref())
                .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
            file.seek(SeekFrom::Start(source.offset))
                .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
            let mut length = [0; 4];
            file.read_exact(&mut length)
                .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
            if u32::from_le_bytes(length) != source.payload_len
                || source.payload_len as usize > QMDB_WAL_MAX_RECORD_BYTES
            {
                return Err(Gov5QmdbStateRootError::Persistence(
                    "QMDB cold record length changed".into(),
                ));
            }
            let mut payload = vec![0; source.payload_len as usize];
            let mut checksum = [0; 32];
            file.read_exact(&mut payload)
                .and_then(|()| file.read_exact(&mut checksum))
                .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
            if checksum != source.checksum || blake3::hash(&payload).as_bytes() != &source.checksum
            {
                return Err(Gov5QmdbStateRootError::Persistence(
                    "QMDB cold record checksum changed".into(),
                ));
            }
            let record: PersistedQmdbWalRecord = bincode::deserialize(&payload)
                .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
            if record.block_hash != hash
                || record.block.parent_hash != self.parent_hash
                || record.block.root != self.root
            {
                return Err(Gov5QmdbStateRootError::Persistence(
                    "QMDB cold record identity changed".into(),
                ));
            }
            Ok(record.block)
        };
        let started = std::time::Instant::now();
        let result = read();
        metrics::histogram!("n42_qmdb_cold_operations_read_ms")
            .record(started.elapsed().as_secs_f64() * 1000.0);
        metrics::counter!("n42_qmdb_cold_operations_reads_total", "outcome" => if result.is_ok() { "ok" } else { "error" }).increment(1);
        result.map(|block| std::borrow::Cow::Owned(block.operations))
    }

    fn materialize(&self, hash: B256) -> Result<StoredQmdbBlock, Gov5QmdbStateRootError> {
        Ok(StoredQmdbBlock {
            parent_hash: self.parent_hash,
            root: self.root,
            operations: self.operations(hash)?.into_owned(),
        })
    }
}

/// Execution bundles can enumerate the same mutations in different orders.
/// Compare their complete contents without copying account/storage values or
/// changing the on-disk order of records written by older versions.
fn same_operations(left: &[QmdbOperation], right: &[QmdbOperation]) -> bool {
    if left == right {
        return true;
    }
    if left.len() != right.len() {
        return false;
    }
    let mut left: Vec<_> = left.iter().collect();
    let mut right: Vec<_> = right.iter().collect();
    left.sort_unstable_by_key(|operation| operation.key);
    right.sort_unstable_by_key(|operation| operation.key);
    left == right
}

/// One undo record on the tree's path: the block it reverts and the block
/// the tree stands at after reverting it.
struct AppliedUndo {
    block_hash: B256,
    parent_hash: B256,
    undo: BlockUndo,
    heap_bytes: usize,
}

/// An unpublished tree calculation, never an execution result or durable block.
/// `tree_at` still names its parent until the exact operations are admitted.
struct PreparedCandidate {
    parent_hash: B256,
    /// Names the parent, block environment and ordered transactions the
    /// operations were derived from, when the builder supplied it.
    binding: Option<B256>,
    root: B256,
    /// Shared with the thread of `ahead` only.
    operations: Arc<Vec<QmdbOperation>>,
    undo: BlockUndo,
    /// Parts of this candidate's commit made before it. They live and go
    /// with the candidate.
    ahead: Option<std::thread::JoinHandle<CommitParts>>,
}

/// Most [`CommitParts`] that exist at once in a store, those still being made
/// included: one for the held candidate, one in a commit that is ending.
const MAX_COMMIT_PARTS: usize = 2;

/// How long the read view of a commit made ahead waits for its parent's.
const PARENT_VIEW_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// The read view and the log record of a candidate, made before its block may
/// be committed ([`Gov5QmdbStateRootStore::prepare_commit_parts`]). Memory
/// only: nothing of them is in the store, its views or the log. The block's
/// hash isn't known yet; the commit writes it into both.
struct CommitParts {
    parent_hash: B256,
    /// The root the parent had when the parts were made.
    parent_root: B256,
    root: B256,
    /// `None` when the parent's view did not come in time.
    view: Option<QmdbReadView>,
    /// `None` when the record could not be made; the commit makes it then
    /// and reports why.
    frame: Option<OpenFrame>,
    _slot: PartsSlot,
}

/// One of a store's [`MAX_COMMIT_PARTS`], free again when dropped.
struct PartsSlot(Arc<AtomicUsize>);

impl PartsSlot {
    fn take(live: &Arc<AtomicUsize>) -> Option<Self> {
        live.fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
            (held < MAX_COMMIT_PARTS).then_some(held + 1)
        })
        .ok()
        .map(|_| Self(Arc::clone(live)))
    }
}

impl Drop for PartsSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A log record without its block's hash and its checksum.
struct OpenFrame(Vec<u8>);

impl OpenFrame {
    fn new(parent_hash: B256, root: B256, operations: &[QmdbOperation]) -> Option<Self> {
        let record = PersistedQmdbWalRecordRef {
            block_hash: B256::ZERO,
            block: StoredQmdbBlockRef {
                parent_hash,
                root,
                operations,
            },
        };
        let payload_len = usize::try_from(bincode::serialized_size(&record).ok()?).ok()?;
        if payload_len > QMDB_WAL_MAX_RECORD_BYTES {
            return None;
        }
        let mut bytes = Vec::with_capacity(4 + payload_len + QMDB_WAL_CHECKSUM_BYTES);
        bytes.extend_from_slice(&u32::try_from(payload_len).ok()?.to_le_bytes());
        bincode::serialize_into(&mut bytes, &record).ok()?;
        (bytes.len() == 4 + payload_len).then_some(Self(bytes))
    }

    /// The whole record of the block `block_hash`: the bytes
    /// [`Gov5QmdbStateRootStore::encode_wal_parts`] gives for it.
    fn close(self, block_hash: B256) -> Result<Vec<u8>, Gov5QmdbStateRootError> {
        let mut bytes = self.0;
        // The hash is the record's first field.
        let head = bincode::serialize(&block_hash)
            .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
        bytes[4..4 + head.len()].copy_from_slice(&head);
        let checksum = blake3::hash(&bytes[4..]);
        bytes.extend_from_slice(checksum.as_bytes());
        Ok(bytes)
    }
}

/// The log record a commit goes on with.
enum CommitFrame {
    Closed(Option<Vec<u8>>),
    /// Made ahead: the hash and the checksum come after the admission.
    Open(OpenFrame),
}

fn undo_heap_bytes(undo: &BlockUndo) -> usize {
    undo.entries.capacity() * std::mem::size_of::<n42_twig_core::qmdb_compat::UndoEntry>()
        + undo.appended_keys.capacity() * std::mem::size_of::<[u8; 32]>()
        + undo
            .entries
            .iter()
            .map(|entry| entry.value.capacity())
            .sum::<usize>()
}

/// Immutable starting point for rebuilding beyond the hot undo window.
/// Persistent stores keep it on disk, independently of the rolling base file.
enum QmdbReplayBase {
    Memory(Box<QmdbLeafTree>),
    File(PathBuf),
}

impl std::fmt::Debug for QmdbReplayBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory(tree) => f
                .debug_struct("MemoryBase")
                .field("live", &tree.len())
                .finish(),
            Self::File(path) => f.debug_tuple("FileBase").field(path).finish(),
        }
    }
}

// In-memory only: persistence goes through `PersistedQmdbBranchState` and the
// base file; the tree is a derived accelerator whose position is transient.
struct QmdbBranchState {
    blocks: HashMap<B256, IndexedQmdbBlock>,
    operations_bytes: usize,
    operations_budget: usize,
    operations_order: VecDeque<B256>,
    /// The one tree, moved in place along the graph.
    tree: QmdbLeafTree,
    /// The block the tree represents after undoing `prepared`, if present.
    /// It is always the base or a block in `blocks`.
    tree_at: B256,
    prepared: Option<PreparedCandidate>,
    /// Parent edges from the base to `tree_at`.
    tree_depth: usize,
    /// Undo records of the blocks applied to reach `tree_at`, oldest first.
    /// Popping the newest moves the tree to that block's parent.
    applied: VecDeque<AppliedUndo>,
    undo_heap_bytes: usize,
    undo_byte_budget: usize,
    /// A block whose delta is already in `blocks` but whose WAL frame is still
    /// being written and fsynced outside this lock. Commits are serialized, so
    /// at most one block is ever in flight, and it is always the newest tip.
    /// Archive readers treat it as absent until it is durable; speculative
    /// candidates may build on it, exactly as they could build on a block
    /// whose commit later fails.
    pending_durable: Option<B256>,
}

// Hand-written so the tree's contents never land in a log line; its identity
// and depth are the only parts worth seeing.
impl std::fmt::Debug for QmdbBranchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QmdbBranchState")
            .field("blocks", &self.blocks.len())
            .field("tree_at", &self.tree_at)
            .field("tree_depth", &self.tree_depth)
            .field("applied", &self.applied.len())
            .field("pending_durable", &self.pending_durable)
            .field("prepared", &self.prepared.is_some())
            .finish()
    }
}

/// The checkpoint file: the base's identity and every retained block. The
/// base tree itself lives next to it in leaf form (`<path>.base.qmdb`).
#[derive(Debug, Serialize, Deserialize)]
struct PersistedQmdbBranchState {
    version: u32,
    base_block_hash: B256,
    base_root: B256,
    blocks: HashMap<B256, StoredQmdbBlock>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedQmdbWalRecord {
    block_hash: B256,
    block: StoredQmdbBlock,
}

/// Borrowing twin of [`PersistedQmdbWalRecord`]: bincode encodes a reference
/// exactly like the owned value, so a commit can frame its WAL record without
/// cloning the operations it is about to move into `blocks`.
#[derive(Serialize)]
struct PersistedQmdbWalRecordRef<'a> {
    block_hash: B256,
    block: StoredQmdbBlockRef<'a>,
}

/// Borrowing twin of [`StoredQmdbBlock`], field for field.
#[derive(Serialize)]
struct StoredQmdbBlockRef<'a> {
    parent_hash: B256,
    root: B256,
    operations: &'a [QmdbOperation],
}

/// Whether a commit encodes its WAL frame beside the root computation (perf,
/// `N42_WAL_FRAME_OVERLAP=1`, default off).
#[cfg(not(test))]
fn frame_overlap_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_WAL_FRAME_OVERLAP").is_ok_and(|v| v == "1"))
}

/// Below this a frame is encoded faster than a thread starts.
#[cfg(not(test))]
const FRAME_OVERLAP_MIN_OPERATIONS: usize = 4_096;

/// Persistent WAL handle. Appends are serialized through their own mutex,
/// independent of `state`, so a block's write and fsync never block candidate
/// computation or archive reads.
#[derive(Debug)]
struct QmdbWalFile {
    file: std::fs::File,
    /// Length after the last fully written frame; a torn append is rolled
    /// back to it.
    len: u64,
    /// Set once a torn append could not be rolled back. `len` then no longer
    /// matches the file, so a later append would land behind garbage and a
    /// later rollback could cut into a durable frame; every further commit is
    /// refused instead, and the next open recovers the file from disk.
    poisoned: Option<String>,
}

/// Test-only WAL fault injection, applied to the next encode or append.
#[cfg(test)]
#[derive(Clone, Debug)]
enum WalFault {
    /// Refuse a frame before it can enter the WAL or block graph.
    FailEncode,
    /// Stall inside the append, outside the `state` lock.
    Delay(std::time::Duration),
    /// Let a speculative candidate run before the pending append fails.
    WaitThenFail(Arc<std::sync::Barrier>),
    /// Write half the frame, then fail as an I/O error would.
    FailWrite,
    /// Like `FailWrite`, but the rollback truncation fails as well, leaving
    /// the torn half-frame on disk.
    FailWriteAndRollback,
}

const QMDB_WAL_MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;
const QMDB_WAL_CHECKSUM_BYTES: usize = 32;
const PERSISTED_BRANCH_STATE_VERSION: u32 = 2;

/// What a leaf-form base file identifies itself as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QmdbBaseIdentity {
    pub chain_id: u64,
    pub genesis_hash: B256,
    pub block_number: u64,
}

/// Thread-safe QMDB candidate store rooted at one authenticated checkpoint.
#[derive(Debug)]
pub struct Gov5QmdbStateRootStore {
    base_block_hash: B256,
    base_root: B256,
    replay_base: QmdbReplayBase,
    /// Chain identity and base height, written into the base file's header.
    identity: QmdbBaseIdentity,
    max_replay_depth: usize,
    persistence_path: Option<PathBuf>,
    wal_read_path: Option<Arc<PathBuf>>,
    rebase_every: u64,
    commits_since_rebase: AtomicU64,
    rebase_in_flight: Arc<AtomicBool>,
    state: Mutex<QmdbBranchState>,
    /// Serializes commits end to end (tree work, insert, WAL append). WAL order
    /// then equals insertion order and a child can never be published while
    /// its parent's durability is still in flight.
    commit: Mutex<()>,
    wal: Mutex<Option<QmdbWalFile>>,
    /// Derived immutable execution views. Disabled until explicitly requested;
    /// pinned readers keep their version even after this cache evicts it.
    read_views: RwLock<Option<QmdbReadViewCache>>,
    #[cfg(test)]
    wal_fault: Mutex<Option<WalFault>>,
    #[cfg(test)]
    read_overlap: AtomicBool,
    #[cfg(test)]
    read_spawn_failure: AtomicBool,
    #[cfg(test)]
    frame_overlap: AtomicBool,
    /// [`CommitParts`] that exist now.
    commit_parts: Arc<AtomicUsize>,
    /// Whether a commit's displaced records are freed off its path
    /// (`N42_ROOT_EARLIER=1`, off by default).
    frees_apart: bool,
    /// The thread freeing the last commit's displaced records.
    freeing: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Read views [`Gov5QmdbStateRootStore::enable_read_views`] keeps whatever
/// the byte budget: the newest block, its parent and the two before, which a
/// build on an own block's output may read.
const MIN_READ_VIEWS: usize = 4;

#[derive(Debug)]
struct QmdbReadViewCache {
    capacity: usize,
    byte_budget: usize,
    /// Views kept even past the byte budget.
    min_views: usize,
    logical_bytes: usize,
    views: HashMap<B256, Arc<QmdbReadView>>,
    order: VecDeque<B256>,
}

/// Frees displaced read views off the calling thread: the last owner of a
/// view walks every node it does not share with a newer one, tens of
/// thousands for a full block.
fn release_read_views(views: Vec<Arc<QmdbReadView>>) {
    if !views.is_empty() {
        rayon::spawn(move || drop(views));
    }
}

impl QmdbReadViewCache {
    fn get(&mut self, hash: B256) -> Option<Arc<QmdbReadView>> {
        let view = self.views.get(&hash)?.clone();
        if self.order.back() != Some(&hash) {
            self.order.retain(|entry| *entry != hash);
            self.order.push_back(hash);
        }
        Some(view)
    }

    /// Adds `view` and returns the views it displaced. Freeing one walks
    /// every node only it still owns, so the caller releases them outside
    /// the cache lock, see [`release_read_views`].
    #[must_use]
    fn insert(&mut self, view: Arc<QmdbReadView>) -> Vec<Arc<QmdbReadView>> {
        let mut displaced = Vec::new();
        let hash = view.block_hash();
        self.logical_bytes += view.logical_bytes();
        if let Some(previous) = self.views.insert(hash, view) {
            self.logical_bytes -= previous.logical_bytes();
            displaced.push(previous);
        } else {
            self.order.push_back(hash);
        }
        // Keep the most recent views even when they exceed the budget:
        // dropping one would force a full reconstruction (hundreds of
        // milliseconds on a large state) for every execution provider that
        // reads it. A leader building on its own sealed block reads the block
        // before it, which is not the newest view; and consecutive views
        // share all but their changed nodes, which the logical bytes charge
        // once per view.
        while self.order.len() > 1
            && (self.order.len() > self.capacity
                || (self.order.len() > self.min_views && self.logical_bytes > self.byte_budget))
        {
            if let Some(hash) = self.order.pop_front()
                && let Some(view) = self.views.remove(&hash)
            {
                self.logical_bytes -= view.logical_bytes();
                displaced.push(view);
            }
        }
        metrics::gauge!("n42_qmdb_read_cache_views").set(self.views.len() as f64);
        metrics::gauge!("n42_qmdb_read_cache_logical_bytes").set(self.logical_bytes as f64);
        metrics::gauge!("n42_qmdb_read_cache_over_budget_bytes")
            .set(self.logical_bytes.saturating_sub(self.byte_budget) as f64);
        displaced
    }
}

/// See [`Gov5QmdbStateRootStore::memory_stats`]. The live tree costs about
/// 200 resident bytes per entry (`tests/memory_footprint.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QmdbMemoryStats {
    /// Live state entries in the leaf tree.
    pub live_entries: usize,
    /// Blocks indexed since the base, each ~200 bytes once its operations
    /// moved to the WAL.
    pub blocks: usize,
    /// Operations still resident (bounded by the resident budget).
    pub operations_bytes: usize,
    pub undo_records: usize,
    /// Undo heap (bounded by the retained-undo budget).
    pub undo_bytes: usize,
    pub read_views: usize,
    /// Logical bytes of the read views; shared nodes are counted per view.
    pub read_view_bytes: usize,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Gov5QmdbStateRootError {
    #[error("QMDB holds no prepared candidate for the requested execution")]
    NoBoundCandidate,
    #[error("QMDB base snapshot is invalid: {0}")]
    InvalidBaseSnapshot(#[from] QmdbSnapshotError),
    #[error("QMDB base leaf form is invalid: {0}")]
    InvalidBaseLeafForm(#[from] QmdbLeafTreeError),
    #[error("QMDB base root mismatch: rebuilt {got}, expected {expected}")]
    BaseRootMismatch { got: B256, expected: B256 },
    #[error("QMDB parent {0} is not descended from the configured base checkpoint")]
    MissingParent(B256),
    #[error("QMDB ancestry exceeds the configured replay depth {0}")]
    ReplayDepthExceeded(usize),
    #[error("QMDB stored branch root diverged for block {block_hash}: got {got}, stored {stored}")]
    StoredRootDivergence {
        block_hash: B256,
        got: B256,
        stored: B256,
    },
    #[error("QMDB block {block_hash} root mismatch: computed {got}, header {expected}")]
    RootMismatch {
        block_hash: B256,
        got: B256,
        expected: B256,
    },
    #[error("QMDB block {block_hash} conflicts with an already authenticated block identity")]
    ConflictingBlock { block_hash: B256 },
    #[error("QMDB block mutation is invalid: {0}")]
    InvalidOperations(#[from] QmdbOperationError),
    #[error("QMDB tree could not be reverted: {0}")]
    Undo(#[from] QmdbUndoError),
    #[error("QMDB state-root store lock is poisoned")]
    LockPoisoned,
    #[error("QMDB branch-state persistence failed: {0}")]
    Persistence(String),
    #[error("persisted QMDB branch state does not match the authenticated base")]
    PersistedBaseMismatch,
}

impl From<QmdbLeafFormIoError> for Gov5QmdbStateRootError {
    fn from(error: QmdbLeafFormIoError) -> Self {
        Self::Persistence(error.to_string())
    }
}

/// Where the leaf-form base file of a checkpoint lives.
pub fn base_file_path(checkpoint_path: &Path) -> PathBuf {
    let mut name = checkpoint_path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".base.qmdb");
    checkpoint_path.with_file_name(name)
}

/// Turns a positional snapshot into the split tree, checking its root.
fn leaf_tree_from_snapshot(
    snapshot: &QmdbSnapshot,
    expected_root: B256,
) -> Result<QmdbLeafTree, Gov5QmdbStateRootError> {
    let full = QmdbCompatTree::from_snapshot(snapshot)?;
    let rebuilt = B256::from(full.root());
    if rebuilt != expected_root {
        return Err(Gov5QmdbStateRootError::BaseRootMismatch {
            got: rebuilt,
            expected: expected_root,
        });
    }
    let mut tree = QmdbLeafTree::from_leaf_form(&full.leaf_form())?;
    let split = B256::from(tree.root());
    if split != expected_root {
        return Err(Gov5QmdbStateRootError::BaseRootMismatch {
            got: split,
            expected: expected_root,
        });
    }
    Ok(tree)
}

impl Gov5QmdbStateRootStore {
    /// Create a bounded branch store only after rebuilding and authenticating the supplied base.
    pub fn new(
        base_block_hash: B256,
        base_root: B256,
        base_snapshot: QmdbSnapshot,
    ) -> Result<Self, Gov5QmdbStateRootError> {
        Self::with_max_replay_depth(
            base_block_hash,
            base_root,
            base_snapshot,
            DEFAULT_QMDB_REPLAY_DEPTH,
        )
    }

    pub fn with_max_replay_depth(
        base_block_hash: B256,
        base_root: B256,
        base_snapshot: QmdbSnapshot,
        max_replay_depth: usize,
    ) -> Result<Self, Gov5QmdbStateRootError> {
        let tree = leaf_tree_from_snapshot(&base_snapshot, base_root)?;
        Self::from_leaf_tree(base_block_hash, base_root, tree, max_replay_depth)
    }

    /// A store around an already verified split tree standing at the base.
    pub fn from_leaf_tree(
        base_block_hash: B256,
        base_root: B256,
        tree: QmdbLeafTree,
        max_replay_depth: usize,
    ) -> Result<Self, Gov5QmdbStateRootError> {
        let replay_base = QmdbReplayBase::Memory(Box::new(tree.clone()));
        Self::from_leaf_tree_with_replay_base(
            base_block_hash,
            base_root,
            tree,
            max_replay_depth,
            replay_base,
        )
    }

    fn from_leaf_tree_with_replay_base(
        base_block_hash: B256,
        base_root: B256,
        mut tree: QmdbLeafTree,
        max_replay_depth: usize,
        replay_base: QmdbReplayBase,
    ) -> Result<Self, Gov5QmdbStateRootError> {
        let rebuilt = B256::from(tree.root());
        if rebuilt != base_root {
            return Err(Gov5QmdbStateRootError::BaseRootMismatch {
                got: rebuilt,
                expected: base_root,
            });
        }
        Ok(Self {
            base_block_hash,
            base_root,
            replay_base,
            identity: QmdbBaseIdentity {
                chain_id: 0,
                genesis_hash: B256::ZERO,
                block_number: 0,
            },
            max_replay_depth,
            persistence_path: None,
            wal_read_path: None,
            rebase_every: std::env::var("N42_QMDB_REBASE_BLOCKS")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_QMDB_REBASE_BLOCKS),
            commits_since_rebase: AtomicU64::new(0),
            rebase_in_flight: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(QmdbBranchState {
                blocks: HashMap::new(),
                operations_bytes: 0,
                operations_budget: RESIDENT_OPERATION_BYTES,
                operations_order: VecDeque::new(),
                tree,
                tree_at: base_block_hash,
                prepared: None,
                tree_depth: 0,
                applied: VecDeque::new(),
                undo_heap_bytes: 0,
                undo_byte_budget: RETAINED_UNDO_BYTES,
                pending_durable: None,
            }),
            commit: Mutex::new(()),
            wal: Mutex::new(None),
            read_views: RwLock::new(None),
            #[cfg(test)]
            wal_fault: Mutex::new(None),
            #[cfg(test)]
            read_overlap: AtomicBool::new(true),
            #[cfg(test)]
            read_spawn_failure: AtomicBool::new(false),
            #[cfg(test)]
            frame_overlap: AtomicBool::new(false),
            commit_parts: Arc::default(),
            frees_apart: crate::execute_ahead::root_earlier(),
            freeing: Mutex::new(None),
        })
    }

    /// Records the chain identity and base height written into base files.
    pub fn with_identity(mut self, identity: QmdbBaseIdentity) -> Self {
        self.identity = identity;
        self
    }

    pub const fn base_identity(&self) -> QmdbBaseIdentity {
        self.identity
    }

    pub fn wal_enabled(&self) -> bool {
        self.persistence_path.is_some()
    }

    /// Opens a crash-safe branch store. Existing state must be bound to the
    /// exact authenticated base and every retained block root is replayed
    /// before the store is accepted.
    pub fn persistent(
        base_block_hash: B256,
        base_root: B256,
        base_snapshot: QmdbSnapshot,
        max_replay_depth: usize,
        path: PathBuf,
    ) -> Result<Self, Gov5QmdbStateRootError> {
        let tree = leaf_tree_from_snapshot(&base_snapshot, base_root)?;
        Self::persistent_from_leaf_tree(base_block_hash, base_root, tree, max_replay_depth, path)
    }

    /// Like [`Self::persistent`], around a verified split tree at the base.
    pub fn persistent_from_leaf_tree(
        base_block_hash: B256,
        base_root: B256,
        mut tree: QmdbLeafTree,
        max_replay_depth: usize,
        path: PathBuf,
    ) -> Result<Self, Gov5QmdbStateRootError> {
        let rebuilt = B256::from(tree.root());
        if rebuilt != base_root {
            return Err(Gov5QmdbStateRootError::BaseRootMismatch {
                got: rebuilt,
                expected: base_root,
            });
        }
        // This derived replay anchor belongs to this open store's immutable
        // base. Background rebasing updates a different file. Recreate it from
        // the supplied authenticated tree on open, without another RAM copy.
        let mut anchor = path.as_os_str().to_os_string();
        anchor.push(".replay");
        let anchor = PathBuf::from(anchor);
        write_base_file(
            &anchor,
            &tree,
            QmdbBaseIdentity {
                chain_id: 0,
                genesis_hash: B256::ZERO,
                block_number: 0,
            },
            0,
            base_block_hash,
            base_root,
        )?;
        let mut store = Self::from_leaf_tree_with_replay_base(
            base_block_hash,
            base_root,
            tree,
            max_replay_depth,
            QmdbReplayBase::File(base_file_path(&anchor)),
        )?;
        store.persistence_path = Some(path.clone());
        store.wal_read_path = Some(Arc::new(wal_path(&path)));
        match std::fs::File::open(&path) {
            Ok(file) => {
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
                load_wal(&wal_path(&path), &mut blocks)?;
                // Earlier releases rolled the base file forward in place and left
                // the checkpoint on the old base. Such a base is still authentic
                // when the retained lineage reaches it with the same root.
                let same_base = persisted.base_block_hash == store.base_block_hash
                    && persisted.base_root == store.base_root;
                if !same_base
                    && !base_extends_retained_lineage(
                        &blocks,
                        store.base_block_hash,
                        store.base_root,
                        persisted.base_block_hash,
                    )
                {
                    return Err(Gov5QmdbStateRootError::PersistedBaseMismatch);
                }
                // The WAL is append-only, so a moved base keeps its own frame.
                if !same_base {
                    blocks.remove(&store.base_block_hash);
                }
                let mut state = store
                    .state
                    .lock()
                    .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
                state.blocks = blocks;
                validate_persisted_blocks(&store, &mut state)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                store.persist_checkpoint_locked(&HashMap::new())?;
            }
            Err(error) => {
                return Err(Gov5QmdbStateRootError::Persistence(error.to_string()));
            }
        }
        // Open once, after recovery has truncated any torn tail, and keep the
        // handle for the store's lifetime instead of re-opening per block.
        store.wal = Mutex::new(Some(open_wal_file(&wal_path(&path))?));
        store.index_legacy_checkpoint_operations()?;
        Ok(store)
    }

    /// Reads a leaf-form base file and its header, checking the root it
    /// claims. The caller binds the header's block to its chain.
    pub fn read_base_file(
        path: &Path,
    ) -> Result<(QmdbLeafTree, QmdbLeafFormHeader), Gov5QmdbStateRootError> {
        Self::read_base_file_with_prefix(path, n42_twig_core::qmdb_leaf_tree::GENESIS_PREFIX_LEAVES)
    }

    pub fn read_base_file_with_prefix(
        path: &Path,
        prefix_count: usize,
    ) -> Result<(QmdbLeafTree, QmdbLeafFormHeader), Gov5QmdbStateRootError> {
        let file = std::fs::File::open(path).map_err(|error| {
            Gov5QmdbStateRootError::Persistence(format!(
                "failed to open QMDB base {}: {error}",
                path.display()
            ))
        })?;
        let (mut tree, header) = QmdbLeafTree::read_leaf_form_v2_with_prefix(
            std::io::BufReader::with_capacity(1 << 20, file),
            prefix_count,
        )?;
        let rebuilt = B256::from(tree.root());
        if rebuilt != B256::from(header.root) {
            return Err(Gov5QmdbStateRootError::BaseRootMismatch {
                got: rebuilt,
                expected: B256::from(header.root),
            });
        }
        Ok((tree, header))
    }

    pub const fn base_block_hash(&self) -> B256 {
        self.base_block_hash
    }

    pub const fn base_root(&self) -> B256 {
        self.base_root
    }

    pub fn retained_block_count(&self) -> Result<usize, Gov5QmdbStateRootError> {
        let state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        Ok(state
            .blocks
            .len()
            .saturating_sub(usize::from(state.pending_durable.is_some())))
    }

    /// Enable derived execution read views. Subsequent commits publish a view
    /// only after their binary root and WAL succeed. Existing durable blocks
    /// can be pinned with `prepare_read_view`, including after restart.
    pub fn enable_read_views(
        &self,
        capacity: std::num::NonZeroUsize,
    ) -> Result<(), Gov5QmdbStateRootError> {
        self.enable_read_views_with_minimum(
            capacity,
            std::num::NonZeroUsize::new(512 * 1024 * 1024).unwrap(),
            MIN_READ_VIEWS,
        )
    }

    /// Bound cache ownership by view count and full logical key/value bytes.
    /// Shared nodes are charged repeatedly; allocator overhead and views held
    /// by active providers are not an RSS bound. One oversized newest view is
    /// retained and reported by the over-budget gauge.
    pub fn enable_read_views_with_budget(
        &self,
        capacity: std::num::NonZeroUsize,
        byte_budget: std::num::NonZeroUsize,
    ) -> Result<(), Gov5QmdbStateRootError> {
        self.enable_read_views_with_minimum(capacity, byte_budget, 1)
    }

    /// [`Self::enable_read_views_with_budget`], keeping the `min_views` most
    /// recently used views past the byte budget (at least the newest one).
    pub fn enable_read_views_with_minimum(
        &self,
        capacity: std::num::NonZeroUsize,
        byte_budget: std::num::NonZeroUsize,
        min_views: usize,
    ) -> Result<(), Gov5QmdbStateRootError> {
        let _commit = self
            .commit
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let mut views = self
            .read_views
            .write()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        if views.is_none() {
            *views = Some(QmdbReadViewCache {
                capacity: capacity.get(),
                byte_budget: byte_budget.get(),
                min_views: min_views.max(1),
                logical_bytes: 0,
                views: HashMap::new(),
                order: VecDeque::new(),
            });
        }
        Ok(())
    }

    /// Provider-level cache lookup, with LRU promotion so a lagging database's
    /// actively used version survives newer commits. `None` means a cache
    /// miss, never an absent account/slot. No forest lock or per-key lookup.
    pub fn read_view_for(
        &self,
        block_hash: B256,
    ) -> Result<Option<Arc<QmdbReadView>>, Gov5QmdbStateRootError> {
        let mut views = self
            .read_views
            .write()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        Ok(views.as_mut().and_then(|cache| cache.get(block_hash)))
    }

    /// Materialize a retained durable version on demand, e.g. the persisted
    /// execution head at startup or after a deep unwind. Keep the returned Arc
    /// for the provider's lifetime; never call this once per account/slot.
    pub fn prepare_read_view(
        &self,
        block_hash: B256,
    ) -> Result<Option<Arc<QmdbReadView>>, Gov5QmdbStateRootError> {
        if let Some(view) = self.read_view_for(block_hash)? {
            return Ok(Some(view));
        }
        let _commit = self
            .commit
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        // A concurrent provider may have prepared it while this one waited.
        if let Some(view) = self.read_view_for(block_hash)? {
            return Ok(Some(view));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let Some(root) = (if block_hash == self.base_block_hash {
            Some(self.base_root)
        } else {
            Self::durable_block(&state, block_hash).map(|block| block.root)
        }) else {
            return Ok(None);
        };
        let started = std::time::Instant::now();
        self.move_tree_to(&mut state, block_hash)?;
        let view = Arc::new(QmdbReadView::from_tree(block_hash, root, &state.tree));
        metrics::histogram!("n42_qmdb_read_view_build_ms", "operation" => "restore")
            .record(started.elapsed().as_secs_f64() * 1_000.0);
        if let Some(cache) = self
            .read_views
            .write()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?
            .as_mut()
        {
            release_read_views(cache.insert(Arc::clone(&view)));
        }
        Ok(Some(view))
    }

    fn candidate_read_view(
        &self,
        state: &QmdbBranchState,
        parent_hash: B256,
        block_hash: B256,
        root: B256,
        operations: &[QmdbOperation],
    ) -> Result<Option<Arc<QmdbReadView>>, Gov5QmdbStateRootError> {
        let views = self
            .read_views
            .read()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let Some(cache) = views.as_ref() else {
            return Ok(None);
        };
        let parent = cache.views.get(&parent_hash).cloned();
        drop(views);
        let started = std::time::Instant::now();
        // The candidate is already applied, while branch metadata still
        // names its parent until admission succeeds under the same lock.
        debug_assert_eq!(state.tree_at, parent_hash);
        let view = Arc::new(match parent {
            Some(parent) => parent.with_operations(block_hash, root, operations),
            None => QmdbReadView::from_tree(block_hash, root, &state.tree),
        });
        metrics::histogram!("n42_qmdb_read_view_build_ms", "operation" => "commit")
            .record(started.elapsed().as_secs_f64() * 1_000.0);
        metrics::histogram!("n42_qmdb_read_view_updates").record(operations.len() as f64);
        Ok(Some(view))
    }

    /// Live entries and append cursor of the tree, for start-up logging.
    pub fn tree_stats(&self) -> Result<(usize, u64, usize), Gov5QmdbStateRootError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        Self::discard_prepared(&mut state)?;
        Ok((
            state.tree.len(),
            state.tree.next_slot(),
            state.tree.twig_count(),
        ))
    }

    /// Sizes of the store's in-memory parts for the `N42_MEM` line, or
    /// `None` while a commit holds the state. Unlike [`Self::tree_stats`] it
    /// never discards a prepared candidate.
    pub fn memory_stats(&self) -> Option<QmdbMemoryStats> {
        let (read_views, read_view_bytes) = self
            .read_views
            .try_read()
            .ok()
            .and_then(|cache| cache.as_ref().map(|c| (c.views.len(), c.logical_bytes)))
            .unwrap_or_default();
        let state = self.state.try_lock().ok()?;
        Some(QmdbMemoryStats {
            live_entries: state.tree.len(),
            blocks: state.blocks.len(),
            operations_bytes: state.operations_bytes,
            undo_records: state.applied.len(),
            undo_bytes: state.undo_heap_bytes,
            read_views,
            read_view_bytes,
        })
    }

    /// A retained block as archive readers see it: durable, or absent.
    fn durable_block(state: &QmdbBranchState, block_hash: B256) -> Option<&IndexedQmdbBlock> {
        if state.pending_durable == Some(block_hash) {
            return None;
        }
        state.blocks.get(&block_hash)
    }

    #[cfg(test)]
    fn inject_wal_fault(&self, fault: WalFault) {
        *self.wal_fault.lock().unwrap() = Some(fault);
    }

    #[cfg(test)]
    fn wal_in_flight(&self) -> bool {
        self.state.lock().unwrap().pending_durable.is_some()
    }

    #[cfg(test)]
    fn tree_position(&self) -> (B256, usize, usize) {
        let state = self.state.lock().unwrap();
        (state.tree_at, state.tree_depth, state.applied.len())
    }

    /// Compute a candidate from its exact parent branch, then undo its mutations.
    /// This does not publish a block, root, read view, or durable record.
    pub fn compute_candidate(
        &self,
        parent_hash: B256,
        operations: &[QmdbOperation],
    ) -> Result<B256, Gov5QmdbStateRootError> {
        let lock_started = std::time::Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let lock_acquired = std::time::Instant::now();
        metrics::histogram!("n42_qmdb_lock_wait_ms", "operation" => "candidate")
            .record(lock_acquired.duration_since(lock_started).as_secs_f64() * 1_000.0);
        let compute_started = std::time::Instant::now();
        let result = self
            .apply_candidate_locked(&mut state, parent_hash, operations)
            .and_then(|(root, undo)| {
                if let Some(undo) = undo {
                    state.tree.apply_undo(&undo)?;
                }
                Ok(root)
            });
        metrics::histogram!("n42_qmdb_candidate_compute_ms", "operation" => "candidate")
            .record(compute_started.elapsed().as_secs_f64() * 1_000.0);
        metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "candidate")
            .record(lock_acquired.elapsed().as_secs_f64() * 1_000.0);
        result
    }

    /// Price an owned builder delta and retain at most one bounded, unpublished
    /// tree calculation. Import still executes normally and must supply the
    /// same parent and complete operations before the applied tree can be reused.
    pub fn prepare_candidate(
        &self,
        parent_hash: B256,
        operations: Vec<QmdbOperation>,
    ) -> Result<B256, Gov5QmdbStateRootError> {
        self.prepare_candidate_with_limit(parent_hash, operations, prepared_candidate_bytes(), None)
    }

    /// [`Self::prepare_candidate`] for operations the caller derived from the
    /// execution named by `binding`: its parent, block environment and
    /// ordered transactions. An import of exactly that execution may then
    /// commit the candidate without deriving the operations again.
    pub fn prepare_bound_candidate(
        &self,
        parent_hash: B256,
        operations: Vec<QmdbOperation>,
        binding: B256,
    ) -> Result<B256, Gov5QmdbStateRootError> {
        self.prepare_candidate_with_limit(
            parent_hash,
            operations,
            prepared_candidate_bytes(),
            Some(binding),
        )
    }

    /// Commit the prepared candidate if it was derived from the execution
    /// named by `binding`. Returns `None` when no such candidate is held; the
    /// caller then derives the operations itself.
    pub fn commit_bound_candidate(
        &self,
        parent_hash: B256,
        block_hash: B256,
        expected_root: B256,
        binding: B256,
    ) -> Result<Option<B256>, Gov5QmdbStateRootError> {
        match self.commit_operations(parent_hash, block_hash, Some(expected_root), Err(binding)) {
            Ok(root) => Ok(Some(root)),
            Err(Gov5QmdbStateRootError::NoBoundCandidate) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The binding of the prepared candidate, if one stands on `parent_hash`
    /// and produced `root`. A builder that sealed `root` into its own block
    /// uses it to commit that block with [`Self::commit_bound_candidate`].
    pub fn prepared_binding(
        &self,
        parent_hash: B256,
        root: B256,
    ) -> Result<Option<B256>, Gov5QmdbStateRootError> {
        let state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        Ok(state
            .prepared
            .as_ref()
            .filter(|prepared| prepared.parent_hash == parent_hash && prepared.root == root)
            .and_then(|prepared| prepared.binding))
    }

    fn prepare_candidate_with_limit(
        &self,
        parent_hash: B256,
        operations: Vec<QmdbOperation>,
        byte_limit: usize,
        binding: Option<B256>,
    ) -> Result<B256, Gov5QmdbStateRootError> {
        let started = std::time::Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let acquired = std::time::Instant::now();
        metrics::histogram!("n42_qmdb_lock_wait_ms", "operation" => "prepare")
            .record(acquired.duration_since(started).as_secs_f64() * 1000.0);
        let result = self.apply_candidate_locked(&mut state, parent_hash, &operations)
            .and_then(|(root, undo)| {
                let keeping = std::time::Instant::now();
                if let Some(undo) = undo {
                    // Charge Vec/value capacity and every newly touched leaf
                    // heap conservatively. This is retained payload accounting,
                    // not an RSS or transient-allocation bound.
                    let heap_count = state.tree.next_slot().div_ceil(n42_twig_core::TWIG_SIZE as u64)
                        .saturating_sub(undo.prev_next_slot / n42_twig_core::TWIG_SIZE as u64);
                    let heap_bytes = (heap_count as usize).saturating_mul(
                        2 * n42_twig_core::TWIG_SIZE * std::mem::size_of::<[u8; 32]>());
                    let bytes = operations.capacity() * std::mem::size_of::<QmdbOperation>()
                        + operations.iter().filter_map(|op| op.value.as_ref()).map(Vec::capacity).sum::<usize>()
                        + undo_heap_bytes(&undo) + heap_bytes;
                    if bytes <= byte_limit {
                        state.prepared = Some(PreparedCandidate { parent_hash, binding, root, operations: Arc::new(operations), undo, ahead: None });
                        metrics::gauge!("n42_qmdb_prepared_candidate_bytes").set(bytes as f64);
                        metrics::counter!("n42_qmdb_prepared_candidates_total", "outcome" => "retained").increment(1);
                    } else {
                        state.tree.apply_undo(&undo)?;
                        metrics::counter!("n42_qmdb_prepared_candidates_total", "outcome" => "oversized").increment(1);
                    }
                }
                if n42_execution::batch_profile::enabled() {
                    let lock_us = acquired.duration_since(started).as_micros() as u64;
                    let keep_us = keeping.elapsed().as_micros() as u64;
                    tracing::info!(target: "n42::cl::payload", lock_us, keep_us, "N42_QMDB_KEEP_PROFILE");
                }
                Ok(root)
            });
        metrics::histogram!("n42_qmdb_candidate_compute_ms", "operation" => "prepare")
            .record(acquired.elapsed().as_secs_f64() * 1000.0);
        metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "prepare")
            .record(acquired.elapsed().as_secs_f64() * 1000.0);
        result
    }

    /// Starts to make the read view and the log record of the prepared
    /// candidate of `binding` on `parent_hash`, on a thread of its own, for
    /// the commit that may follow. Returns whether it was started. Nothing is
    /// published or written: a candidate that is dropped drops them too.
    pub fn prepare_commit_parts(
        self: &Arc<Self>,
        parent_hash: B256,
        binding: B256,
    ) -> Result<bool, Gov5QmdbStateRootError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let Some(parent_root) = self.root_in(&state, parent_hash) else {
            return Ok(false);
        };
        let Some(prepared) = state.prepared.as_mut().filter(|prepared| {
            prepared.parent_hash == parent_hash
                && prepared.binding == Some(binding)
                && prepared.ahead.is_none()
        }) else {
            return Ok(false);
        };
        let Some(slot) = PartsSlot::take(&self.commit_parts) else {
            metrics::counter!("n42_qmdb_commit_parts_total", "outcome" => "no_slot").increment(1);
            return Ok(false);
        };
        let root = prepared.root;
        let operations = Arc::clone(&prepared.operations);
        let store = Arc::clone(self);
        prepared.ahead = std::thread::Builder::new()
            .name("qmdb-commit-ahead".into())
            .spawn(move || store.commit_parts(parent_hash, parent_root, root, operations, slot))
            .ok();
        Ok(prepared.ahead.is_some())
    }

    fn commit_parts(
        &self,
        parent_hash: B256,
        parent_root: B256,
        root: B256,
        operations: Arc<Vec<QmdbOperation>>,
        slot: PartsSlot,
    ) -> CommitParts {
        let started = std::time::Instant::now();
        let operations_ref: &[QmdbOperation] = &operations;
        let (view, frame) = std::thread::scope(|scope| {
            let frame = scope.spawn(move || {
                self.persistence_path
                    .as_ref()
                    .and_then(|_| OpenFrame::new(parent_hash, root, operations_ref))
            });
            // The parent's view is published at the very end of its commit.
            let parent = loop {
                match self.read_view_for(parent_hash) {
                    Ok(Some(view)) => break Some(view),
                    // The candidate is gone: nobody will take the parts.
                    Ok(None) if Arc::strong_count(&operations) == 1 => break None,
                    Ok(None) if started.elapsed() < PARENT_VIEW_WAIT => {
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                    _ => break None,
                }
            };
            let view = parent.map(|parent| parent.with_operations(B256::ZERO, root, operations_ref));
            (view, frame.join().ok().flatten())
        });
        metrics::histogram!("n42_qmdb_commit_parts_ms")
            .record(started.elapsed().as_secs_f64() * 1_000.0);
        CommitParts {
            parent_hash,
            parent_root,
            root,
            view,
            frame,
            _slot: slot,
        }
    }

    /// Drops the parts made ahead for the candidate that gave `root` on
    /// `parent_hash`: its block does not go out. The candidate itself stays,
    /// as it does without them.
    pub fn drop_commit_parts(
        &self,
        parent_hash: B256,
        root: B256,
    ) -> Result<(), Gov5QmdbStateRootError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        if let Some(prepared) = state.prepared.as_mut()
            && prepared.parent_hash == parent_hash
            && prepared.root == root
            && prepared.ahead.take().is_some()
        {
            metrics::counter!("n42_qmdb_commit_parts_total", "outcome" => "no_permit").increment(1);
        }
        Ok(())
    }

    fn root_in(&self, state: &QmdbBranchState, hash: B256) -> Option<B256> {
        if hash == self.base_block_hash {
            return Some(self.base_root);
        }
        state.blocks.get(&hash).map(|block| block.root)
    }

    fn discard_prepared(state: &mut QmdbBranchState) -> Result<(), Gov5QmdbStateRootError> {
        if let Some(prepared) = &state.prepared {
            debug_assert_eq!(state.tree_at, prepared.parent_hash);
            // Keep the recovery record available if validation of its undo fails.
            state.tree.apply_undo(&prepared.undo)?;
            state.prepared = None;
            metrics::gauge!("n42_qmdb_prepared_candidate_bytes").set(0.0);
            metrics::counter!("n42_qmdb_prepared_candidates_total", "outcome" => "discarded")
                .increment(1);
        }
        Ok(())
    }

    /// Commit a block: price its candidate under the `state` lock, publish the
    /// delta, then write and fsync the WAL frame with the lock released. A
    /// block whose WAL append fails is rolled back — from `blocks` and from
    /// the tree — and reported as an error, so it is never considered
    /// committed.
    pub fn compute_and_commit(
        &self,
        parent_hash: B256,
        block_hash: B256,
        expected_root: B256,
        operations: Vec<QmdbOperation>,
    ) -> Result<B256, Gov5QmdbStateRootError> {
        self.commit_operations(parent_hash, block_hash, Some(expected_root), Ok(operations))
    }

    /// [`Self::compute_and_commit`] for a block whose header does not commit
    /// its own state root (Profile 1, deferred execution: header N carries
    /// N−1's root). The block's root is what its operations give on its
    /// parent; it is committed under that root and returned. The caller has
    /// checked the header's carried fields before calling.
    pub fn compute_and_commit_own(
        &self,
        parent_hash: B256,
        block_hash: B256,
        operations: Vec<QmdbOperation>,
    ) -> Result<B256, Gov5QmdbStateRootError> {
        self.commit_operations(parent_hash, block_hash, None, Ok(operations))
    }

    /// `source` is the block's operations, or the binding of the prepared
    /// candidate whose operations are to be used. `expected_root` is the
    /// root the block's header commits; `None` commits whatever root the
    /// operations give (deferred execution).
    fn commit_operations(
        &self,
        parent_hash: B256,
        block_hash: B256,
        expected_root: Option<B256>,
        source: Result<Vec<QmdbOperation>, B256>,
    ) -> Result<B256, Gov5QmdbStateRootError> {
        let entered = std::time::Instant::now();
        let _commit = self
            .commit
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let lock_started = std::time::Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let lock_acquired = std::time::Instant::now();
        metrics::histogram!("n42_qmdb_lock_wait_ms", "operation" => "commit")
            .record(lock_acquired.duration_since(lock_started).as_secs_f64() * 1_000.0);
        let (operations, bound, parts) = match source {
            Ok(operations) => (operations, false, None),
            Err(binding) => {
                // A block already known is left to the ordinary path, which
                // compares its operations with the stored ones.
                let known =
                    block_hash == self.base_block_hash || state.blocks.contains_key(&block_hash);
                let parent_root = self.root_in(&state, parent_hash);
                match state.prepared.as_mut() {
                    Some(prepared)
                        if !known
                            && prepared.parent_hash == parent_hash
                            && prepared.binding == Some(binding) =>
                    {
                        // The candidate is consumed below without another
                        // comparison, so its operations can move out here.
                        // The parts' thread shares them: it ends first.
                        let parts = prepared.ahead.take().and_then(|job| job.join().ok());
                        let parts = parts.filter(|parts| {
                            let same = parts.parent_hash == parent_hash
                                && Some(parts.parent_root) == parent_root
                                && Some(parts.root) == expected_root;
                            let outcome = if same { "taken" } else { "refused" };
                            metrics::counter!("n42_qmdb_commit_parts_total", "outcome" => outcome)
                                .increment(1);
                            same
                        });
                        let operations = std::mem::take(&mut prepared.operations);
                        (Arc::unwrap_or_clone(operations), true, parts)
                    }
                    _ => return Err(Gov5QmdbStateRootError::NoBoundCandidate),
                }
            }
        };
        let operation_count = operations.len();
        metrics::histogram!("n42_qmdb_operations_per_block").record(operation_count as f64);
        if block_hash == self.base_block_hash {
            metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "cache_conflict")
                .increment(1);
            metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "commit")
                .record(lock_acquired.elapsed().as_secs_f64() * 1_000.0);
            return Err(Gov5QmdbStateRootError::ConflictingBlock { block_hash });
        }
        if let Some(stored) = state.blocks.get(&block_hash) {
            let result = if stored.parent_hash == parent_hash
                && expected_root.is_none_or(|expected| stored.root == expected)
                && same_operations(&stored.operations(block_hash)?, &operations)
            {
                metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "cache_hit")
                    .increment(1);
                Ok(stored.root)
            } else {
                metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "cache_conflict")
                    .increment(1);
                // A cache conflict is not a newly computed root mismatch.
                // Returning the old root could equal the claimed header root
                // and make the engine accept a different execution bundle.
                Err(Gov5QmdbStateRootError::ConflictingBlock { block_hash })
            };
            metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "commit")
                .record(lock_acquired.elapsed().as_secs_f64() * 1_000.0);
            return result;
        }

        // Keep the existing candidate metric inclusive of exact delta matching
        // and coordinator setup, but exclude waiting for the read-view worker.
        let compute_started = std::time::Instant::now();
        let prepared_matches = bound
            || state.prepared.as_ref().is_some_and(|prepared| {
                prepared.parent_hash == parent_hash
                    && same_operations(&prepared.operations, &operations)
            });
        // A cached immutable parent needs no forest access. Its derived index
        // may be built concurrently, but remains private until the actual tree
        // root matches the header and the WAL is durable. Never use the EVM
        // pool here: its workers may already be waiting for this forest lock.
        let overlap_enabled = {
            #[cfg(test)]
            {
                self.read_overlap.load(Ordering::Relaxed)
            }
            #[cfg(not(test))]
            {
                true
            }
        };
        // The overlapped read view is labelled with the header's root, so a
        // block without one (deferred execution) builds its view afterwards.
        let read_parent = if overlap_enabled && !prepared_matches && expected_root.is_some() {
            self.read_views
                .read()
                .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?
                .as_ref()
                .and_then(|cache| cache.views.get(&parent_hash).cloned())
                .filter(|_| QmdbReadView::supports_parallel_updates(operation_count))
        } else {
            None
        };
        let operations_ref: &[QmdbOperation] = &operations;
        let mut compute = || {
            let candidate = if prepared_matches {
                let prepared = state.prepared.take().expect("matched candidate");
                debug_assert_eq!(state.tree_at, parent_hash);
                metrics::gauge!("n42_qmdb_prepared_candidate_bytes").set(0.0);
                metrics::counter!("n42_qmdb_prepared_candidates_total", "outcome" => "adopted")
                    .increment(1);
                Ok((prepared.root, Some(prepared.undo)))
            } else {
                metrics::counter!("n42_qmdb_prepared_candidates_total", "outcome" => "miss")
                    .increment(1);
                self.apply_candidate_locked(&mut state, parent_hash, &operations)
            };
            metrics::histogram!("n42_qmdb_candidate_compute_ms", "operation" => "commit")
                .record(compute_started.elapsed().as_secs_f64() * 1_000.0);
            candidate
        };
        // The frame names the header's root. It is used only once the computed
        // root is that one, and written where it always is, after admission.
        let encode_ahead = expected_root.filter(|_| {
            #[cfg(test)]
            let on = self.frame_overlap.load(Ordering::Relaxed);
            #[cfg(not(test))]
            let on = frame_overlap_enabled() && operation_count >= FRAME_OVERLAP_MIN_OPERATIONS;
            on && self.persistence_path.is_some()
                && !parts.as_ref().is_some_and(|parts| parts.frame.is_some())
        });
        let (candidate, prebuilt_read_view, prebuilt_frame) = if read_parent.is_some()
            || encode_ahead.is_some()
        {
            std::thread::scope(|scope| {
                // A thread that does not start leaves the frame to the
                // ordinary place below.
                let encoder = encode_ahead.and_then(|root| {
                    std::thread::Builder::new()
                        .name("qmdb-frame-ahead".into())
                        .spawn_scoped(scope, move || {
                            self.encode_wal_parts(block_hash, parent_hash, root, operations_ref)
                        })
                        .ok()
                });
                // At most one coordinator per serialized store commit; all
                // index work stays on the existing bounded read pool. Scoped
                // joining also keeps the borrowed delta alive on every error.
                let spawn = |parent: Arc<QmdbReadView>| {
                    std::thread::Builder::new()
                        .name("qmdb-read-overlap".into())
                        .spawn_scoped(scope, move || {
                            let started = std::time::Instant::now();
                            let view = Arc::new(parent.with_operations(
                                block_hash,
                                expected_root.unwrap_or_default(),
                                operations_ref,
                            ));
                            (view, started.elapsed())
                        })
                };
                #[cfg(test)]
                let worker = read_parent.map(|parent| {
                    if self.read_spawn_failure.load(Ordering::Relaxed) {
                        Err(std::io::Error::other("injected read worker spawn failure"))
                    } else {
                        spawn(parent)
                    }
                });
                #[cfg(not(test))]
                let worker = read_parent.map(spawn);
                let candidate = compute();
                let view = match worker {
                    None => None,
                    Some(Ok(worker)) => {
                        let (view, elapsed) = worker
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                        metrics::histogram!("n42_qmdb_read_view_build_ms", "operation" => "commit")
                            .record(elapsed.as_secs_f64() * 1000.0);
                        metrics::histogram!("n42_qmdb_read_view_updates")
                            .record(operation_count as f64);
                        metrics::counter!("n42_qmdb_read_view_overlap_total", "outcome" => "joined")
                            .increment(1);
                        Some(view)
                    }
                    Some(Err(_)) => {
                        metrics::counter!("n42_qmdb_read_view_overlap_total", "outcome" => "spawn_failed").increment(1);
                        None
                    }
                };
                let frame = encoder.map(|encoder| {
                    encoder
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                });
                (candidate, view, frame)
            })
        } else {
            (compute(), None, None)
        };
        let (root, undo) = match candidate {
            Ok(candidate) => candidate,
            Err(error) => {
                metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "compute_error")
                    .increment(1);
                metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "commit")
                    .record(lock_acquired.elapsed().as_secs_f64() * 1_000.0);
                return Err(error);
            }
        };
        if let Some(expected_root) = expected_root
            && root != expected_root
        {
            if let Some(undo) = &undo {
                state.tree.apply_undo(undo)?;
            }
            metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "root_mismatch")
                .increment(1);
            metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "commit")
                .record(lock_acquired.elapsed().as_secs_f64() * 1_000.0);
            return Err(Gov5QmdbStateRootError::RootMismatch {
                block_hash,
                got: root,
                expected: expected_root,
            });
        }
        let candidate_done = std::time::Instant::now();
        // From here on the parts are this block's: its candidate was taken and
        // gave the header's root.
        let (view_ahead, frame_ahead, _slot) = match parts {
            Some(parts) => (parts.view, parts.frame, Some(parts._slot)),
            None => (None, None, None),
        };
        let parts_view = view_ahead.is_some();
        let prebuilt_read_view = prebuilt_read_view
            .or_else(|| view_ahead.map(|view| Arc::new(view.of_block(block_hash))));
        let stored = StoredQmdbBlock {
            parent_hash,
            root,
            operations,
        };
        let read_view = match prebuilt_read_view.map_or_else(
            || self.candidate_read_view(&state, parent_hash, block_hash, root, &stored.operations),
            |view| Ok(Some(view)),
        ) {
            Ok(view) => view,
            Err(error) => {
                if let Some(undo) = &undo {
                    state.tree.apply_undo(undo)?;
                }
                metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "read_view_error")
                    .increment(1);
                return Err(error);
            }
        };
        let read_view_done = std::time::Instant::now();
        // Frame the record while the operations are still ours to borrow, so
        // a record that cannot be encoded never enters `blocks`. The write and
        // fsync happen after the lock is released.
        let framed_ahead = prebuilt_frame.is_some() || frame_ahead.is_some();
        let frame = match frame_ahead {
            Some(frame) => Ok(CommitFrame::Open(frame)),
            None => prebuilt_frame
                .unwrap_or_else(|| self.encode_wal_frame(block_hash, &stored))
                .map(CommitFrame::Closed),
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) => {
                if let Some(undo) = &undo {
                    state.tree.apply_undo(undo)?;
                }
                metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "wal_error")
                    .increment(1);
                metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "commit")
                    .record(lock_acquired.elapsed().as_secs_f64() * 1_000.0);
                return Err(error);
            }
        };
        let frame_done = std::time::Instant::now();
        // Admit the already applied candidate, retaining its original undo.
        // Successful commits perform no candidate revert or second apply.
        let displaced = if let Some(undo) = undo {
            Self::push_applied(&mut state, block_hash, parent_hash, undo)
        } else {
            // Empty block: the tree's contents are its parent's; only the
            // position moves.
            let undo = BlockUndo {
                prev_next_slot: state.tree.next_slot(),
                entries: Vec::new(),
                appended_keys: Vec::new(),
            };
            Self::push_applied(&mut state, block_hash, parent_hash, undo)
        };
        // Freeing them takes about as long as the rest of the commit, and a
        // child's root job waits for the state lock: off this path they are
        // freed once the block is committed.
        let mut held = (Vec::new(), Vec::new());
        let free_started = std::time::Instant::now();
        if self.frees_apart {
            held.0 = displaced;
        } else {
            drop(displaced);
        }
        let undo_free = free_started.elapsed();
        let stored = IndexedQmdbBlock::resident(stored);
        let resident_bytes = stored.resident_bytes();
        state.operations_bytes += resident_bytes;
        if resident_bytes != 0 {
            state.operations_order.push_back(block_hash);
        }
        state.blocks.insert(block_hash, stored);
        state.pending_durable =
            (!matches!(frame, CommitFrame::Closed(None))).then_some(block_hash);
        let mut lock_hold = lock_acquired.elapsed();
        drop(state);

        let wal_started = std::time::Instant::now();
        // A record that can't be closed rolls the block back below, like one
        // that can't be written.
        let frame = match frame {
            CommitFrame::Closed(frame) => Ok(frame),
            CommitFrame::Open(frame) => frame.close(block_hash).map(Some),
        };
        let wal_result = frame.and_then(|frame| match &frame {
            Some(frame) => self
                .append_wal_frame(frame)
                .map(|offset| Some(self.wal_location(offset, frame))),
            None => Ok(None),
        });
        metrics::histogram!("n42_qmdb_wal_append_ms")
            .record(wal_started.elapsed().as_secs_f64() * 1_000.0);

        let publish_started = std::time::Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let publish_lock_wait = publish_started.elapsed();
        state.pending_durable = None;
        let location = match wal_result {
            Ok(location) => location,
            Err(error) => {
                metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "wal_error")
                    .increment(1);
                if let Some(removed) = state.blocks.remove(&block_hash) {
                    state.operations_bytes -= removed.resident_bytes();
                }
                state.operations_order.retain(|hash| *hash != block_hash);
                // Speculation during the append may have evicted leaf heaps
                // needed by this block's undo. Move through the normal checked
                // path, which can reconstruct the durable parent from the base.
                if state.tree_at == block_hash {
                    self.move_tree_to(&mut state, parent_hash)?;
                }
                lock_hold += publish_started.elapsed();
                metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "commit")
                    .record(lock_hold.as_secs_f64() * 1_000.0);
                return Err(error);
            }
        };
        state
            .blocks
            .get_mut(&block_hash)
            .expect("serialized commit")
            .wal = location;
        let displaced = Self::trim_operations(&mut state);
        let free_started = std::time::Instant::now();
        if self.frees_apart {
            held.1 = displaced;
        } else {
            drop(displaced);
        }
        let operations_free = free_started.elapsed();
        let trim_done = std::time::Instant::now();
        if let Some(view) = read_view
            && let Some(cache) = self
                .read_views
                .write()
                .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?
                .as_mut()
        {
            release_read_views(cache.insert(view));
        }
        lock_hold += publish_started.elapsed();
        drop(state);
        let handed = std::time::Instant::now();
        if !held.0.is_empty() || !held.1.is_empty() {
            self.free_apart(held);
        }
        let free_wait = handed.elapsed();
        qualification_abort_at("qmdb_committed");
        metrics::counter!("n42_qmdb_commit_outcomes_total", "outcome" => "committed").increment(1);
        metrics::histogram!("n42_qmdb_lock_hold_ms", "operation" => "commit")
            .record(lock_hold.as_secs_f64() * 1_000.0);
        // Perf (12-16, follower root): a loaded block's commit stages.
        if operation_count >= 10_000 {
            let ms = |a: std::time::Instant, b: std::time::Instant| {
                b.saturating_duration_since(a).as_secs_f64() * 1_000.0
            };
            let done = std::time::Instant::now();
            tracing::info!(
                target: "n42::qmdb",
                %block_hash,
                operations = operation_count,
                bound,
                commit_lock_wait_ms = ms(entered, lock_started),
                state_lock_wait_ms = ms(lock_started, lock_acquired),
                compute_ms = ms(compute_started, candidate_done),
                read_view_ms = ms(candidate_done, read_view_done),
                framed_ahead,
                view_ahead = parts_view,
                frame_ms = ms(read_view_done, frame_done),
                admit_ms = ms(frame_done, wal_started),
                wal_ms = ms(wal_started, publish_started),
                trim_ms = ms(publish_started, trim_done),
                undo_free_ms = undo_free.as_secs_f64() * 1_000.0,
                publish_lock_wait_ms = publish_lock_wait.as_secs_f64() * 1_000.0,
                operations_free_ms = operations_free.as_secs_f64() * 1_000.0,
                free_wait_ms = free_wait.as_secs_f64() * 1_000.0,
                publish_ms = ms(trim_done, done),
                "N42_QMDB_COMMIT_STAGES: loaded block committed"
            );
        }
        self.maybe_rebase_in_background();
        Ok(root)
    }

    /// Frees `displaced` on a thread of its own, after the records handed
    /// over before it are gone: at most one commit's wait to be freed.
    fn free_apart<T: Send + 'static>(&self, displaced: T) {
        let mut freeing = self
            .freeing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(job) = freeing.take() {
            let _ = job.join();
        }
        // A thread that does not start drops the closure, and them, here.
        *freeing = std::thread::Builder::new()
            .name("qmdb-free".into())
            .spawn(move || drop(displaced))
            .ok();
    }

    fn wal_location(&self, offset: u64, frame: &[u8]) -> QmdbWalLocation {
        QmdbWalLocation {
            path: self.wal_read_path.as_ref().expect("persistent WAL").clone(),
            offset,
            payload_len: u32::from_le_bytes(frame[..4].try_into().expect("encoded length")),
            checksum: frame[frame.len() - 32..]
                .try_into()
                .expect("encoded checksum"),
        }
    }

    /// Takes the oldest blocks' operations out of memory while they exceed
    /// the budget and returns them for the caller to free.
    fn trim_operations(state: &mut QmdbBranchState) -> Vec<Vec<QmdbOperation>> {
        let mut displaced = Vec::new();
        while state.operations_bytes > state.operations_budget {
            let Some(hash) = state.operations_order.pop_front() else {
                break;
            };
            let Some(block) = state.blocks.get_mut(&hash) else {
                continue;
            };
            if block.wal.is_none() {
                // Memory-only stores have no cold source. Never discard their
                // sole copy, or a block whose append is not yet durable.
                state.operations_order.push_front(hash);
                break;
            }
            state.operations_bytes -= block.resident_bytes();
            displaced.extend(block.operations.take());
        }
        metrics::gauge!("n42_qmdb_operations_resident_bytes").set(state.operations_bytes as f64);
        metrics::gauge!("n42_qmdb_operations_over_budget_bytes").set(
            state
                .operations_bytes
                .saturating_sub(state.operations_budget) as f64,
        );
        displaced
    }

    /// Legacy checkpoint records may predate the WAL. Append only those
    /// missing from it, preserving the authoritative checkpoint on errors.
    /// Each newly indexed record is fsynced before its RAM copy is released.
    fn index_legacy_checkpoint_operations(&self) -> Result<(), Gov5QmdbStateRootError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        state.operations_bytes = state
            .blocks
            .values()
            .map(IndexedQmdbBlock::resident_bytes)
            .sum();
        let legacy: Vec<_> = state
            .blocks
            .iter()
            .filter(|(_, block)| block.wal.is_none())
            .map(|(hash, _)| *hash)
            .collect();
        for hash in legacy {
            let stored = state.blocks[&hash].materialize(hash)?;
            let frame = self
                .encode_wal_frame(hash, &stored)?
                .expect("persistent checkpoint");
            let offset = self.append_wal_frame(&frame)?;
            let location = self.wal_location(offset, &frame);
            let block = state.blocks.get_mut(&hash).expect("legacy record");
            let released = block.resident_bytes();
            block.wal = Some(location);
            block.operations = None;
            state.operations_bytes -= released;
        }
        state.operations_bytes = state
            .blocks
            .values()
            .map(IndexedQmdbBlock::resident_bytes)
            .sum();
        state.operations_order.clear();
        Self::trim_operations(&mut state);
        Ok(())
    }

    /// Records the undo of the block just applied and returns the oldest
    /// records it displaced, for the caller to free.
    fn push_applied(
        state: &mut QmdbBranchState,
        block_hash: B256,
        parent_hash: B256,
        undo: BlockUndo,
    ) -> Vec<AppliedUndo> {
        debug_assert_eq!(state.tree_at, parent_hash);
        let heap_bytes = undo_heap_bytes(&undo);
        state.undo_heap_bytes += heap_bytes;
        state.applied.push_back(AppliedUndo {
            block_hash,
            parent_hash,
            undo,
            heap_bytes,
        });
        // Keep the newest record even if it alone exceeds the budget: a WAL
        // failure must still be able to roll back the just-applied block.
        let mut displaced = Vec::new();
        while state.applied.len() > 1
            && (state.applied.len() > RETAINED_UNDO_RECORDS
                || state.undo_heap_bytes > state.undo_byte_budget)
        {
            let removed = state.applied.pop_front().expect("more than one record");
            state.undo_heap_bytes -= removed.heap_bytes;
            displaced.push(removed);
        }
        Self::record_undo_usage(state);
        state.tree_at = block_hash;
        state.tree_depth = state.tree_depth.saturating_add(1);
        displaced
    }

    /// Reverts the newest applied block; the tree then stands at its parent.
    fn pop_applied(state: &mut QmdbBranchState) -> Result<(), Gov5QmdbStateRootError> {
        let applied = state
            .applied
            .back()
            .ok_or(Gov5QmdbStateRootError::MissingParent(state.tree_at))?;
        debug_assert_eq!(applied.block_hash, state.tree_at);
        state.tree.apply_undo(&applied.undo)?;
        let applied = state.applied.pop_back().expect("validated undo");
        state.undo_heap_bytes -= applied.heap_bytes;
        Self::record_undo_usage(state);
        state.tree_at = applied.parent_hash;
        state.tree_depth = state.tree_depth.saturating_sub(1);
        Ok(())
    }

    fn record_undo_usage(state: &QmdbBranchState) {
        metrics::gauge!("n42_qmdb_undo_heap_bytes").set(state.undo_heap_bytes as f64);
        metrics::gauge!("n42_qmdb_undo_records").set(state.applied.len() as f64);
        metrics::gauge!("n42_qmdb_undo_over_budget_bytes")
            .set(state.undo_heap_bytes.saturating_sub(state.undo_byte_budget) as f64);
    }

    fn load_replay_base(&self) -> Result<QmdbLeafTree, Gov5QmdbStateRootError> {
        let started = std::time::Instant::now();
        let tree = match &self.replay_base {
            QmdbReplayBase::Memory(tree) => (**tree).clone(),
            QmdbReplayBase::File(path) => {
                let (tree, header) = Self::read_base_file(path)?;
                if B256::from(header.block_hash) != self.base_block_hash
                    || B256::from(header.root) != self.base_root
                {
                    return Err(Gov5QmdbStateRootError::PersistedBaseMismatch);
                }
                tree
            }
        };
        metrics::histogram!("n42_qmdb_replay_base_load_ms")
            .record(started.elapsed().as_secs_f64() * 1_000.0);
        metrics::counter!("n42_qmdb_replay_base_loads_total").increment(1);
        Ok(tree)
    }

    /// Apply a candidate exactly once and return its root and undo. Branch
    /// metadata still names `parent_hash`: callers must either admit the undo
    /// with `push_applied` or revert it before releasing the state lock.
    fn apply_candidate_locked(
        &self,
        state: &mut QmdbBranchState,
        parent_hash: B256,
        operations: &[QmdbOperation],
    ) -> Result<(B256, Option<BlockUndo>), Gov5QmdbStateRootError> {
        // Applying no operations cannot alter a QMDB root. Avoid walking the
        // graph for the common empty-block case when the total retained graph
        // proves the configured depth cannot have been exceeded. Once the
        // graph is larger than that bound, fall back to exact ancestry
        // reconstruction so heavily branched stores still fail closed.
        if operations.is_empty() && state.blocks.len() <= self.max_replay_depth {
            let root = if parent_hash == self.base_block_hash {
                self.base_root
            } else {
                state
                    .blocks
                    .get(&parent_hash)
                    .map(|block| block.root)
                    .ok_or(Gov5QmdbStateRootError::MissingParent(parent_hash))?
            };
            // The committer wants the tree at the parent all the same.
            self.move_tree_to(state, parent_hash)?;
            return Ok((root, None));
        }
        let moving = std::time::Instant::now();
        let parent_depth = self.move_tree_to(state, parent_hash)?;
        let move_us = moving.elapsed().as_micros() as u64;
        if parent_depth.saturating_add(1) > self.max_replay_depth.saturating_add(1) {
            return Err(Gov5QmdbStateRootError::ReplayDepthExceeded(
                self.max_replay_depth,
            ));
        }
        let applying = std::time::Instant::now();
        let (root, undo) = state.tree.apply_sorted_ops_recorded_borrowed(operations)?;
        if n42_execution::batch_profile::enabled() {
            let apply_us = applying.elapsed().as_micros() as u64;
            tracing::info!(target: "n42::cl::payload", move_us, apply_us, "N42_QMDB_TREE_PROFILE");
        }
        Ok((B256::from(root), Some(undo)))
    }

    /// Moves the tree to `target` — the base or a retained block — and
    /// reports the target's depth from the base.
    ///
    /// Walks the target's ancestry back to the nearest block the tree can
    /// reach by reverting (its current position or any parent on its applied
    /// path), reverts down to it, then replays the retained operations
    /// forward, root-checking each block against what was stored when it was
    /// committed. Every step is bounded by `max_replay_depth`.
    fn move_tree_to(
        &self,
        state: &mut QmdbBranchState,
        target: B256,
    ) -> Result<usize, Gov5QmdbStateRootError> {
        Self::discard_prepared(state)?;
        if target == state.tree_at {
            metrics::counter!("n42_qmdb_tip_cache_total", "outcome" => "hit").increment(1);
            return Ok(state.tree_depth);
        }
        metrics::counter!("n42_qmdb_tip_cache_total", "outcome" => "miss").increment(1);
        // Blocks the tree can stand at by popping `n` applied records.
        let mut reachable: HashMap<B256, usize> = HashMap::with_capacity(state.applied.len() + 1);
        reachable.insert(state.tree_at, 0);
        for (pops, applied) in state.applied.iter().rev().enumerate() {
            // Undo values can outlive the leaf heaps needed to reopen old
            // twigs. Such an ancestor requires base replay, not a partial pop.
            if !state.tree.can_rewind_to(applied.undo.prev_next_slot) {
                break;
            }
            reachable.entry(applied.parent_hash).or_insert(pops + 1);
        }
        let mut lineage: Vec<B256> = Vec::new();
        let mut cursor = target;
        let pops = loop {
            if let Some(pops) = reachable.get(&cursor) {
                break Some(*pops);
            }
            if cursor == self.base_block_hash {
                break None;
            }
            // Also bounds a cycle in `blocks`: the walk cannot run forever.
            if lineage.len() >= self.max_replay_depth {
                return Err(Gov5QmdbStateRootError::ReplayDepthExceeded(
                    self.max_replay_depth,
                ));
            }
            let stored = state
                .blocks
                .get(&cursor)
                .ok_or(Gov5QmdbStateRootError::MissingParent(cursor))?;
            lineage.push(cursor);
            cursor = stored.parent_hash;
        };
        metrics::histogram!("n42_qmdb_tree_moves", "direction" => "revert")
            .record(pops.unwrap_or(0) as f64);
        metrics::histogram!("n42_qmdb_tree_moves", "direction" => "replay")
            .record(lineage.len() as f64);
        if let Some(pops) = pops {
            for _ in 0..pops {
                Self::pop_applied(state)?;
            }
        } else {
            // Load and authenticate before discarding the current tree. A
            // missing/corrupt anchor leaves the current branch usable.
            let tree = self.load_replay_base()?;
            state.tree = tree;
            state.tree_at = self.base_block_hash;
            state.tree_depth = 0;
            state.applied.clear();
            state.undo_heap_bytes = 0;
            Self::record_undo_usage(state);
        }
        debug_assert_eq!(state.tree_at, cursor);
        let depth = state.tree_depth.saturating_add(lineage.len());
        if depth > self.max_replay_depth.saturating_add(1) {
            return Err(Gov5QmdbStateRootError::ReplayDepthExceeded(
                self.max_replay_depth,
            ));
        }
        for hash in lineage.into_iter().rev() {
            let QmdbBranchState { blocks, tree, .. } = state;
            let stored = blocks
                .get(&hash)
                .ok_or(Gov5QmdbStateRootError::MissingParent(hash))?;
            let operations = stored.operations(hash)?;
            let (root, undo) = tree.apply_sorted_ops_recorded_borrowed(&operations)?;
            let root = B256::from(root);
            if root != stored.root {
                // Put the tree back where it was before failing.
                let stored_root = stored.root;
                tree.apply_undo(&undo)?;
                return Err(Gov5QmdbStateRootError::StoredRootDivergence {
                    block_hash: hash,
                    got: root,
                    stored: stored_root,
                });
            }
            let parent_hash = stored.parent_hash;
            drop(operations);
            Self::push_applied(state, hash, parent_hash, undo);
        }
        Ok(state.tree_depth)
    }

    pub fn contains(&self, block_hash: B256) -> Result<bool, Gov5QmdbStateRootError> {
        let state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        Ok(Self::durable_block(&state, block_hash).is_some())
    }

    pub fn root_for(&self, block_hash: B256) -> Result<Option<B256>, Gov5QmdbStateRootError> {
        if block_hash == self.base_block_hash {
            return Ok(Some(self.base_root));
        }
        let state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        Ok(Self::durable_block(&state, block_hash).map(|block| block.root))
    }

    /// Reconstruct an immutable historical snapshot, in leaf form, for an
    /// exact retained block. Unknown hashes return `None`; corrupt retained
    /// ancestry fails closed instead of serving an unauthenticated state.
    pub fn snapshot_for(
        &self,
        block_hash: B256,
    ) -> Result<Option<QmdbSnapshot>, Gov5QmdbStateRootError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        if block_hash != self.base_block_hash && Self::durable_block(&state, block_hash).is_none() {
            return Ok(None);
        }
        self.move_tree_to(&mut state, block_hash)?;
        Ok(Some(QmdbSnapshot {
            next_slot: state.tree.next_slot(),
            entries: Vec::new(),
            leaf_form: Some(state.tree.leaf_form()),
        }))
    }

    /// Generate a gov5-compatible QMDB membership proof at an exact retained
    /// historical block. `None` covers an unknown block, an absent key, and a
    /// key whose leaf sits in a sealed twig (the split tree holds no leaf
    /// siblings there).
    pub fn proof_for(
        &self,
        block_hash: B256,
        key: [u8; 32],
    ) -> Result<Option<QmdbProof>, Gov5QmdbStateRootError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        if block_hash != self.base_block_hash && Self::durable_block(&state, block_hash).is_none() {
            return Ok(None);
        }
        self.move_tree_to(&mut state, block_hash)?;
        Ok(state.tree.prove(&key))
    }

    /// Returns the number of parent edges from the authenticated base to an
    /// exact retained block. This lets restart recovery bind a QMDB-proven
    /// side branch to its execution block number without trusting a stale
    /// canonical hash index.
    pub fn distance_from_base(
        &self,
        block_hash: B256,
    ) -> Result<Option<usize>, Gov5QmdbStateRootError> {
        if block_hash == self.base_block_hash {
            return Ok(Some(0));
        }
        let state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let mut distance = 0usize;
        let mut cursor = block_hash;
        while cursor != self.base_block_hash {
            if distance >= self.max_replay_depth {
                return Err(Gov5QmdbStateRootError::ReplayDepthExceeded(
                    self.max_replay_depth,
                ));
            }
            let Some(block) = Self::durable_block(&state, cursor) else {
                return Ok(None);
            };
            distance += 1;
            cursor = block.parent_hash;
        }
        Ok(Some(distance))
    }

    pub fn parent_for(&self, block_hash: B256) -> Result<Option<B256>, Gov5QmdbStateRootError> {
        if block_hash == self.base_block_hash {
            return Ok(None);
        }
        let state = self
            .state
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        Ok(Self::durable_block(&state, block_hash).map(|block| block.parent_hash))
    }

    /// Writes the tree, standing at a durable committed block, as a new base
    /// file. The next open of this checkpoint starts from that block and
    /// replays only the retained blocks above it. The file is written from a
    /// copy of the tree taken under the lock, so imports continue meanwhile;
    /// returns the block the base was taken at.
    pub fn write_base_file(&self) -> Result<Option<(B256, u64)>, Gov5QmdbStateRootError> {
        let Some(path) = &self.persistence_path else {
            return Ok(None);
        };
        let (tree, at, depth) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
            if state.pending_durable.is_some() && state.pending_durable == Some(state.tree_at) {
                return Ok(None);
            }
            Self::discard_prepared(&mut state)?;
            (state.tree.clone(), state.tree_at, state.tree_depth)
        };
        let root = self
            .root_for(at)?
            .ok_or(Gov5QmdbStateRootError::MissingParent(at))?;
        let block_number = self.identity.block_number.saturating_add(depth as u64);
        write_base_file(path, &tree, self.identity, block_number, at, root)?;
        Ok(Some((at, block_number)))
    }

    fn maybe_rebase_in_background(&self) {
        if self.persistence_path.is_none() {
            return;
        }
        let commits = self.commits_since_rebase.fetch_add(1, Ordering::Relaxed) + 1;
        if commits < self.rebase_every {
            return;
        }
        if self
            .rebase_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.commits_since_rebase.store(0, Ordering::Relaxed);
        let (tree, at, depth) = match self.state.lock() {
            Ok(mut state) => {
                let tip_not_durable =
                    state.pending_durable.is_some() && state.pending_durable == Some(state.tree_at);
                if tip_not_durable || Self::discard_prepared(&mut state).is_err() {
                    self.rebase_in_flight.store(false, Ordering::Release);
                    return;
                }
                (state.tree.clone(), state.tree_at, state.tree_depth)
            }
            Err(_) => {
                self.rebase_in_flight.store(false, Ordering::Release);
                return;
            }
        };
        let root = match self.root_for(at) {
            Ok(Some(root)) => root,
            _ => {
                self.rebase_in_flight.store(false, Ordering::Release);
                return;
            }
        };
        let rolling =
            rolling_checkpoint_path(self.persistence_path.as_ref().expect("checked above"));
        let identity = self.identity;
        let in_flight = self.rebase_in_flight.clone();
        let block_number = identity.block_number.saturating_add(depth as u64);
        std::thread::Builder::new()
            .name("qmdb-rebase".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                match write_base_file(&rolling, &tree, identity, block_number, at, root) {
                    Ok(()) => tracing::info!(
                        target: "n42::qmdb",
                        block_number,
                        %at,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        live = tree.len(),
                        "QMDB base file rewritten in the background"
                    ),
                    Err(error) => tracing::error!(
                        target: "n42::qmdb",
                        %error,
                        "QMDB base file rewrite failed; the previous base stays in use"
                    ),
                }
                in_flight.store(false, Ordering::Release);
            })
            .map(|_| ())
            .unwrap_or_else(|_| self.rebase_in_flight.store(false, Ordering::Release));
    }

    fn persist_checkpoint_locked(
        &self,
        blocks: &HashMap<B256, IndexedQmdbBlock>,
    ) -> Result<(), Gov5QmdbStateRootError> {
        let Some(path) = &self.persistence_path else {
            return Ok(());
        };
        let persisted = PersistedQmdbBranchState {
            version: PERSISTED_BRANCH_STATE_VERSION,
            base_block_hash: self.base_block_hash,
            base_root: self.base_root,
            blocks: blocks
                .iter()
                .map(|(hash, block)| Ok((*hash, block.materialize(*hash)?)))
                .collect::<Result<_, Gov5QmdbStateRootError>>()?,
        };
        let bytes = bincode::serialize(&persisted)
            .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
        atomic_write(path, &bytes)
    }

    /// Frame a WAL record (`len || payload || blake3`) for `block_hash`, or
    /// `None` when the store is not persistent.
    fn encode_wal_frame(
        &self,
        block_hash: B256,
        block: &StoredQmdbBlock,
    ) -> Result<Option<Vec<u8>>, Gov5QmdbStateRootError> {
        self.encode_wal_parts(block_hash, block.parent_hash, block.root, &block.operations)
    }

    /// [`Self::encode_wal_frame`] of a block still in parts.
    fn encode_wal_parts(
        &self,
        block_hash: B256,
        parent_hash: B256,
        root: B256,
        operations: &[QmdbOperation],
    ) -> Result<Option<Vec<u8>>, Gov5QmdbStateRootError> {
        if self.persistence_path.is_none() {
            return Ok(None);
        }
        #[cfg(test)]
        {
            let mut fault = self.wal_fault.lock().unwrap();
            if matches!(*fault, Some(WalFault::FailEncode)) {
                *fault = None;
                return Err(Gov5QmdbStateRootError::Persistence(
                    "injected QMDB WAL encoding failure".to_owned(),
                ));
            }
        }
        let block = StoredQmdbBlockRef {
            parent_hash,
            root,
            operations,
        };
        let payload = bincode::serialize(&PersistedQmdbWalRecordRef { block_hash, block })
            .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
        if payload.len() > QMDB_WAL_MAX_RECORD_BYTES {
            return Err(Gov5QmdbStateRootError::Persistence(format!(
                "QMDB WAL record is {} bytes, exceeding {}",
                payload.len(),
                QMDB_WAL_MAX_RECORD_BYTES
            )));
        }
        let payload_len = u32::try_from(payload.len()).map_err(|_| {
            Gov5QmdbStateRootError::Persistence("QMDB WAL record exceeds u32 length".into())
        })?;
        let checksum = blake3::hash(&payload);
        let mut frame = Vec::with_capacity(4 + payload.len() + QMDB_WAL_CHECKSUM_BYTES);
        frame.extend_from_slice(&payload_len.to_le_bytes());
        frame.extend_from_slice(&payload);
        frame.extend_from_slice(checksum.as_bytes());
        Ok(Some(frame))
    }

    /// Append one framed record through the persistent handle and make it
    /// durable.
    ///
    /// Durability uses `sync_data` (`fdatasync`) rather than `sync_all`. The
    /// append only extends the file, and POSIX requires `fdatasync` to flush
    /// every piece of metadata needed to read the written data back, which
    /// includes the new size: both ext4 and XFS journal a size extension as
    /// part of `fdatasync`, and only timestamps and similar bookkeeping are
    /// left behind. The directory entry of a freshly created WAL is made
    /// durable once, in [`open_wal_file`], so a first append after open needs
    /// no `sync_all` either.
    ///
    /// A failed or torn write is rolled back to the previous length. If that
    /// rollback itself fails the handle is poisoned and every later commit is
    /// refused, because `len` would no longer describe the file.
    fn append_wal_frame(&self, frame: &[u8]) -> Result<u64, Gov5QmdbStateRootError> {
        let mut guard = self
            .wal
            .lock()
            .map_err(|_| Gov5QmdbStateRootError::LockPoisoned)?;
        let Some(wal) = guard.as_mut() else {
            return Err(Gov5QmdbStateRootError::Persistence(
                "QMDB WAL handle is missing".into(),
            ));
        };
        if let Some(reason) = &wal.poisoned {
            return Err(Gov5QmdbStateRootError::Persistence(format!(
                "QMDB WAL refuses appends after a failed rollback: {reason}"
            )));
        }
        #[cfg(test)]
        let (injected, fail_rollback) = self.apply_wal_fault(wal, frame);
        #[cfg(not(test))]
        let (injected, fail_rollback): (Option<std::io::Error>, bool) = (None, false);
        let write_result = match injected {
            Some(error) => Err(error),
            None => wal.file.write_all(frame).and_then(|()| {
                let fsync_started = std::time::Instant::now();
                let synced = wal.file.sync_data();
                metrics::histogram!("n42_qmdb_wal_fsync_ms")
                    .record(fsync_started.elapsed().as_secs_f64() * 1_000.0);
                synced
            }),
        };
        if let Err(error) = write_result {
            let rollback = if fail_rollback {
                Err(std::io::Error::other("injected QMDB WAL rollback failure"))
            } else {
                wal.file.set_len(wal.len).and_then(|()| wal.file.sync_all())
            };
            if let Err(rollback_error) = rollback {
                let reason = format!(
                    "append failed ({error}) and rollback to {} bytes failed ({rollback_error})",
                    wal.len
                );
                metrics::counter!("n42_qmdb_wal_poisoned_total").increment(1);
                tracing::error!(target: "n42::qmdb", %reason, "QMDB WAL poisoned; refusing further commits until restart");
                wal.poisoned = Some(reason.clone());
                return Err(Gov5QmdbStateRootError::Persistence(reason));
            }
            return Err(Gov5QmdbStateRootError::Persistence(error.to_string()));
        }
        let offset = wal.len;
        wal.len = wal.len.saturating_add(frame.len() as u64);
        Ok(offset)
    }

    #[cfg(test)]
    fn apply_wal_fault(
        &self,
        wal: &mut QmdbWalFile,
        frame: &[u8],
    ) -> (Option<std::io::Error>, bool) {
        let Some(fault) = self.wal_fault.lock().unwrap().take() else {
            return (None, false);
        };
        match fault {
            WalFault::FailEncode => (
                Some(std::io::Error::other("unconsumed WAL encoding fault")),
                false,
            ),
            WalFault::Delay(duration) => {
                std::thread::sleep(duration);
                (None, false)
            }
            WalFault::WaitThenFail(release) => {
                release.wait();
                (
                    Some(std::io::Error::other("injected QMDB WAL barrier failure")),
                    false,
                )
            }
            WalFault::FailWrite | WalFault::FailWriteAndRollback => {
                let _ = wal.file.write_all(&frame[..frame.len() / 2]);
                (
                    Some(std::io::Error::other("injected QMDB WAL write failure")),
                    matches!(fault, WalFault::FailWriteAndRollback),
                )
            }
        }
    }
}

fn write_base_file(
    checkpoint_path: &Path,
    tree: &QmdbLeafTree,
    identity: QmdbBaseIdentity,
    block_number: u64,
    block_hash: B256,
    root: B256,
) -> Result<(), Gov5QmdbStateRootError> {
    let path = base_file_path(checkpoint_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    }
    let tmp = path.with_extension("qmdb.tmp");
    let file = std::fs::File::create(&tmp)
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);
    tree.write_leaf_form_v2(
        &mut writer,
        identity.chain_id,
        &identity.genesis_hash.0,
        block_number,
        &block_hash.0,
        &root.0,
    )?;
    writer
        .into_inner()
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?
        .sync_all()
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    std::fs::rename(&tmp, &path)
        .and_then(|()| n42_jmt::snapshot::sync_parent_directory(&path))
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))
}

/// Checkpoint stem of the rolling export. The tree can sit on an unfinalized
/// side branch or ahead of Reth's durable head, so this copy must never replace
/// the base file a restart opens: a start from it could not reach Reth's head.
fn rolling_checkpoint_path(checkpoint_path: &Path) -> PathBuf {
    let mut rolling = checkpoint_path.as_os_str().to_os_string();
    rolling.push(".rolling");
    PathBuf::from(rolling)
}

/// Whether `base` is a retained block with `base_root` descending from `ancestor`.
fn base_extends_retained_lineage(
    blocks: &HashMap<B256, IndexedQmdbBlock>,
    base: B256,
    base_root: B256,
    ancestor: B256,
) -> bool {
    if blocks
        .get(&base)
        .is_none_or(|block| block.root != base_root)
    {
        return false;
    }
    let mut cursor = base;
    for _ in 0..=blocks.len() {
        if cursor == ancestor {
            return true;
        }
        let Some(block) = blocks.get(&cursor) else {
            return false;
        };
        cursor = block.parent_hash;
    }
    false
}

fn wal_path(checkpoint_path: &Path) -> PathBuf {
    checkpoint_path.with_extension("wal")
}

fn open_wal_file(path: &Path) -> Result<QmdbWalFile, Gov5QmdbStateRootError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    let len = file
        .metadata()
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?
        .len();
    // A newly created WAL is only durable once its directory entry is; sync
    // the directory here, once per open, so per-block appends can rely on
    // `fdatasync` alone.
    n42_jmt::snapshot::sync_parent_directory(path)
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    Ok(QmdbWalFile {
        file,
        len,
        poisoned: None,
    })
}

fn load_wal(
    path: &Path,
    blocks: &mut HashMap<B256, IndexedQmdbBlock>,
) -> Result<(), Gov5QmdbStateRootError> {
    use std::io::{BufReader, ErrorKind, Read};
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Gov5QmdbStateRootError::Persistence(error.to_string())),
    };
    let mut reader = BufReader::with_capacity(128 * 1024, file);
    let source_path = Arc::new(path.to_path_buf());
    let mut offset = 0u64;
    let mut payload = Vec::new();
    loop {
        let mut length = [0; 4];
        // Read one byte first to distinguish clean EOF from a torn length.
        match reader.read_exact(&mut length[..1]) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(Gov5QmdbStateRootError::Persistence(error.to_string())),
        }
        if let Err(error) = reader.read_exact(&mut length[1..]) {
            if error.kind() == ErrorKind::UnexpectedEof {
                truncate_incomplete_wal(path, offset)?;
                break;
            }
            return Err(Gov5QmdbStateRootError::Persistence(error.to_string()));
        }
        let payload_len = u32::from_le_bytes(length) as usize;
        if payload_len > QMDB_WAL_MAX_RECORD_BYTES {
            return Err(Gov5QmdbStateRootError::Persistence(format!(
                "QMDB WAL record at offset {offset} declares invalid length {payload_len}"
            )));
        }
        // Retain at most one bounded frame buffer, not the complete WAL.
        payload
            .try_reserve_exact(payload_len.saturating_sub(payload.len()))
            .map_err(|error| {
                Gov5QmdbStateRootError::Persistence(format!(
                    "QMDB WAL frame allocation failed: {error}"
                ))
            })?;
        payload.resize(payload_len, 0);
        let mut checksum = [0; QMDB_WAL_CHECKSUM_BYTES];
        if let Err(error) = reader
            .read_exact(&mut payload)
            .and_then(|()| reader.read_exact(&mut checksum))
        {
            if error.kind() == ErrorKind::UnexpectedEof {
                truncate_incomplete_wal(path, offset)?;
                break;
            }
            return Err(Gov5QmdbStateRootError::Persistence(error.to_string()));
        }
        if blake3::hash(&payload).as_bytes() != &checksum {
            return Err(Gov5QmdbStateRootError::Persistence(format!(
                "QMDB WAL checksum mismatch at offset {offset}"
            )));
        }
        let record: PersistedQmdbWalRecord = bincode::deserialize(&payload)
            .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
        let indexed = IndexedQmdbBlock {
            parent_hash: record.block.parent_hash,
            root: record.block.root,
            operations: record.block.operations.is_empty().then(Vec::new),
            wal: Some(QmdbWalLocation {
                path: source_path.clone(),
                offset,
                payload_len: payload_len as u32,
                checksum,
            }),
        };
        match blocks.entry(record.block_hash) {
            std::collections::hash_map::Entry::Occupied(mut existing) => {
                if existing.get().parent_hash != record.block.parent_hash
                    || existing.get().root != record.block.root
                    || existing.get().operations(record.block_hash)?.as_ref()
                        != record.block.operations
                {
                    return Err(Gov5QmdbStateRootError::Persistence(format!(
                        "QMDB WAL redefines block {}",
                        record.block_hash
                    )));
                }
                existing.insert(indexed);
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(indexed);
            }
        }
        offset = offset
            .checked_add(4 + payload_len as u64 + QMDB_WAL_CHECKSUM_BYTES as u64)
            .ok_or_else(|| {
                Gov5QmdbStateRootError::Persistence("QMDB WAL frame length overflow".into())
            })?;
    }
    Ok(())
}

fn truncate_incomplete_wal(path: &Path, valid_len: u64) -> Result<(), Gov5QmdbStateRootError> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| {
            file.set_len(valid_len)?;
            file.sync_all()
        })
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))
}

fn qualification_abort_at(point: &str) {
    if std::env::var("N42_QUALIFICATION_ABORT_AT").ok().as_deref() == Some(point) {
        eprintln!("N42_QUALIFICATION_ABORT_AT={point}: aborting after durable boundary");
        std::process::abort();
    }
}

/// Replays every retained block and checks each stored root. Parent-before-child
/// traversal uses the same bounded undo/base replay path as live branch moves,
/// rather than retaining one undo per ancestor until traversal finishes. Blocks that do
/// not descend from the base (retained below a base that has since moved
/// forward) are dropped from `blocks` with a warning; a block whose ancestry
/// is missing or cyclic is an error. The tree is left at the base.
fn validate_persisted_blocks(
    store: &Gov5QmdbStateRootStore,
    state: &mut QmdbBranchState,
) -> Result<(), Gov5QmdbStateRootError> {
    let base_block_hash = store.base_block_hash;
    let max_replay_depth = store.max_replay_depth;
    if state.blocks.contains_key(&base_block_hash) {
        return Err(Gov5QmdbStateRootError::ConflictingBlock {
            block_hash: base_block_hash,
        });
    }
    let mut children: HashMap<B256, Vec<B256>> = HashMap::new();
    for (hash, block) in &state.blocks {
        children.entry(block.parent_hash).or_default().push(*hash);
    }
    let mut validated: HashSet<B256> = HashSet::with_capacity(state.blocks.len());
    let mut pending: Vec<_> = children
        .remove(&base_block_hash)
        .unwrap_or_default()
        .into_iter()
        .map(|hash| (hash, 1usize))
        .collect();
    while let Some((child, depth)) = pending.pop() {
        // Candidate computation replays the parent and then applies the
        // child's operations, so a stored child may be one level beyond the
        // parent replay bound.
        if depth > max_replay_depth.saturating_add(1) {
            return Err(Gov5QmdbStateRootError::Persistence(format!(
                "QMDB block {child} exceeds replay depth {max_replay_depth}"
            )));
        }
        let parent = state.blocks[&child].parent_hash;
        store.move_tree_to(state, parent)?;
        let block = &state.blocks[&child];
        let operations = block.operations(child)?;
        let (root, undo) = state.tree.apply_sorted_ops_recorded_borrowed(&operations)?;
        let root = B256::from(root);
        if root != block.root {
            return Err(Gov5QmdbStateRootError::Persistence(format!(
                "QMDB stored root diverged for block {child}: got {root}, stored {}",
                block.root
            )));
        }
        drop(operations);
        Gov5QmdbStateRootStore::push_applied(state, child, parent, undo);
        debug_assert_eq!(state.tree_depth, depth);
        validated.insert(child);
        let next_depth = depth.checked_add(1).ok_or_else(|| {
            Gov5QmdbStateRootError::Persistence("QMDB ancestry depth overflow".into())
        })?;
        pending.extend(
            children
                .remove(&child)
                .unwrap_or_default()
                .into_iter()
                .map(|hash| (hash, next_depth)),
        );
    }
    store.move_tree_to(state, base_block_hash)?;
    let blocks = &mut state.blocks;
    if validated.len() != blocks.len() {
        // Anything not reached from the base: below a base that moved on
        // (harmless, dropped) or an orphan/cycle (refused).
        let unreachable: Vec<B256> = blocks
            .keys()
            .filter(|hash| !validated.contains(*hash))
            .copied()
            .collect();
        let orphaned = unreachable
            .iter()
            .filter(|hash| {
                let mut cursor = **hash;
                let mut steps = 0usize;
                loop {
                    let Some(block) = blocks.get(&cursor) else {
                        // Ancestry leaves the retained set without reaching
                        // the base: below the base, or truly missing. A block
                        // below the base has an ancestor chain that ends at a
                        // hash we never retained; treat as droppable.
                        return false;
                    };
                    if block.parent_hash == base_block_hash {
                        return true;
                    }
                    cursor = block.parent_hash;
                    steps += 1;
                    if steps > max_replay_depth {
                        return true;
                    }
                }
            })
            .count();
        if orphaned > 0 {
            return Err(Gov5QmdbStateRootError::Persistence(format!(
                "{orphaned} retained QMDB blocks have missing or cyclic ancestry"
            )));
        }
        tracing::warn!(
            target: "n42::qmdb",
            dropped = unreachable.len(),
            "dropping retained QMDB blocks below the current base"
        );
        for hash in unreachable {
            blocks.remove(&hash);
        }
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), Gov5QmdbStateRootError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    }
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))?;
    std::fs::rename(&tmp, path)
        .and_then(|()| n42_jmt::snapshot::sync_parent_directory(path))
        .map_err(|error| Gov5QmdbStateRootError::Persistence(error.to_string()))
}

/// Reth 2.4.1 Engine Tree strategy that replaces only state-root computation. Execution itself,
/// receipt validation, gas accounting, and Reth's final header-root comparison remain mandatory.
#[derive(Debug, Clone)]
pub struct Gov5QmdbStateRootStrategy {
    store: Arc<Gov5QmdbStateRootStore>,
    /// The chain's fork schedule: a Prague block writes the system caller's
    /// leaf (see [`crate::qmdb_state::with_gov5_prague_system_caller`]).
    chain_spec: Option<Arc<reth_chainspec::ChainSpec>>,
}

impl Gov5QmdbStateRootStrategy {
    pub const fn new(store: Arc<Gov5QmdbStateRootStore>) -> Self {
        Self {
            store,
            chain_spec: None,
        }
    }

    /// Decides Prague per block; without a chain spec no block is Prague.
    pub fn with_chain_spec(mut self, chain_spec: Arc<reth_chainspec::ChainSpec>) -> Self {
        self.chain_spec = Some(chain_spec);
        self
    }
}

impl<P, Evm> StateRootStrategy<N42Primitives, P, Evm> for Gov5QmdbStateRootStrategy
where
    Evm: ConfigureEvm<Primitives = N42Primitives>,
{
    fn supports_cached_output(&self) -> bool {
        true
    }

    fn prepare(
        &self,
        ctx: StateRootJobContext<'_, N42Primitives, P, Evm>,
    ) -> ProviderResult<PreparedStateRootJob<N42Primitives>> {
        Ok(PreparedStateRootJob::new(
            Box::new(Gov5QmdbStateRootJob {
                store: self.store.clone(),
                chain_spec: self.chain_spec.clone(),
                env_key: n42_execution::restored_slots_env_key(reth_evm::EvmEnv::block_env(
                    &ctx.env().evm_env,
                )),
            }),
            None,
        ))
    }
}

/// Whether an import commits the builder's operations for the same execution
/// instead of deriving them again (`N42_QMDB_ADOPT_BUILT=1`).
fn adopt_built_operations() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_QMDB_ADOPT_BUILT").is_ok_and(|v| v == "1"))
}

/// Records the store commit's share of the root job when dropped.
struct CommitStageTimer(std::time::Instant);

impl Drop for CommitStageTimer {
    fn drop(&mut self) {
        metrics::histogram!("n42_qmdb_root_job_ms", "stage" => "commit")
            .record(self.0.elapsed().as_secs_f64() * 1000.0);
    }
}

#[derive(Debug)]
struct Gov5QmdbStateRootJob {
    store: Arc<Gov5QmdbStateRootStore>,
    chain_spec: Option<Arc<reth_chainspec::ChainSpec>>,
    env_key: B256,
}

impl StateRootJob<N42Primitives> for Gov5QmdbStateRootJob {
    fn name(&self) -> &'static str {
        "gov5-qmdb"
    }

    fn finish(
        &mut self,
        block: &RecoveredBlock<n42_tx_types::Block>,
        output: Arc<BlockExecutionOutput<Receipt>>,
        _hashed_state: &LazyHashedPostState,
    ) -> ProviderResult<StateRootJobOutcome> {
        // gov5 rewrites every slot the block's journal marked dirty, including
        // one changed and restored within the block, which is dropped from
        // the bundle; the executor wrapper recorded those for this block.
        let key_started = std::time::Instant::now();
        let key = crate::import_keys::key_for(block, self.env_key);
        metrics::histogram!("n42_qmdb_root_job_ms", "stage" => "key")
            .record(key_started.elapsed().as_secs_f64() * 1000.0);
        // Perf: a loaded block's key, beside its other per-block stage lines.
        if block.body().transactions.len() >= 10_000 {
            tracing::info!(
                target: "n42::qmdb",
                block = block.number,
                key_ms = key_started.elapsed().as_secs_f64() * 1000.0,
                "N42_QMDB_KEY: registry key ready"
            );
        }
        if let Some(depth) = self.deferred_depth(block) {
            return self.finish_deferred(block, &output, key, depth);
        }
        // The builder derived this exact execution's operations already; the
        // key names its parent, environment and ordered transactions.
        if adopt_built_operations() {
            let started = std::time::Instant::now();
            let adopted = self.store.commit_bound_candidate(
                block.parent_hash,
                block.hash(),
                block.state_root,
                key,
            );
            let root = match adopted {
                Ok(Some(root)) => Some(root),
                Ok(None) => None,
                Err(Gov5QmdbStateRootError::RootMismatch { got, .. }) => Some(got),
                Err(error) => return Err(ProviderError::other(error)),
            };
            if let Some(root) = root {
                metrics::histogram!("n42_qmdb_root_job_ms", "stage" => "bound_commit")
                    .record(started.elapsed().as_secs_f64() * 1000.0);
                return Ok(StateRootJobOutcome::new(
                    root,
                    Arc::new(TrieUpdates::default()),
                ));
            }
        }
        let operations = self.sorted_operations(block, &output, key);
        let commit_started = std::time::Instant::now();
        let _commit_time = CommitStageTimer(commit_started);
        let root = match self.store.compute_and_commit(
            block.parent_hash,
            block.hash(),
            block.state_root,
            operations,
        ) {
            Ok(root) => root,
            // Return the independently computed root so Reth classifies the payload as
            // deterministically Invalid through its normal BodyStateRootDiff path. The store did
            // not publish the mismatching candidate.
            Err(Gov5QmdbStateRootError::RootMismatch { got, .. }) => got,
            Err(error) => return Err(ProviderError::other(error)),
        };
        Ok(StateRootJobOutcome::new(
            root,
            Arc::new(TrieUpdates::default()),
        ))
    }
}

impl Gov5QmdbStateRootJob {
    /// The block's QMDB operations, sorted by key.
    fn sorted_operations(
        &self,
        block: &RecoveredBlock<n42_tx_types::Block>,
        output: &BlockExecutionOutput<Receipt>,
        key: B256,
    ) -> Vec<QmdbOperation> {
        let derive_started = std::time::Instant::now();
        let restored = n42_execution::restored_slots_for(key).unwrap_or_default();
        let mut operations = match self.chain_spec.as_ref() {
            Some(chain_spec) => crate::qmdb_state::gov5_block_operations(
                &output.state,
                &restored,
                chain_spec,
                block.timestamp,
            ),
            None => gov5_qmdb_operations_with_restored(&output.state, &restored),
        };
        metrics::histogram!("n42_qmdb_root_job_ms", "stage" => "derive")
            .record(derive_started.elapsed().as_secs_f64() * 1000.0);
        if std::env::var_os("N42_QMDB_DEBUG_ROOT").is_some() {
            eprintln!(
                "DEBUG QMDB block={} operations={}",
                block.number,
                operations.len()
            );
            for op in &operations {
                eprintln!(
                    "DEBUG QMDB key={} value={:?}",
                    hex::encode(op.key),
                    op.value.as_ref().map(hex::encode)
                );
            }
        }
        // `gov5_block_operations` added the system caller's leaf where the
        // chain writes it; without a chain spec no block is Prague.
        if std::env::var_os("N42_QMDB_TRACE_OPERATIONS").is_some() {
            for operation in &operations {
                tracing::info!(
                    target: "n42::qmdb",
                    block = block.number,
                    key = %B256::from(operation.key),
                    value = operation.value.as_ref().map(hex::encode).as_deref().unwrap_or("<delete>"),
                    "QMDB execution mutation"
                );
            }
        }
        // Sort our existing buffer before entering the store lock. The tree
        // borrows it; WAL and read-view publication retain the same operations.
        let sort_started = std::time::Instant::now();
        rayon::slice::ParallelSliceMut::par_sort_unstable_by_key(
            operations.as_mut_slice(),
            |operation| operation.key,
        );
        metrics::histogram!("n42_qmdb_root_job_ms", "stage" => "sort")
            .record(sort_started.elapsed().as_secs_f64() * 1000.0);
        // Perf (12-16, follower root): a loaded block's derive and sort.
        if operations.len() >= 10_000 {
            tracing::info!(
                target: "n42::qmdb",
                block = block.number,
                operations = operations.len(),
                derive_ms = sort_started.duration_since(derive_started).as_secs_f64() * 1000.0,
                sort_ms = sort_started.elapsed().as_secs_f64() * 1000.0,
                "N42_QMDB_JOB_STAGES: operations derived"
            );
        }
        operations
    }

    /// The deferred-execution depth of `block`'s header: Profile 1 (A10),
    /// whose headers carry a slot number, is depth 1. `None` for a header
    /// that commits its own result.
    fn deferred_depth(&self, block: &RecoveredBlock<n42_tx_types::Block>) -> Option<u64> {
        let chain_spec = self.chain_spec.as_ref()?;
        (block.slot_number.is_some()
            && n42_chainspec::profile1::genesis_declares_profile(
                reth_chainspec::EthChainSpec::genesis(chain_spec.as_ref()),
            ))
        .then_some(1)
    }

    /// Deferred import validation (`deferred-execution-design.md` 3.2a):
    /// the header's five carried fields must be this node's result for its
    /// depth-`depth` ancestor (`n42_consensus::deferred_depth`), by hash.
    ///
    /// - The ancestor's result is not filed here: a provider error, which
    ///   reth neither caches nor reports as Invalid; the import is retried
    ///   once the parent is executed.
    /// - The fields differ: nothing is committed and the job returns a root
    ///   other than the header's, so reth marks the block Invalid through
    ///   its BodyStateRootDiff path. The field that differs is logged.
    /// - They match: the block's operations are committed under the root
    ///   they give, the block's own five fields are filed under its hash,
    ///   and the header's root is returned.
    fn finish_deferred(
        &self,
        block: &RecoveredBlock<n42_tx_types::Block>,
        output: &BlockExecutionOutput<Receipt>,
        key: B256,
        depth: u64,
    ) -> ProviderResult<StateRootJobOutcome> {
        use n42_consensus::deferred_depth::{CarriedError, ParentLink, expected_fields};
        let carried = n42_consensus::ExecutedFields::carried_by(block.header());
        let Some(parent_fields) = n42_consensus::executed_fields(&block.parent_hash) else {
            metrics::counter!("n42_deferred_import_total", "outcome" => "parent_unknown")
                .increment(1);
            return Err(ProviderError::other(Gov5QmdbStateRootError::Persistence(format!(
                "deferred execution: the result of parent {} of block {} is not known here",
                block.parent_hash,
                block.hash()
            ))));
        };
        let link = ParentLink {
            number: block.number.saturating_sub(1),
            hash: block.parent_hash,
            // Read at depth 2 only; this chain runs depth 1.
            parent_hash: B256::ZERO,
        };
        let expected = match expected_fields(&link, depth, parent_fields, |hash| {
            n42_consensus::executed_fields(hash)
        }) {
            Ok(expected) => expected,
            Err(CarriedError::AncestorUnknown(ancestor)) => {
                metrics::counter!("n42_deferred_import_total", "outcome" => "parent_unknown")
                    .increment(1);
                return Err(ProviderError::other(Gov5QmdbStateRootError::Persistence(
                    format!("deferred execution: the result of {ancestor} is not known here"),
                )));
            }
            Err(error) => {
                return Err(ProviderError::other(Gov5QmdbStateRootError::Persistence(
                    error.to_string(),
                )));
            }
        };
        if let Some(field) = carried.first_difference(&expected) {
            metrics::counter!("n42_deferred_import_total", "outcome" => "refused").increment(1);
            tracing::error!(
                target: "n42::qmdb",
                block = block.number,
                block_hash = %block.hash(),
                parent_hash = %block.parent_hash,
                field,
                carried = ?carried,
                expected = ?expected,
                "REJECTING block: its deferred execution fields are not this node's result for its parent"
            );
            // The cross-client divergence line beside it (P1 draft 13.2):
            // the proposal's view and leader when the consensus side noted
            // them for this hash, `unknown` on range sync.
            n42_consensus::log_deferred_mismatch(
                &n42_consensus::MismatchSite::of_header(
                    block.header(),
                    block.hash(),
                    n42_consensus::proposal_context(&block.hash()),
                ),
                &carried,
                &expected,
            );
            // Kept for E12: a commit of this block is a deferred-execution fault.
            n42_consensus::record_carried_mismatch(
                block.hash(),
                n42_consensus::CarriedMismatch {
                    parent: block.parent_hash,
                    field,
                    carried,
                    expected,
                },
            );
            // Any root but the header's: reth refuses through BodyStateRootDiff.
            let mut refused = block.state_root;
            refused.0[31] ^= 0x01;
            return Ok(StateRootJobOutcome::new(refused, Arc::new(TrieUpdates::default())));
        }
        let operations = self.sorted_operations(block, output, key);
        let commit_started = std::time::Instant::now();
        let _commit_time = CommitStageTimer(commit_started);
        let own_root = self
            .store
            .compute_and_commit_own(block.parent_hash, block.hash(), operations)
            .map_err(ProviderError::other)?;
        let result = &output.result;
        let own = n42_consensus::ExecutedFields {
            state_root: own_root,
            receipts_root: n42_consensus::gov5_native_receipts_root(&result.receipts),
            logs_bloom: result.receipts.iter().fold(
                alloy_primitives::Bloom::ZERO,
                |bloom, receipt| bloom | alloy_consensus::TxReceipt::bloom(receipt),
            ),
            // The block's gas as execution reports it (EIP-8037
            // max(regular, state)), not the receipts' cumulative.
            gas_used: result.gas_used,
            requests_hash: result.requests.requests_hash(),
        };
        n42_consensus::remember_executed_fields(block.hash(), own)
            .map_err(|error| ProviderError::other(Gov5QmdbStateRootError::Persistence(error.to_string())))?;
        metrics::counter!("n42_deferred_import_total", "outcome" => "filed").increment(1);
        Ok(StateRootJobOutcome::new(
            block.state_root,
            Arc::new(TrieUpdates::default()),
        ))
    }
}

/// Engine-tree validator builder that installs the QMDB strategy only when an authenticated base
/// store was explicitly supplied. With `None`, it returns Reth's stock validator unchanged.
/// Accepts the proposer's state root without recomputing it.
///
/// Used only for a member whose QMDB forest cannot be rebuilt locally yet
/// (chain 94's 63 million-slot log is larger than the portable snapshot
/// format carries). Transactions, receipts, gas and rewards are still fully
/// executed and checked; the state root alone is taken on trust, and the
/// node says so at startup.
#[derive(Debug, Clone, Copy, Default)]
pub struct Gov5TrustedStateRootStrategy;

impl<P, Evm> StateRootStrategy<N42Primitives, P, Evm> for Gov5TrustedStateRootStrategy
where
    Evm: ConfigureEvm<Primitives = N42Primitives>,
{
    fn supports_cached_output(&self) -> bool {
        true
    }

    fn prepare(
        &self,
        _ctx: StateRootJobContext<'_, N42Primitives, P, Evm>,
    ) -> ProviderResult<PreparedStateRootJob<N42Primitives>> {
        Ok(PreparedStateRootJob::new(
            Box::new(Gov5TrustedStateRootJob),
            None,
        ))
    }
}

#[derive(Debug)]
struct Gov5TrustedStateRootJob;

impl StateRootJob<N42Primitives> for Gov5TrustedStateRootJob {
    fn name(&self) -> &'static str {
        "gov5-trusted"
    }

    fn finish(
        &mut self,
        block: &RecoveredBlock<n42_tx_types::Block>,
        _output: Arc<BlockExecutionOutput<Receipt>>,
        _hashed_state: &LazyHashedPostState,
    ) -> ProviderResult<StateRootJobOutcome> {
        metrics::counter!("n42_qmdb_trusted_state_roots_total").increment(1);
        Ok(StateRootJobOutcome::new(
            block.state_root,
            Arc::new(TrieUpdates::default()),
        ))
    }
}

#[derive(Clone)]
pub struct N42EngineTreeValidatorBuilder {
    inner: BasicEngineValidatorBuilder<N42EngineValidatorBuilder>,
    qmdb_store: Option<Arc<Gov5QmdbStateRootStore>>,
    trusted_state_root: bool,
    eof_guard: bool,
}

impl std::fmt::Debug for N42EngineTreeValidatorBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("N42EngineTreeValidatorBuilder")
            .field("inner", &self.inner)
            .field("has_qmdb_store", &self.qmdb_store.is_some())
            .field("trusted_state_root", &self.trusted_state_root)
            .field("eof_guard", &self.eof_guard)
            .finish()
    }
}

impl N42EngineTreeValidatorBuilder {
    pub const fn new(
        payload_validator: N42EngineValidatorBuilder,
        qmdb_store: Option<Arc<Gov5QmdbStateRootStore>>,
    ) -> Self {
        Self {
            inner: BasicEngineValidatorBuilder::new(payload_validator),
            qmdb_store,
            trusted_state_root: false,
            eof_guard: false,
        }
    }

    /// Refuse every executed block that carries EOF code; see [`crate::eof_guard`].
    /// Only the gov5 strategies are wrapped: reth's default job carries execution
    /// hooks a wrapper cannot re-attach, and on a standard chain reth's own rules apply.
    pub const fn with_eof_guard(mut self, enabled: bool) -> Self {
        self.eof_guard = enabled;
        self
    }

    /// Take proposers' state roots on trust; see [`Gov5TrustedStateRootStrategy`].
    pub const fn with_trusted_state_root(mut self, trusted: bool) -> Self {
        self.trusted_state_root = trusted;
        self
    }
}

impl<Node> EngineValidatorBuilder<Node> for N42EngineTreeValidatorBuilder
where
    Node: FullNodeComponents<Types = N42Node, Evm: ConfigureEngineEvm<ExecutionData>>,
{
    type EngineValidator = BasicEngineValidator<
        Node::Provider,
        Node::Evm,
        N42EngineValidator<reth_chainspec::ChainSpec>,
    >;

    async fn build_tree_validator(
        self,
        ctx: &reth_node_api::AddOnsContext<'_, Node>,
        tree_config: TreeConfig,
        overlay_manager: OverlayManager<N42Primitives>,
    ) -> eyre::Result<Self::EngineValidator> {
        let validator = self
            .inner
            .build_tree_validator(ctx, tree_config, overlay_manager)
            .await?;
        let guard = |strategy: Arc<dyn StateRootStrategy<N42Primitives, Node::Provider, Node::Evm>>| -> Arc<dyn StateRootStrategy<N42Primitives, Node::Provider, Node::Evm>> {
            if self.eof_guard {
                Arc::new(crate::eof_guard::EofGuardedStateRootStrategy::new(strategy))
            } else {
                strategy
            }
        };
        let Some(store) = self.qmdb_store else {
            if self.trusted_state_root {
                return Ok(validator
                    .with_state_root_strategy(guard(Arc::new(Gov5TrustedStateRootStrategy))));
            }
            if self.eof_guard {
                tracing::warn!(
                    target: "n42::eof_guard",
                    "EOF guard requested without a gov5 state-root strategy: imported blocks are not screened for EOF code"
                );
            }
            return Ok(validator);
        };
        let strategy =
            Gov5QmdbStateRootStrategy::new(store).with_chain_spec(ctx.config.chain.clone());
        Ok(validator.with_state_root_strategy(guard(Arc::new(strategy))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operation(key: u8, value: u8) -> QmdbOperation {
        QmdbOperation {
            key: [key; 32],
            value: Some(vec![value]),
        }
    }

    fn store() -> (Gov5QmdbStateRootStore, QmdbSnapshot) {
        let mut base = QmdbCompatTree::new();
        base.set([1; 32], vec![1]);
        let snapshot = base.snapshot();
        (
            Gov5QmdbStateRootStore::new(
                B256::repeat_byte(0x10),
                B256::from(base.root()),
                snapshot.clone(),
            )
            .unwrap(),
            snapshot,
        )
    }

    fn expected_root(snapshot: &QmdbSnapshot, blocks: &[Vec<QmdbOperation>]) -> B256 {
        let mut tree = QmdbCompatTree::from_snapshot(snapshot).unwrap();
        for operations in blocks {
            tree.apply_sorted_ops(operations.iter().cloned()).unwrap();
        }
        B256::from(tree.root())
    }

    fn read_overlap_counts(snapshotter: &metrics_util::debugging::Snapshotter) -> (u64, u64) {
        // DebuggingRecorder snapshots drain counters; collect both outcomes once.
        let mut counts = (0, 0);
        for (key, _, _, value) in snapshotter.snapshot().into_vec() {
            if key.key().name() != "n42_qmdb_read_view_overlap_total" {
                continue;
            }
            if let metrics_util::debugging::DebugValue::Counter(count) = value {
                for label in key.key().labels().filter(|label| label.key() == "outcome") {
                    match label.value() {
                        "joined" => counts.0 = count,
                        "spawn_failed" => counts.1 = count,
                        _ => {}
                    }
                }
            }
        }
        counts
    }

    fn read_overlap_operations(round: u8) -> Vec<QmdbOperation> {
        (0u64..8192)
            .map(|n| QmdbOperation {
                key: *blake3::hash(&n.to_le_bytes()).as_bytes(),
                value: (!n.is_multiple_of(5)).then(|| vec![round; (n % 81) as usize]),
            })
            .collect()
    }

    #[test]
    fn overlapping_read_views_preserve_siblings_and_fallbacks() {
        use metrics_util::debugging::DebuggingRecorder;
        for mode in [
            "parallel",
            "serial",
            "spawn_failure",
            "missing_view",
            "prepared",
            "small",
        ] {
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let (store, snapshot) = store();
            store
                .read_overlap
                .store(mode != "serial", Ordering::Relaxed);
            store
                .read_spawn_failure
                .store(mode == "spawn_failure", Ordering::Relaxed);
            store
                .enable_read_views(std::num::NonZeroUsize::new(3).unwrap())
                .unwrap();
            let base = store.base_block_hash();
            let pinned = store.prepare_read_view(base).unwrap().unwrap();
            if mode == "missing_view" {
                let mut cache = store.read_views.write().unwrap();
                let cache = cache.as_mut().unwrap();
                cache.views.clear();
                cache.order.clear();
                cache.logical_bytes = 0;
            }
            let mut old = None;
            for round in 1..=2 {
                let mut ops = read_overlap_operations(round);
                if mode == "small" {
                    ops.remove(0);
                    ops.truncate(1);
                }
                let root = expected_root(&snapshot, std::slice::from_ref(&ops));
                let hash = B256::repeat_byte(0x40 + round);
                if mode == "prepared" {
                    assert_eq!(store.prepare_candidate(base, ops.clone()).unwrap(), root);
                }
                assert_eq!(
                    store
                        .compute_and_commit(base, hash, root, ops.clone())
                        .unwrap(),
                    root
                );
                let view = store.read_view_for(hash).unwrap().unwrap();
                assert_eq!(view.block_hash(), hash);
                assert_eq!(view.root(), root);
                assert_eq!(view.value(&[1; 32]), Some(&[1][..]));
                for op in &ops {
                    assert_eq!(view.value(&op.key), op.value.as_deref());
                }
                assert_eq!(pinned.block_hash(), base);
                assert_eq!(pinned.value(&[1; 32]), Some(&[1][..]));
                for op in &ops {
                    assert_eq!(pinned.value(&op.key), None);
                }
                if let Some(previous) = old {
                    let previous: Arc<QmdbReadView> = previous;
                    for op in &ops {
                        let want = op.value.as_ref().map(|v| vec![1; v.len()]);
                        assert_eq!(previous.value(&op.key), want.as_deref());
                    }
                }
                old = Some(view);
            }
            let eligible = QmdbReadView::supports_parallel_updates(8192);
            let counts = read_overlap_counts(&snapshotter);
            assert_eq!(
                counts.0,
                if mode == "parallel" && eligible { 2 } else { 0 },
                "{mode}"
            );
            assert_eq!(
                counts.1,
                if mode == "spawn_failure" && eligible {
                    2
                } else {
                    0
                },
                "{mode}"
            );
        }
    }

    #[test]
    fn overlapping_read_view_errors_never_publish_and_can_retry() {
        use metrics_util::debugging::DebuggingRecorder;
        let mut logs = Vec::new();
        for (failure, framed_ahead) in ["root", "duplicate", "missing_parent", "encode", "write"]
            .into_iter()
            .flat_map(|failure| [(failure, false), (failure, true)])
        {
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let (base_store, snapshot) = store();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("read-overlap.bin");
            let store = persistent_store(&base_store, &snapshot, &path);
            store.frame_overlap.store(framed_ahead, Ordering::Relaxed);
            let wal_len = || std::fs::metadata(wal_path(&path)).unwrap().len();
            let empty_wal = wal_len();
            let base = store.base_block_hash();
            store
                .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
                .unwrap();
            let pinned = store.prepare_read_view(base).unwrap().unwrap();
            let good = read_overlap_operations(9);
            let root = expected_root(&snapshot, std::slice::from_ref(&good));
            let hash = B256::repeat_byte(0x61);
            let mut bad = good.clone();
            if failure == "duplicate" {
                bad.push(bad[1].clone());
            }
            if failure == "encode" {
                store.inject_wal_fault(WalFault::FailEncode);
            }
            if failure == "write" {
                store.inject_wal_fault(WalFault::FailWrite);
            }
            let parent = if failure == "missing_parent" {
                B256::repeat_byte(0xee)
            } else {
                base
            };
            let expected = if failure == "root" { B256::ZERO } else { root };
            assert!(
                store
                    .compute_and_commit(parent, hash, expected, bad)
                    .is_err(),
                "{failure}"
            );
            assert_eq!(wal_len(), empty_wal, "{failure}: nothing stays in the WAL");
            assert!(!store.contains(hash).unwrap());
            assert!(store.read_view_for(hash).unwrap().is_none());
            assert_eq!(store.state.lock().unwrap().tree_at, base);
            assert_eq!(
                B256::from(store.state.lock().unwrap().tree.root()),
                base_store.base_root()
            );
            let eligible = QmdbReadView::supports_parallel_updates(8192);
            let counts = read_overlap_counts(&snapshotter);
            assert_eq!(
                counts.0,
                u64::from(eligible && failure != "missing_parent"),
                "{failure}"
            );
            assert_eq!(
                store
                    .compute_and_commit(base, hash, root, good.clone())
                    .unwrap(),
                root
            );
            let view = store.read_view_for(hash).unwrap().unwrap();
            for op in &good {
                assert_eq!(view.value(&op.key), op.value.as_deref());
                assert_eq!(pinned.value(&op.key), None);
            }
            drop(store);
            logs.push(std::fs::read(wal_path(&path)).unwrap());
            let reopened = persistent_store(&base_store, &snapshot, &path);
            assert_eq!(reopened.root_for(hash).unwrap(), Some(root));
            let recovered = reopened.prepare_read_view(hash).unwrap().unwrap();
            for op in &good {
                assert_eq!(recovered.value(&op.key), op.value.as_deref());
            }
        }
        assert!(logs[0].len() > 8192);
        assert!(
            logs.iter().all(|log| *log == logs[0]),
            "a frame made ahead is the frame made in place"
        );
    }

    #[test]
    fn bound_candidate_commits_only_for_its_own_execution() {
        let (store, snapshot) = store();
        let parent = store.base_block_hash();
        let ops = vec![operation(1, 9), operation(2, 8)];
        let root = expected_root(&snapshot, std::slice::from_ref(&ops));
        let binding = B256::repeat_byte(0x71);
        let hash = B256::repeat_byte(0x42);
        assert_eq!(
            store
                .prepare_bound_candidate(parent, ops.clone(), binding)
                .unwrap(),
            root
        );
        // Another execution, or another parent, leaves the candidate alone.
        assert_eq!(
            store
                .commit_bound_candidate(parent, hash, root, B256::repeat_byte(0x72))
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .commit_bound_candidate(hash, hash, root, binding)
                .unwrap(),
            None
        );
        assert!(store.state.lock().unwrap().prepared.is_some());
        // A header naming another root is still refused and nothing is kept.
        assert!(matches!(
            store.commit_bound_candidate(parent, hash, B256::ZERO, binding),
            Err(Gov5QmdbStateRootError::RootMismatch { got, .. }) if got == root
        ));
        assert!(store.state.lock().unwrap().prepared.is_none());
        assert!(!store.contains(hash).unwrap());
        store
            .prepare_bound_candidate(parent, ops.clone(), binding)
            .unwrap();
        assert_eq!(
            store
                .commit_bound_candidate(parent, hash, root, binding)
                .unwrap(),
            Some(root)
        );
        assert_eq!(store.root_for(hash).unwrap(), Some(root));
        // The stored block carries the operations the candidate was built from.
        assert_eq!(
            store.compute_and_commit(parent, hash, root, ops).unwrap(),
            root
        );
    }

    #[test]
    fn prepared_candidate_adopts_only_the_complete_delta_and_checks_header_root() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (store, snapshot) = store();
        let parent = store.base_block_hash();
        store
            .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
            .unwrap();
        let pinned_parent = store.prepare_read_view(parent).unwrap().unwrap();
        let ops = vec![operation(1, 9), operation(2, 8)];
        let root = expected_root(&snapshot, std::slice::from_ref(&ops));
        assert_eq!(store.prepare_candidate(parent, ops.clone()).unwrap(), root);
        assert!(store.state.lock().unwrap().prepared.is_some());
        assert_eq!(pinned_parent.value(&[1; 32]), Some(&[1][..]));
        assert_eq!(
            store
                .prepare_read_view(parent)
                .unwrap()
                .unwrap()
                .value(&[1; 32]),
            Some(&[1][..])
        );
        assert!(store.state.lock().unwrap().prepared.is_some());
        assert_eq!(store.root_for(parent).unwrap(), Some(store.base_root()));
        assert_eq!(store.retained_block_count().unwrap(), 0);
        let hash = B256::repeat_byte(0x41);
        let mut reordered = ops.clone();
        reordered.reverse();
        assert!(
            matches!(store.compute_and_commit(parent, hash, B256::ZERO, reordered),
            Err(Gov5QmdbStateRootError::RootMismatch { got, .. }) if got == root)
        );
        assert!(store.state.lock().unwrap().prepared.is_none());
        assert!(!store.contains(hash).unwrap());
        assert_eq!(
            QmdbCompatTree::from_snapshot(&store.snapshot_for(parent).unwrap().unwrap())
                .unwrap()
                .root(),
            QmdbCompatTree::from_snapshot(&snapshot).unwrap().root()
        );
        store.prepare_candidate(parent, ops.clone()).unwrap();
        assert_eq!(
            store.compute_and_commit(parent, hash, root, ops).unwrap(),
            root
        );
        assert_eq!(store.retained_block_count().unwrap(), 1);
        assert_eq!(
            store.read_view_for(hash).unwrap().unwrap().value(&[1; 32]),
            Some(&[9][..])
        );
        let adopted =
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| {
                    (key.key().name() == "n42_qmdb_prepared_candidates_total"
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "outcome" && label.value() == "adopted"))
                    .then_some(value)
                });
        assert!(matches!(adopted, Some(DebugValue::Counter(2))));
    }

    #[test]
    fn prepared_sibling_parent_and_changed_operations_never_reuse_a_root() {
        let (store, snapshot) = store();
        let base = store.base_block_hash();
        let a = B256::repeat_byte(0x41);
        let b = B256::repeat_byte(0x42);
        let a_ops = vec![operation(1, 2)];
        let b_ops = vec![operation(1, 3)];
        for (hash, ops) in [(a, a_ops.clone()), (b, b_ops.clone())] {
            store
                .compute_and_commit(
                    base,
                    hash,
                    expected_root(&snapshot, std::slice::from_ref(&ops)),
                    ops,
                )
                .unwrap();
        }
        let ops = vec![operation(2, 4)];
        let a_root = store.prepare_candidate(a, ops.clone()).unwrap();
        let b_root = expected_root(&snapshot, &[b_ops.clone(), ops.clone()]);
        assert_ne!(a_root, b_root);
        store
            .compute_and_commit(b, B256::repeat_byte(0x43), b_root, ops)
            .unwrap();
        for (index, incoming) in [
            vec![operation(2, 8)],
            vec![QmdbOperation {
                key: [2; 32],
                value: None,
            }],
            vec![QmdbOperation {
                key: [2; 32],
                value: Some(vec![]),
            }],
        ]
        .into_iter()
        .enumerate()
        {
            store.prepare_candidate(a, vec![operation(2, 7)]).unwrap();
            let expected = expected_root(&snapshot, &[a_ops.clone(), incoming.clone()]);
            store
                .compute_and_commit(a, B256::repeat_byte(0x50 + index as u8), expected, incoming)
                .unwrap();
        }
        store.prepare_candidate(a, vec![operation(2, 7)]).unwrap();
        assert!(matches!(
            store.compute_and_commit(
                a,
                B256::repeat_byte(0x60),
                a_root,
                vec![operation(2, 7), operation(2, 7)]
            ),
            Err(Gov5QmdbStateRootError::InvalidOperations(_))
        ));
        assert_eq!(
            store.compute_candidate(a, &[]).unwrap(),
            expected_root(&snapshot, &[a_ops])
        );
    }

    #[test]
    fn prepared_candidate_is_invisible_to_historical_reads_and_capacity_fallback() {
        for reader in 0..4 {
            let (store, snapshot) = store();
            let base = store.base_block_hash();
            store
                .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
                .unwrap();
            store
                .prepare_candidate(base, vec![operation(1, 9)])
                .unwrap();
            match reader {
                0 => {
                    assert_eq!(
                        QmdbCompatTree::from_snapshot(&store.snapshot_for(base).unwrap().unwrap())
                            .unwrap()
                            .root(),
                        QmdbCompatTree::from_snapshot(&snapshot).unwrap().root()
                    );
                }
                1 => {
                    assert!(
                        store
                            .proof_for(base, [1; 32])
                            .unwrap()
                            .unwrap()
                            .verify_for_key(&store.base_root().0, &[1; 32])
                    );
                }
                2 => {
                    assert_eq!(
                        store
                            .prepare_read_view(base)
                            .unwrap()
                            .unwrap()
                            .value(&[1; 32]),
                        Some(&[1][..])
                    );
                }
                _ => {
                    assert_eq!(store.tree_stats().unwrap().0, 1);
                }
            }
            assert!(store.state.lock().unwrap().prepared.is_none());
        }
        let (store, _) = store();
        let mut value = Vec::with_capacity(1024 * 1024);
        value.push(7);
        let ops = vec![QmdbOperation {
            key: [2; 32],
            value: Some(value),
        }];
        let expected = store
            .compute_candidate(store.base_block_hash(), &ops)
            .unwrap();
        assert_eq!(
            store
                .prepare_candidate_with_limit(store.base_block_hash(), ops, 512 * 1024, None)
                .unwrap(),
            expected
        );
        assert!(store.state.lock().unwrap().prepared.is_none());
        assert_eq!(
            store
                .compute_candidate(store.base_block_hash(), &[])
                .unwrap(),
            store.base_root()
        );
    }

    #[test]
    fn the_prepared_candidate_limit_is_raised_only_on_a_bench_node() {
        let limit = |unsafe_bench: bool, mb: Option<&str>| {
            prepared_candidate_bytes_from(|name| match name {
                "N42_BENCH_UNSAFE" => unsafe_bench.then(|| "1".to_string()),
                "N42_QMDB_PREPARED_MB" => mb.map(str::to_string),
                other => panic!("read {other}"),
            })
        };
        assert_eq!(limit(true, Some("256")), 256 * 1024 * 1024);
        for (unsafe_bench, mb) in [
            (false, Some("256")),
            (true, None),
            (true, Some("8")),
            (true, Some("many")),
            (true, Some("18446744073709551615")),
        ] {
            assert_eq!(limit(unsafe_bench, mb), PREPARED_CANDIDATE_BYTES);
        }
    }

    /// Restart reads whatever `.base.qmdb` holds, as bin/n42-node does.
    fn reopen_from_base_file(
        path: &Path,
    ) -> Result<Gov5QmdbStateRootStore, Gov5QmdbStateRootError> {
        let (tree, header) = Gov5QmdbStateRootStore::read_base_file(&base_file_path(path)).unwrap();
        Gov5QmdbStateRootStore::persistent_from_leaf_tree(
            B256::from(header.block_hash),
            B256::from(header.root),
            tree,
            DEFAULT_QMDB_REPLAY_DEPTH,
            path.to_path_buf(),
        )
    }

    fn commit_chain(store: &Gov5QmdbStateRootStore, snapshot: &QmdbSnapshot) -> Vec<(B256, B256)> {
        let mut parent = store.base_block_hash();
        let mut history = Vec::new();
        let mut chain = Vec::new();
        for byte in 2u8..5 {
            let operations = vec![operation(byte, byte)];
            history.push(operations.clone());
            let hash = B256::repeat_byte(byte + 0x60);
            let root = expected_root(snapshot, &history);
            store
                .compute_and_commit(parent, hash, root, operations)
                .unwrap();
            chain.push((hash, root));
            parent = hash;
        }
        chain
    }

    #[test]
    fn restart_after_a_background_rebase_opens_and_replays_the_chain() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebased.bin");
        let mut store = persistent_store(&base, &snapshot, &path);
        store.write_base_file().unwrap();
        store.rebase_every = 1;
        let chain = commit_chain(&store, &snapshot);
        let started = std::time::Instant::now();
        while store.rebase_in_flight.load(Ordering::Acquire) {
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        drop(store);

        let reopened = reopen_from_base_file(&path).unwrap();
        for (hash, root) in chain {
            assert_eq!(reopened.root_for(hash).unwrap(), Some(root));
        }
    }

    #[test]
    fn rebase_never_exports_a_tip_that_is_not_durable_yet() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending-rolling.bin");
        let mut store = persistent_store(&base, &snapshot, &path);
        store.rebase_every = 1;
        {
            let mut state = store.state.lock().unwrap();
            state.pending_durable = Some(state.tree_at);
        }
        store.maybe_rebase_in_background();
        assert!(!store.rebase_in_flight.load(Ordering::Acquire));
        assert!(!base_file_path(&rolling_checkpoint_path(&path)).exists());
        store.state.lock().unwrap().pending_durable = None;
    }

    /// Datadirs written by earlier releases already hold a moved base file.
    #[test]
    fn restart_accepts_a_base_moved_along_the_retained_lineage() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-moved.bin");
        let store = persistent_store(&base, &snapshot, &path);
        let (tip, tip_root) = *commit_chain(&store, &snapshot).last().unwrap();
        assert_eq!(store.write_base_file().unwrap().unwrap().0, tip);
        drop(store);

        let reopened = reopen_from_base_file(&path).unwrap();
        assert_eq!(reopened.base_block_hash(), tip);
        assert_eq!(reopened.root_for(tip).unwrap(), Some(tip_root));
        let child = B256::repeat_byte(0x7a);
        let operations = vec![operation(9, 9)];
        let child_root = reopened.compute_candidate(tip, &operations).unwrap();
        reopened
            .compute_and_commit(tip, child, child_root, operations)
            .unwrap();
        drop(reopened);

        let reopened = reopen_from_base_file(&path).unwrap();
        assert_eq!(reopened.base_block_hash(), tip);
        assert_eq!(reopened.root_for(child).unwrap(), Some(child_root));
    }

    #[test]
    fn prepared_candidate_is_never_written_into_a_durable_base() {
        for background in [false, true] {
            let (base, snapshot) = store();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("prepared-base.bin");
            let mut store = persistent_store(&base, &snapshot, &path);
            store.rebase_every = 1;
            store
                .prepare_candidate(base.base_block_hash(), vec![operation(1, 9)])
                .unwrap();
            if background {
                store.maybe_rebase_in_background();
                let started = std::time::Instant::now();
                while store.rebase_in_flight.load(Ordering::Acquire) {
                    assert!(started.elapsed() < std::time::Duration::from_secs(5));
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            } else {
                store.write_base_file().unwrap();
            }
            assert!(store.state.lock().unwrap().prepared.is_none());
            let written = if background {
                rolling_checkpoint_path(&path)
            } else {
                path.clone()
            };
            let (mut tree, header) =
                Gov5QmdbStateRootStore::read_base_file(&base_file_path(&written)).unwrap();
            assert_eq!(B256::from(header.block_hash), base.base_block_hash());
            assert_eq!(B256::from(tree.root()), base.base_root());
            assert_eq!(tree.get(&[1; 32]), Some(&[1][..]));
        }
    }

    #[test]
    fn prepared_admission_wal_faults_rollback_and_retry_without_publication() {
        for fault in [WalFault::FailEncode, WalFault::FailWrite] {
            let (base, snapshot) = store();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("prepared-wal.bin");
            let store = persistent_store(&base, &snapshot, &path);
            store
                .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
                .unwrap();
            let ops = vec![operation(1, 9), operation(2, 7)];
            let root = store
                .prepare_candidate(base.base_block_hash(), ops.clone())
                .unwrap();
            let hash = B256::repeat_byte(0x41);
            store.inject_wal_fault(fault);
            assert!(matches!(
                store.compute_and_commit(base.base_block_hash(), hash, root, ops.clone()),
                Err(Gov5QmdbStateRootError::Persistence(_))
            ));
            assert!(!store.contains(hash).unwrap());
            assert!(store.read_view_for(hash).unwrap().is_none());
            assert_eq!(
                QmdbCompatTree::from_snapshot(
                    &store.snapshot_for(base.base_block_hash()).unwrap().unwrap()
                )
                .unwrap()
                .root(),
                QmdbCompatTree::from_snapshot(&snapshot).unwrap().root()
            );
            store
                .prepare_candidate(base.base_block_hash(), ops.clone())
                .unwrap();
            store
                .compute_and_commit(base.base_block_hash(), hash, root, ops)
                .unwrap();
            drop(store);
            let reopened = persistent_store(&base, &snapshot, &path);
            assert_eq!(reopened.root_for(hash).unwrap(), Some(root));
            assert_eq!(
                reopened
                    .prepare_read_view(hash)
                    .unwrap()
                    .unwrap()
                    .value(&[1; 32]),
                Some(&[9][..])
            );
        }
    }

    /// A persistent store with read views, on the base of [`store`].
    fn parts_store(path: &Path) -> (Arc<Gov5QmdbStateRootStore>, QmdbSnapshot) {
        let (base, snapshot) = store();
        let store = Arc::new(persistent_store(&base, &snapshot, path));
        store
            .enable_read_views(std::num::NonZeroUsize::new(4).unwrap())
            .unwrap();
        store.prepare_read_view(store.base_block_hash()).unwrap().unwrap();
        (store, snapshot)
    }

    /// Waits until no more than `most` commit parts exist in `store`.
    fn wait_parts(store: &Gov5QmdbStateRootStore, most: usize) {
        let started = std::time::Instant::now();
        while store.commit_parts.load(Ordering::Acquire) > most {
            assert!(started.elapsed() < std::time::Duration::from_secs(5), "parts not dropped");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Waits until the parts of the held candidate are made.
    fn wait_made(store: &Gov5QmdbStateRootStore) {
        let started = std::time::Instant::now();
        while !store.state.lock().unwrap().prepared.as_ref().unwrap().ahead.as_ref().unwrap().is_finished() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5), "parts not made");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A chain of three blocks, one with a deletion: with and without the
    /// parts the roots, the views and every byte of the log are the same.
    #[test]
    fn commit_parts_change_no_root_no_view_and_no_byte_of_the_log() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let run = |ahead: bool| {
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("parts.bin");
            let (store, _) = parts_store(&path);
            let mut parent = store.base_block_hash();
            let mut seen = Vec::new();
            for round in 1..=3u8 {
                let binding = B256::repeat_byte(0x80 + round);
                let hash = B256::repeat_byte(0x40 + round);
                let ops = read_overlap_operations(round);
                let root = store.prepare_bound_candidate(parent, ops.clone(), binding).unwrap();
                assert_eq!(ahead && store.prepare_commit_parts(parent, binding).unwrap(), ahead);
                assert_eq!(
                    store.commit_bound_candidate(parent, hash, root, binding).unwrap(),
                    Some(root)
                );
                let view = store.read_view_for(hash).unwrap().unwrap();
                assert_eq!((view.block_hash(), view.root()), (hash, root));
                let values: Vec<_> =
                    ops.iter().map(|op| view.value(&op.key).map(<[u8]>::to_vec)).collect();
                assert!(values.iter().zip(&ops).all(|(value, op)| *value == op.value));
                seen.push((root, values));
                parent = hash;
            }
            wait_parts(&store, 0);
            let taken: u64 = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == "n42_qmdb_commit_parts_total")
                .filter(|(key, ..)| key.key().labels().any(|label| label.value() == "taken"))
                .map(|(.., value)| match value {
                    DebugValue::Counter(count) => count,
                    _ => 0,
                })
                .sum();
            assert_eq!(taken, if ahead { 3 } else { 0 });
            let log = std::fs::read(wal_path(&path)).unwrap();
            drop(store);
            let (reopened, _) = parts_store(&path);
            assert_eq!(reopened.root_for(parent).unwrap(), Some(seen[2].0));
            (seen, log)
        };
        assert!(run(true) == run(false));
    }

    #[test]
    fn commit_parts_without_a_permit_are_dropped_and_leave_the_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-permit.bin");
        let (store, _) = parts_store(&path);
        let (base, binding) = (store.base_block_hash(), B256::repeat_byte(0x81));
        let empty = std::fs::read(wal_path(&path)).unwrap();
        let root = store.prepare_bound_candidate(base, vec![operation(2, 7)], binding).unwrap();
        assert!(store.prepare_commit_parts(base, binding).unwrap());
        assert_eq!(store.commit_parts.load(Ordering::Acquire), 1);
        // Another block's refusal does not touch them.
        store.drop_commit_parts(base, B256::ZERO).unwrap();
        assert_eq!(store.commit_parts.load(Ordering::Acquire), 1);
        store.drop_commit_parts(base, root).unwrap();
        wait_parts(&store, 0);
        assert!(store.state.lock().unwrap().prepared.as_ref().unwrap().ahead.is_none());
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), empty);
        // The candidate can still be committed, the ordinary way.
        let hash = B256::repeat_byte(0x41);
        assert_eq!(store.commit_bound_candidate(base, hash, root, binding).unwrap(), Some(root));
        assert!(store.read_view_for(hash).unwrap().is_some());
    }

    /// A sibling, and then a block on another parent, take the place of a
    /// candidate whose parts are made: nothing of these reaches the winners.
    #[test]
    fn commit_parts_go_with_their_candidate_when_another_parent_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other-parent.bin");
        let (store, snapshot) = parts_store(&path);
        let base = store.base_block_hash();
        let first = vec![operation(1, 5)];
        let first_hash = B256::repeat_byte(0x41);
        let first_root = expected_root(&snapshot, std::slice::from_ref(&first));
        store.compute_and_commit(base, first_hash, first_root, first.clone()).unwrap();
        let empty = std::fs::read(wal_path(&path)).unwrap();

        // The loser stands on the first block ...
        let loser = B256::repeat_byte(0x82);
        let lost = store
            .prepare_bound_candidate(first_hash, vec![operation(2, 7), operation(3, 7)], loser)
            .unwrap();
        assert!(store.prepare_commit_parts(first_hash, loser).unwrap());
        wait_made(&store);
        // ... and the winner on the base.
        let winner = B256::repeat_byte(0x83);
        let ops = vec![operation(2, 9)];
        let root = store.prepare_bound_candidate(base, ops.clone(), winner).unwrap();
        wait_parts(&store, 0);
        assert_eq!(root, expected_root(&snapshot, std::slice::from_ref(&ops)));
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), empty);
        assert_eq!(
            store
                .commit_bound_candidate(first_hash, B256::repeat_byte(0x42), lost, loser)
                .unwrap(),
            None
        );
        assert!(store.prepare_commit_parts(base, winner).unwrap());
        let hash = B256::repeat_byte(0x43);
        assert_eq!(store.commit_bound_candidate(base, hash, root, winner).unwrap(), Some(root));
        let view = store.read_view_for(hash).unwrap().unwrap();
        assert_eq!(view.value(&[1; 32]), Some(&[1][..]));
        assert_eq!(view.value(&[2; 32]), Some(&[9][..]));
        assert_eq!(view.value(&[3; 32]), None);
        assert!(!store.contains(B256::repeat_byte(0x42)).unwrap());
    }

    /// Parts that name another root of the parent, another parent or another
    /// root of the block are refused, and the commit makes its own.
    #[test]
    fn commit_parts_of_other_roots_are_refused_at_the_commit() {
        for wrong in ["parent_root", "parent_hash", "root"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("wrong.bin");
            let (store, _) = parts_store(&path);
            let (base, binding) = (store.base_block_hash(), B256::repeat_byte(0x84));
            let ops = vec![operation(2, 7)];
            let root = store.prepare_bound_candidate(base, ops.clone(), binding).unwrap();
            let bad = B256::repeat_byte(0xee);
            // Parts whose record and view would be recognized if used.
            let parts = CommitParts {
                parent_hash: if wrong == "parent_hash" { bad } else { base },
                parent_root: if wrong == "parent_root" { bad } else { store.base_root() },
                root: if wrong == "root" { bad } else { root },
                view: store
                    .read_view_for(base)
                    .unwrap()
                    .map(|view| view.with_operations(B256::ZERO, bad, &[operation(9, 9)])),
                frame: OpenFrame::new(bad, bad, &[operation(9, 9)]),
                _slot: PartsSlot::take(&store.commit_parts).unwrap(),
            };
            store.state.lock().unwrap().prepared.as_mut().unwrap().ahead =
                Some(std::thread::spawn(move || parts));
            let hash = B256::repeat_byte(0x41);
            assert_eq!(store.commit_bound_candidate(base, hash, root, binding).unwrap(), Some(root));
            let view = store.read_view_for(hash).unwrap().unwrap();
            assert_eq!((view.root(), view.value(&[9; 32])), (root, None), "{wrong}");
            wait_parts(&store, 0);
            drop(store);
            let (reopened, _) = parts_store(&path);
            assert_eq!(reopened.root_for(hash).unwrap(), Some(root), "{wrong}");
        }
    }

    /// The parts are made and the process ends before the append, once before
    /// the commit and once inside it, after the admission: the log a restart
    /// reads holds no trace of the block.
    #[test]
    fn a_crash_between_commit_parts_and_append_leaves_no_trace_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let path = live.join("crash.bin");
        let (store, _) = parts_store(&path);
        let base = store.base_block_hash();
        let copy = |name: &str| {
            // What a machine that stops now would find at its next start.
            let to = dir.path().join(name);
            std::fs::create_dir(&to).unwrap();
            for entry in std::fs::read_dir(&live).unwrap() {
                let entry = entry.unwrap();
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
            to.join("crash.bin")
        };
        let empty = std::fs::read(wal_path(&path)).unwrap();
        let (binding, hash) = (B256::repeat_byte(0x85), B256::repeat_byte(0x41));
        let root = store.prepare_bound_candidate(base, vec![operation(2, 7)], binding).unwrap();
        assert!(store.prepare_commit_parts(base, binding).unwrap());
        wait_made(&store);
        let before = copy("before");

        let release = Arc::new(std::sync::Barrier::new(2));
        store.inject_wal_fault(WalFault::WaitThenFail(release.clone()));
        let writer = Arc::clone(&store);
        let task = std::thread::spawn(move || writer.commit_bound_candidate(base, hash, root, binding));
        let started = std::time::Instant::now();
        while !store.wal_in_flight() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let inside = copy("inside");
        release.wait();
        assert!(task.join().unwrap().is_err());
        assert!(!store.contains(hash).unwrap());
        assert!(store.read_view_for(hash).unwrap().is_none());
        wait_parts(&store, 0);
        for path in [&path, &before, &inside] {
            assert_eq!(std::fs::read(wal_path(path)).unwrap(), empty);
            let (reopened, _) = parts_store(path);
            assert!(!reopened.contains(hash).unwrap());
            // The block can be made again from there.
            assert_eq!(
                reopened.prepare_bound_candidate(base, vec![operation(2, 7)], binding).unwrap(),
                root
            );
            assert!(reopened.prepare_commit_parts(base, binding).unwrap());
            reopened.commit_bound_candidate(base, hash, root, binding).unwrap();
            assert_ne!(std::fs::read(wal_path(path)).unwrap(), empty);
        }
    }

    #[test]
    fn no_more_than_two_commit_parts_exist_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = parts_store(&dir.path().join("two.bin"));
        let (base, binding) = (store.base_block_hash(), B256::repeat_byte(0x86));
        let held: Vec<_> =
            (0..MAX_COMMIT_PARTS).map(|_| PartsSlot::take(&store.commit_parts).unwrap()).collect();
        let root = store.prepare_bound_candidate(base, vec![operation(2, 7)], binding).unwrap();
        assert!(!store.prepare_commit_parts(base, binding).unwrap());
        drop(held);
        assert!(store.prepare_commit_parts(base, binding).unwrap());
        // Asked twice, they are made once.
        assert!(!store.prepare_commit_parts(base, binding).unwrap());
        assert_eq!(store.commit_parts.load(Ordering::Acquire), 1);
        assert_eq!(
            store.commit_bound_candidate(base, B256::repeat_byte(0x41), root, binding).unwrap(),
            Some(root)
        );
        wait_parts(&store, 0);
    }

    #[test]
    fn prepared_child_survives_successful_parent_wal_and_commits_exactly_once() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prepared-child-success.bin");
        let store = Arc::new(persistent_store(&base, &snapshot, &path));
        store
            .enable_read_views(std::num::NonZeroUsize::new(3).unwrap())
            .unwrap();
        let parent = B256::repeat_byte(0x41);
        let child = B256::repeat_byte(0x42);
        let ops = vec![operation(1, 9)];
        let parent_root = store
            .prepare_candidate(base.base_block_hash(), ops.clone())
            .unwrap();
        store.inject_wal_fault(WalFault::Delay(std::time::Duration::from_millis(300)));
        let writer = store.clone();
        let task = std::thread::spawn(move || {
            writer.compute_and_commit(writer.base_block_hash(), parent, parent_root, ops)
        });
        let started = std::time::Instant::now();
        while !store.wal_in_flight() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let child_ops = vec![operation(2, 7)];
        let child_root = store.prepare_candidate(parent, child_ops.clone()).unwrap();
        assert_eq!(task.join().unwrap().unwrap(), parent_root);
        assert!(store.state.lock().unwrap().prepared.is_some());
        assert!(store.read_view_for(child).unwrap().is_none());
        assert_eq!(
            store
                .read_view_for(parent)
                .unwrap()
                .unwrap()
                .value(&[2; 32]),
            None
        );
        store
            .compute_and_commit(parent, child, child_root, child_ops.clone())
            .unwrap();
        let wal_len = std::fs::metadata(wal_path(&path)).unwrap().len();
        store
            .compute_and_commit(parent, child, child_root, child_ops)
            .unwrap();
        assert_eq!(std::fs::metadata(wal_path(&path)).unwrap().len(), wal_len);
        assert_eq!(
            store.read_view_for(child).unwrap().unwrap().value(&[2; 32]),
            Some(&[7][..])
        );
        drop(store);
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(reopened.root_for(child).unwrap(), Some(child_root));
        assert_eq!(
            reopened
                .prepare_read_view(child)
                .unwrap()
                .unwrap()
                .value(&[1; 32]),
            Some(&[9][..])
        );
    }

    #[test]
    fn prepared_child_is_discarded_if_pending_parent_wal_fails() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prepared-child.bin");
        let store = Arc::new(persistent_store(&base, &snapshot, &path));
        let hash = B256::repeat_byte(0x41);
        let ops = vec![operation(1, 9)];
        let root = store
            .prepare_candidate(base.base_block_hash(), ops.clone())
            .unwrap();
        let release = Arc::new(std::sync::Barrier::new(2));
        store.inject_wal_fault(WalFault::WaitThenFail(release.clone()));
        let writer = store.clone();
        let task = std::thread::spawn(move || {
            writer.compute_and_commit(writer.base_block_hash(), hash, root, ops)
        });
        let started = std::time::Instant::now();
        while !store.wal_in_flight() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let candidate = store.prepare_candidate(hash, vec![operation(2, 7)]);
        let retained = store.state.lock().unwrap().prepared.is_some();
        release.wait();
        assert!(task.join().unwrap().is_err());
        assert!(candidate.is_ok() && retained);
        assert!(store.state.lock().unwrap().prepared.is_none());
        assert!(!store.contains(hash).unwrap());
        assert_eq!(
            QmdbCompatTree::from_snapshot(
                &store.snapshot_for(base.base_block_hash()).unwrap().unwrap()
            )
            .unwrap()
            .root(),
            QmdbCompatTree::from_snapshot(&snapshot).unwrap().root()
        );
    }

    #[test]
    fn a_commits_records_wait_for_those_before_them_to_be_freed() {
        struct Slow(std::sync::mpsc::Receiver<()>, Arc<AtomicBool>);
        impl Drop for Slow {
            fn drop(&mut self) {
                let _ = self.0.recv();
                self.1.store(true, Ordering::SeqCst);
            }
        }
        let (store, _) = store();
        let store = Arc::new(store);
        let (release, held) = std::sync::mpsc::channel();
        let freed = Arc::new(AtomicBool::new(false));
        store.free_apart(Slow(held, Arc::clone(&freed)));
        let next = {
            let (store, freed) = (Arc::clone(&store), Arc::clone(&freed));
            std::thread::spawn(move || {
                store.free_apart(());
                freed.load(Ordering::SeqCst)
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!next.is_finished());
        release.send(()).unwrap();
        assert!(next.join().unwrap());
    }

    #[test]
    fn cold_operation_budget_preserves_versions_and_failed_append_retry() {
        for frees_apart in [false, true] {
            cold_operation_budget(frees_apart);
        }
    }

    fn cold_operation_budget(frees_apart: bool) {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cold.bin");
        let mut store = persistent_store(&base, &snapshot, &path);
        store.frees_apart = frees_apart;
        {
            let mut state = store.state.lock().unwrap();
            state.operations_budget = 1;
            state.undo_byte_budget = 1;
        }
        store
            .enable_read_views(std::num::NonZeroUsize::new(1).unwrap())
            .unwrap();
        let mut parent = base.base_block_hash();
        let mut history = Vec::new();
        let mut versions = Vec::new();
        let mut pinned = None;
        for value in 2..=5u8 {
            let ops = vec![operation(1, value), operation(value, value)];
            history.push(ops.clone());
            let root = expected_root(&snapshot, &history);
            let hash = B256::repeat_byte(0x70 + value);
            store
                .compute_and_commit(parent, hash, root, ops.clone())
                .unwrap();
            if value == 2 {
                pinned = store.read_view_for(hash).unwrap();
            }
            let state = store.state.lock().unwrap();
            assert_eq!(state.operations_bytes, 0);
            assert!(state.operations_order.is_empty());
            assert!(state.blocks[&hash].operations.is_none());
            assert_eq!(state.blocks[&hash].operations(hash).unwrap().as_ref(), ops);
            drop(state);
            let wal_length = std::fs::metadata(wal_path(&path)).unwrap().len();
            let mut reordered = ops;
            reordered.reverse();
            assert_eq!(
                store
                    .compute_and_commit(parent, hash, root, reordered)
                    .unwrap(),
                root
            );
            assert_eq!(
                std::fs::metadata(wal_path(&path)).unwrap().len(),
                wal_length
            );
            versions.push((hash, root));
            parent = hash;
        }
        let wal = std::fs::read(wal_path(&path)).unwrap();
        assert_eq!(
            store
                .prepare_read_view(versions[0].0)
                .unwrap()
                .unwrap()
                .value(&[1; 32]),
            Some(&[2][..])
        );
        assert_eq!(store.compute_candidate(parent, &[]).unwrap(), versions[3].1);
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal);
        let ops = vec![operation(6, 6)];
        history.push(ops.clone());
        let root = expected_root(&snapshot, &history);
        let hash = B256::repeat_byte(0x76);
        store.inject_wal_fault(WalFault::FailWrite);
        assert!(
            store
                .compute_and_commit(parent, hash, root, ops.clone())
                .is_err()
        );
        assert!(!store.contains(hash).unwrap());
        assert_eq!(store.state.lock().unwrap().operations_bytes, 0);
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal);
        store.compute_and_commit(parent, hash, root, ops).unwrap();
        assert_eq!(
            store.state.lock().unwrap().blocks[&hash]
                .wal
                .as_ref()
                .unwrap()
                .offset,
            wal.len() as u64
        );
        let sibling_ops = vec![operation(1, 9)];
        let sibling_root = expected_root(&snapshot, std::slice::from_ref(&sibling_ops));
        let sibling = B256::repeat_byte(0x79);
        store
            .compute_and_commit(base.base_block_hash(), sibling, sibling_root, sibling_ops)
            .unwrap();
        assert_eq!(pinned.unwrap().value(&[1; 32]), Some(&[2][..]));
        drop(store);
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(reopened.state.lock().unwrap().operations_bytes, 0);
        assert_eq!(reopened.compute_candidate(hash, &[]).unwrap(), root);
        assert_eq!(
            reopened.compute_candidate(sibling, &[]).unwrap(),
            sibling_root
        );
        assert_eq!(
            reopened
                .prepare_read_view(versions[0].0)
                .unwrap()
                .unwrap()
                .value(&[1; 32]),
            Some(&[2][..])
        );
    }

    #[test]
    fn cold_operations_refuse_changed_bytes_missing_files_and_wrong_locators() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("integrity.bin");
        let store = persistent_store(&base, &snapshot, &path);
        store.state.lock().unwrap().operations_budget = 1;
        let mut hashes = Vec::new();
        for value in [2, 3] {
            let ops = vec![operation(1, value)];
            let root = expected_root(&snapshot, std::slice::from_ref(&ops));
            let hash = B256::repeat_byte(value);
            store
                .compute_and_commit(base.base_block_hash(), hash, root, ops)
                .unwrap();
            hashes.push(hash);
        }
        let indexed = store.state.lock().unwrap().blocks[&hashes[0]].clone();
        let wal = wal_path(&path);
        let original = std::fs::read(&wal).unwrap();
        for byte in [0, 40, original.len() / 2 - 1] {
            let mut corrupt = original.clone();
            corrupt[byte] ^= 1;
            std::fs::write(&wal, corrupt).unwrap();
            assert!(indexed.operations(hashes[0]).is_err());
        }
        // A newly checksummed replacement also fails the original checksum binding.
        let replacement = StoredQmdbBlock {
            parent_hash: indexed.parent_hash,
            root: indexed.root,
            operations: vec![operation(1, 99)],
        };
        let frame = store
            .encode_wal_frame(hashes[0], &replacement)
            .unwrap()
            .unwrap();
        let mut corrupt = original.clone();
        corrupt[..frame.len()].copy_from_slice(&frame);
        std::fs::write(&wal, corrupt).unwrap();
        assert!(indexed.operations(hashes[0]).is_err());
        std::fs::write(&wal, &original).unwrap();
        let moved = dir.path().join("hidden.wal");
        std::fs::rename(&wal, &moved).unwrap();
        assert!(indexed.operations(hashes[0]).is_err());
        std::fs::rename(&moved, &wal).unwrap();
        let mut wrong = indexed.clone();
        wrong.wal = store.state.lock().unwrap().blocks[&hashes[1]].wal.clone();
        assert!(wrong.operations(hashes[0]).is_err());
        assert_eq!(
            indexed.operations(hashes[0]).unwrap().as_ref(),
            &[operation(1, 2)]
        );
    }

    #[test]
    fn checkpoint_only_operations_gain_durable_locators_without_repeated_migration() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("migration.bin");
        let store = persistent_store(&base, &snapshot, &path);
        let mut roots = Vec::new();
        for value in [2, 3] {
            let ops = vec![operation(1, value)];
            let root = expected_root(&snapshot, std::slice::from_ref(&ops));
            let hash = B256::repeat_byte(value);
            store
                .compute_and_commit(base.base_block_hash(), hash, root, ops)
                .unwrap();
            roots.push((hash, root));
        }
        store
            .persist_checkpoint_locked(&store.state.lock().unwrap().blocks)
            .unwrap();
        drop(store);
        let checkpoint = std::fs::read(&path).unwrap();
        std::fs::write(wal_path(&path), []).unwrap();
        let migrated = persistent_store(&base, &snapshot, &path);
        assert_eq!(migrated.state.lock().unwrap().operations_bytes, 0);
        for &(hash, root) in &roots {
            assert_eq!(migrated.compute_candidate(hash, &[]).unwrap(), root);
        }
        drop(migrated);
        let wal = std::fs::read(wal_path(&path)).unwrap();
        assert!(!wal.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), checkpoint);
        drop(persistent_store(&base, &snapshot, &path));
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal);
        // A torn migration tail recovers from the untouched checkpoint.
        std::fs::write(wal_path(&path), &wal[..wal.len() - 1]).unwrap();
        let repaired = persistent_store(&base, &snapshot, &path);
        for (hash, root) in roots {
            assert_eq!(repaired.compute_candidate(hash, &[]).unwrap(), root);
        }
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal);
        assert_eq!(std::fs::read(&path).unwrap(), checkpoint);
    }

    #[test]
    #[ignore = "persistent operation-cache capacity measurement, not timing or RSS"]
    fn bench_persistent_operation_capacity() {
        use alloy_primitives::U256;
        use n42_twig_core::qmdb_compat::encode_gov5_account_value;
        let operation = |key: u64, nonce: u64| QmdbOperation {
            key: *blake3::hash(&key.to_be_bytes()).as_bytes(),
            value: Some(encode_gov5_account_value(
                nonce,
                &U256::from(1_000_000_000).to_be_bytes(),
                &B256::ZERO.0,
            )),
        };
        let mut roots = Vec::new();
        for budget in [usize::MAX, RESIDENT_OPERATION_BYTES] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("capacity.bin");
            let mut tree = QmdbLeafTree::new();
            let root = B256::from(
                tree.apply_sorted_ops((0..200_000).map(|key| operation(key, 1)))
                    .unwrap(),
            );
            let mut oracle = tree.clone();
            let mut store = Gov5QmdbStateRootStore::persistent_from_leaf_tree(
                B256::ZERO,
                root,
                tree,
                100,
                path.clone(),
            )
            .unwrap();
            store.rebase_every = u64::MAX;
            store.state.lock().unwrap().operations_budget = budget;
            let mut parent = B256::ZERO;
            for generation in 1..=24u64 {
                let ops: Vec<_> = (0..147_000)
                    .map(|key| operation(key, generation + 1))
                    .collect();
                let root = B256::from(oracle.apply_sorted_ops(ops.iter().cloned()).unwrap());
                if budget == usize::MAX {
                    roots.push(root);
                } else {
                    assert_eq!(root, roots[generation as usize - 1]);
                }
                let hash = B256::from(U256::from(generation).to_be_bytes());
                store.compute_and_commit(parent, hash, root, ops).unwrap();
                let state = store.state.lock().unwrap();
                assert_eq!(
                    state.operations_bytes,
                    state
                        .blocks
                        .values()
                        .map(IndexedQmdbBlock::resident_bytes)
                        .sum::<usize>()
                );
                assert!(state.operations_bytes <= budget);
                let cold = state
                    .blocks
                    .values()
                    .filter(|block| block.operations.is_none())
                    .count();
                println!(
                    "operation_capacity budget={budget} block={generation} updates=147000 resident_bytes={} cold_blocks={cold} wal_bytes={} root={root}",
                    state.operations_bytes,
                    std::fs::metadata(wal_path(&path)).unwrap().len()
                );
                parent = hash;
            }
            let first = B256::from(U256::from(1).to_be_bytes());
            let view = store.prepare_read_view(first).unwrap().unwrap();
            assert_eq!(view.root(), roots[0]);
            let expected = operation(0, 2);
            assert_eq!(view.value(&expected.key), expected.value.as_deref());
        }
    }

    #[test]
    fn streaming_wal_recovers_every_torn_frame_boundary_and_refuses_corruption() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let store = persistent_store(&base, &snapshot, &dir.path().join("source.bin"));
        let path = dir.path().join("stream.wal");
        let first = B256::repeat_byte(0xd1);
        let second = B256::repeat_byte(0xd2);
        let block = StoredQmdbBlock {
            parent_hash: base.base_block_hash(),
            root: base.base_root(),
            operations: vec![operation(2, 2), operation(3, 3)],
        };
        let prefix = store.encode_wal_frame(first, &block).unwrap().unwrap();
        let suffix = store.encode_wal_frame(second, &block).unwrap().unwrap();
        // Every cut covers partial length, payload and checksum. The first
        // record remains intact, including a clean EOF exactly after it.
        for cut in 0..suffix.len() {
            let mut bytes = prefix.clone();
            bytes.extend_from_slice(&suffix[..cut]);
            std::fs::write(&path, bytes).unwrap();
            let mut blocks = HashMap::new();
            load_wal(&path, &mut blocks).unwrap();
            assert_eq!(blocks.len(), 1, "cut={cut}");
            assert_eq!(blocks[&first].materialize(first).unwrap(), block);
            assert_eq!(std::fs::read(&path).unwrap(), prefix, "cut={cut}");
        }
        for trailing in [&suffix, &prefix] {
            let bytes = [prefix.as_slice(), trailing.as_slice()].concat();
            std::fs::write(&path, &bytes).unwrap();
            let mut blocks = HashMap::new();
            load_wal(&path, &mut blocks).unwrap();
            assert_eq!(blocks.len(), if trailing == &suffix { 2 } else { 1 });
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        let mut corrupt = suffix.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        let invalid_length = ((QMDB_WAL_MAX_RECORD_BYTES + 1) as u32)
            .to_le_bytes()
            .to_vec();
        let mut malformed = 1u32.to_le_bytes().to_vec();
        malformed.push(0);
        malformed.extend_from_slice(blake3::hash(&[0]).as_bytes());
        let mut conflict = block.clone();
        conflict.root = B256::ZERO;
        let redefined = store.encode_wal_frame(first, &conflict).unwrap().unwrap();
        for trailing in [corrupt, invalid_length, malformed, redefined] {
            let bytes = [prefix.as_slice(), trailing.as_slice()].concat();
            std::fs::write(&path, &bytes).unwrap();
            let mut blocks = HashMap::new();
            assert!(load_wal(&path, &mut blocks).is_err());
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[&first].materialize(first).unwrap(), block);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn persistent_recovery_replays_large_history_without_full_undo_stack() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large-history.bin");
        let store = persistent_store(&base, &snapshot, &path);
        let mut oracle = leaf_tree_from_snapshot(&snapshot, base.base_root()).unwrap();
        let mut parent = base.base_block_hash();
        let mut roots = Vec::new();
        for generation in 1..=4u8 {
            let ops: Vec<_> = (0..147_000u64)
                .map(|key| QmdbOperation {
                    key: *blake3::hash(&key.to_be_bytes()).as_bytes(),
                    value: Some(vec![generation]),
                })
                .collect();
            let root = B256::from(oracle.apply_sorted_ops(ops.iter().cloned()).unwrap());
            let hash = B256::repeat_byte(0xc0 + generation);
            store.compute_and_commit(parent, hash, root, ops).unwrap();
            roots.push((hash, root));
            parent = hash;
        }
        let sibling_ops = vec![operation(3, 9)];
        let sibling_root = expected_root(&snapshot, std::slice::from_ref(&sibling_ops));
        let sibling = B256::repeat_byte(0xce);
        store
            .compute_and_commit(base.base_block_hash(), sibling, sibling_root, sibling_ops)
            .unwrap();
        roots.push((sibling, sibling_root));
        drop(store);
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(reopened.tree_position(), (base.base_block_hash(), 0, 0));
        for (hash, root) in roots {
            assert_eq!(reopened.compute_candidate(hash, &[]).unwrap(), root);
        }
        assert_eq!(
            reopened
                .compute_candidate(base.base_block_hash(), &[])
                .unwrap(),
            base.base_root()
        );
    }

    #[test]
    fn streamed_legacy_checkpoint_preserves_branches_and_rejects_bad_roots() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.bin");
        let store = persistent_store(&base, &snapshot, &path);
        let mut roots = Vec::new();
        for value in [2, 3] {
            let ops = vec![operation(1, value)];
            let root = expected_root(&snapshot, std::slice::from_ref(&ops));
            let hash = B256::repeat_byte(value);
            store
                .compute_and_commit(base.base_block_hash(), hash, root, ops)
                .unwrap();
            roots.push((hash, root));
        }
        let blocks = store.state.lock().unwrap().blocks.clone();
        store.persist_checkpoint_locked(&blocks).unwrap();
        let persisted_blocks = blocks
            .iter()
            .map(|(hash, block)| (*hash, block.materialize(*hash).unwrap()))
            .collect();
        drop(store);
        // Legacy version-2 checkpoint plus identical duplicate WAL records.
        let reopened = persistent_store(&base, &snapshot, &path);
        for &(hash, root) in &roots {
            assert_eq!(reopened.compute_candidate(hash, &[]).unwrap(), root);
        }
        drop(reopened);
        std::fs::write(wal_path(&path), []).unwrap();
        let mut damaged = PersistedQmdbBranchState {
            version: PERSISTED_BRANCH_STATE_VERSION,
            base_block_hash: base.base_block_hash(),
            base_root: base.base_root(),
            blocks: persisted_blocks,
        };
        damaged.blocks.get_mut(&roots[1].0).unwrap().root = B256::ZERO;
        std::fs::write(&path, bincode::serialize(&damaged).unwrap()).unwrap();
        let error = Gov5QmdbStateRootStore::persistent(
            base.base_block_hash(),
            base.base_root(),
            snapshot.clone(),
            100,
            path.clone(),
        )
        .unwrap_err();
        assert!(
            matches!(error, Gov5QmdbStateRootError::Persistence(reason) if reason.contains("root diverged"))
        );
        damaged.blocks.get_mut(&roots[1].0).unwrap().root = roots[1].1;
        damaged.blocks.insert(
            base.base_block_hash(),
            StoredQmdbBlock {
                parent_hash: base.base_block_hash(),
                root: base.base_root(),
                operations: vec![],
            },
        );
        std::fs::write(&path, bincode::serialize(&damaged).unwrap()).unwrap();
        let error = Gov5QmdbStateRootStore::persistent(
            base.base_block_hash(),
            base.base_root(),
            snapshot,
            100,
            path,
        )
        .unwrap_err();
        assert_eq!(
            error,
            Gov5QmdbStateRootError::ConflictingBlock {
                block_hash: base.base_block_hash()
            }
        );
    }

    #[test]
    fn undo_byte_eviction_preserves_historical_reads_siblings_and_rollback() {
        for persistent in [false, true] {
            let (base, snapshot) = store();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bounded.bin");
            let store = if persistent {
                persistent_store(&base, &snapshot, &path)
            } else {
                base
            };
            store.state.lock().unwrap().undo_byte_budget = 1;
            store
                .enable_read_views(std::num::NonZeroUsize::new(1).unwrap())
                .unwrap();
            let pinned_base = store
                .prepare_read_view(store.base_block_hash())
                .unwrap()
                .unwrap();
            let mut parent = store.base_block_hash();
            let mut history = Vec::new();
            let mut versions = Vec::new();
            let mut pinned_first = None;
            for generation in 1..=3u8 {
                let ops = vec![
                    operation(1, generation + 1),
                    operation(10 + generation, generation),
                ];
                history.push(ops.clone());
                let root = expected_root(&snapshot, &history);
                let hash = B256::repeat_byte(0x80 + generation);
                store.compute_and_commit(parent, hash, root, ops).unwrap();
                if generation == 1 {
                    pinned_first = store.read_view_for(hash).unwrap();
                }
                versions.push((hash, root));
                let state = store.state.lock().unwrap();
                assert_eq!(state.applied.len(), 1);
                assert_eq!(
                    state.undo_heap_bytes,
                    state
                        .applied
                        .iter()
                        .map(|record| undo_heap_bytes(&record.undo))
                        .sum::<usize>()
                );
                assert!(state.undo_heap_bytes > state.undo_byte_budget);
                parent = hash;
            }
            // Rolling checkpoint must not replace this process's replay anchor.
            store.write_base_file().unwrap();
            let wal_before = persistent.then(|| std::fs::read(wal_path(&path)).unwrap());
            for &(hash, root) in &[versions[0], versions[2], versions[1]] {
                let view = store.prepare_read_view(hash).unwrap().unwrap();
                assert_eq!(view.root(), root);
            }
            assert_eq!(pinned_base.value(&[1; 32]), Some(&[1][..]));
            assert_eq!(pinned_first.unwrap().value(&[1; 32]), Some(&[2][..]));
            if let Some(wal) = &wal_before {
                assert_eq!(&std::fs::read(wal_path(&path)).unwrap(), wal);
            }

            let sibling_ops = vec![operation(1, 9)];
            let sibling_root = expected_root(&snapshot, std::slice::from_ref(&sibling_ops));
            let sibling = B256::repeat_byte(0x91);
            store
                .compute_and_commit(
                    store.base_block_hash(),
                    sibling,
                    sibling_root,
                    sibling_ops.clone(),
                )
                .unwrap();
            if persistent {
                let wal = std::fs::read(wal_path(&path)).unwrap();
                let failed = B256::repeat_byte(0x92);
                let ops = vec![operation(2, 2)];
                let root = expected_root(&snapshot, &[sibling_ops, ops.clone()]);
                store.inject_wal_fault(WalFault::FailWrite);
                assert!(
                    store
                        .compute_and_commit(sibling, failed, root, ops)
                        .is_err()
                );
                assert_eq!(store.root_for(failed).unwrap(), None);
                assert_eq!(store.compute_candidate(sibling, &[]).unwrap(), sibling_root);
                assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal);
                drop(store);
                let (base, _) = self::store();
                let reopened = persistent_store(&base, &snapshot, &path);
                reopened.state.lock().unwrap().undo_byte_budget = 1;
                assert_eq!(
                    reopened.compute_candidate(versions[0].0, &[]).unwrap(),
                    versions[0].1
                );
                assert_eq!(
                    reopened.compute_candidate(sibling, &[]).unwrap(),
                    sibling_root
                );
            }
        }
    }

    #[test]
    fn corrupt_replay_anchor_does_not_discard_the_current_branch() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("anchor.bin");
        let store = persistent_store(&base, &snapshot, &path);
        store.state.lock().unwrap().undo_byte_budget = 1;
        let mut parent = base.base_block_hash();
        let mut history = Vec::new();
        for generation in 1..=3u8 {
            let ops = vec![operation(1, generation + 1)];
            history.push(ops.clone());
            let root = expected_root(&snapshot, &history);
            let hash = B256::repeat_byte(0xa0 + generation);
            store.compute_and_commit(parent, hash, root, ops).unwrap();
            parent = hash;
        }
        let QmdbReplayBase::File(anchor) = &store.replay_base else {
            panic!("expected disk anchor")
        };
        let original = std::fs::read(anchor).unwrap();
        let before = store.tree_position();
        std::fs::write(anchor, b"corrupt").unwrap();
        assert!(
            store
                .compute_candidate(base.base_block_hash(), &[])
                .is_err()
        );
        assert_eq!(store.tree_position(), before);
        assert_eq!(
            store.compute_candidate(parent, &[]).unwrap(),
            expected_root(&snapshot, &history)
        );
        std::fs::remove_file(anchor).unwrap();
        assert!(
            store
                .compute_candidate(base.base_block_hash(), &[])
                .is_err()
        );
        assert_eq!(store.tree_position(), before);
        std::fs::write(anchor, &original).unwrap();
        let (tree, header) = Gov5QmdbStateRootStore::read_base_file(anchor).unwrap();
        tree.write_leaf_form_v2(
            &mut std::fs::File::create(anchor).unwrap(),
            header.chain_id,
            &header.genesis_hash,
            header.block_number,
            &B256::repeat_byte(0xfe).0,
            &header.root,
        )
        .unwrap();
        assert_eq!(
            store.compute_candidate(base.base_block_hash(), &[]),
            Err(Gov5QmdbStateRootError::PersistedBaseMismatch)
        );
        assert_eq!(store.tree_position(), before);
        std::fs::write(anchor, original).unwrap();
        assert_eq!(
            store
                .compute_candidate(base.base_block_hash(), &[])
                .unwrap(),
            base.base_root()
        );
    }

    #[test]
    fn failed_wal_recovers_when_speculation_evicted_its_leaf_heaps() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("speculation.bin");
        let store = Arc::new(persistent_store(&base, &snapshot, &path));
        let operation = |key: u64| QmdbOperation {
            key: *blake3::hash(&key.to_be_bytes()).as_bytes(),
            value: Some(vec![7]),
        };
        let ops: Vec<_> = (0..3000).map(operation).collect();
        let root = expected_root(&snapshot, std::slice::from_ref(&ops));
        let hash = B256::repeat_byte(0xb1);
        let release = Arc::new(std::sync::Barrier::new(2));
        store.inject_wal_fault(WalFault::WaitThenFail(release.clone()));
        let writer = store.clone();
        let task = std::thread::spawn(move || {
            writer.compute_and_commit(writer.base_block_hash(), hash, root, ops)
        });
        let started = std::time::Instant::now();
        while !store.wal_in_flight() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let speculative: Vec<_> = (3000..530_000).map(operation).collect();
        let candidate = store.compute_candidate(hash, &speculative);
        // Always release the append before asserting the candidate result.
        release.wait();
        let outcome = task.join().unwrap();
        assert!(candidate.is_ok());
        assert!(
            matches!(outcome, Err(Gov5QmdbStateRootError::Persistence(_))),
            "{outcome:?}"
        );
        assert!(!store.contains(hash).unwrap());
        assert_eq!(
            store
                .compute_candidate(base.base_block_hash(), &[])
                .unwrap(),
            base.base_root()
        );
        assert_eq!(store.tree_position(), (base.base_block_hash(), 0, 0));
        let retry_ops = vec![operation(1)];
        let retry_root = expected_root(&snapshot, std::slice::from_ref(&retry_ops));
        store
            .compute_and_commit(
                base.base_block_hash(),
                B256::repeat_byte(0xb2),
                retry_root,
                retry_ops,
            )
            .unwrap();
        drop(store);
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(reopened.root_for(hash).unwrap(), None);
        assert_eq!(
            reopened.root_for(B256::repeat_byte(0xb2)).unwrap(),
            Some(retry_root)
        );
    }

    #[test]
    #[ignore = "allocated-capacity measurement, not a timing or RSS benchmark"]
    fn bench_undo_capacity_budget() {
        use alloy_primitives::U256;
        use n42_twig_core::qmdb_compat::encode_gov5_account_value;
        let keys = 200_000u64;
        let updates = 147_000u64;
        let operation = |key: u64, nonce: u64| QmdbOperation {
            key: *blake3::hash(&key.to_be_bytes()).as_bytes(),
            value: Some(encode_gov5_account_value(
                nonce,
                &U256::from(1_000_000_000).to_be_bytes(),
                &B256::ZERO.0,
            )),
        };
        let mut reference_roots = Vec::new();
        for budget in [usize::MAX, RETAINED_UNDO_BYTES] {
            let mut tree = QmdbLeafTree::new();
            let root = B256::from(
                tree.apply_sorted_ops((0..keys).map(|key| operation(key, 1)))
                    .unwrap(),
            );
            let mut oracle = tree.clone();
            let store =
                Gov5QmdbStateRootStore::from_leaf_tree(B256::ZERO, root, tree, 100).unwrap();
            store.state.lock().unwrap().undo_byte_budget = budget;
            let mut parent = B256::ZERO;
            for generation in 1..=16u64 {
                let ops: Vec<_> = (0..updates)
                    .map(|key| operation(key, generation + 1))
                    .collect();
                let root = B256::from(oracle.apply_sorted_ops(ops.iter().cloned()).unwrap());
                if budget == usize::MAX {
                    reference_roots.push(root);
                } else {
                    assert_eq!(root, reference_roots[generation as usize - 1]);
                }
                let hash = B256::from(U256::from(generation).to_be_bytes());
                store.compute_and_commit(parent, hash, root, ops).unwrap();
                let state = store.state.lock().unwrap();
                let operations_bytes: usize = state
                    .blocks
                    .values()
                    .map(IndexedQmdbBlock::resident_bytes)
                    .sum();
                println!(
                    "undo_capacity budget={budget} block={generation} updates={updates} undo_bytes={} undo_records={} operations_bytes={operations_bytes} root={root}",
                    state.undo_heap_bytes,
                    state.applied.len()
                );
                assert!(state.undo_heap_bytes <= budget || state.applied.len() == 1);
                parent = hash;
            }
        }
    }

    #[test]
    fn root_job_rejects_conflicting_execution_for_an_already_stored_hash() {
        use alloy_primitives::{Address, U256};
        use reth_primitives_traits::Block;
        use evm2::evm::AccountInfo;
        use reth_trie_common::bundle_state::{AccountStatus, BundleAccount};
        let (store, _) = store();
        let store = Arc::new(store);
        let mut block = n42_tx_types::Block::default();
        block.header.parent_hash = store.base_block_hash();
        block.header.state_root = store.base_root();
        block.header.number = 1;
        let block = block.seal_slow().try_recover().unwrap();
        let mut job = Gov5QmdbStateRootJob {
            store: store.clone(),
            chain_spec: None,
            env_key: B256::ZERO,
        };
        let hashed = LazyHashedPostState::ready(Arc::new(Default::default()));
        let original = Arc::new(BlockExecutionOutput::default());
        let first = job.finish(&block, original.clone(), &hashed).unwrap();
        assert_eq!(first.state_root, block.state_root);
        assert!(job.finish(&block, original, &hashed).is_ok());

        // Simulate a wrongly associated cached execution. Same header and
        // expected root, but a different bundle must never return that root
        // as a successful independently computed state-root outcome.
        let mut conflicting = BlockExecutionOutput::default();
        conflicting.state.state.insert(
            Address::repeat_byte(0x37),
            BundleAccount::new(
                None,
                Some(AccountInfo {
                    balance: U256::from(7),
                    ..Default::default()
                }),
                Default::default(),
                AccountStatus::Changed,
            ),
        );
        assert!(job.finish(&block, Arc::new(conflicting), &hashed).is_err());
        assert_eq!(
            store.root_for(block.hash()).unwrap(),
            Some(store.base_root())
        );
    }

    #[test]
    fn duplicate_commit_checks_complete_identity_without_rewriting_the_wal() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.bin");
        let store = persistent_store(&base, &snapshot, &path);
        store
            .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
            .unwrap();
        let parent = base.base_block_hash();
        let hash = B256::repeat_byte(0x71);
        // Deliberately noncanonical order, also present in older WAL files.
        let operations = vec![operation(3, 3), operation(2, 2)];
        let root = expected_root(&snapshot, std::slice::from_ref(&operations));
        store
            .compute_and_commit(parent, hash, root, operations.clone())
            .unwrap();
        let wal = std::fs::read(wal_path(&path)).unwrap();
        let view = store.read_view_for(hash).unwrap().unwrap();
        let position = store.tree_position();
        for (candidate_parent, candidate_root, candidate_ops) in [
            (B256::repeat_byte(0x72), root, operations.clone()),
            (parent, B256::ZERO, operations.clone()),
            (parent, root, vec![operation(3, 3), operation(2, 7)]),
            (parent, root, vec![operation(3, 3)]),
            (parent, root, vec![operation(3, 3), operation(3, 3)]),
            (
                parent,
                root,
                vec![
                    operation(3, 3),
                    QmdbOperation {
                        key: [2; 32],
                        value: None,
                    },
                ],
            ),
        ] {
            assert_eq!(
                store.compute_and_commit(candidate_parent, hash, candidate_root, candidate_ops),
                Err(Gov5QmdbStateRootError::ConflictingBlock { block_hash: hash })
            );
            assert_eq!(store.tree_position(), position);
            assert!(Arc::ptr_eq(
                &view,
                &store.read_view_for(hash).unwrap().unwrap()
            ));
            assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal);
        }
        let mut reordered = operations;
        reordered.reverse();
        assert_eq!(
            store
                .compute_and_commit(parent, hash, root, reordered.clone())
                .unwrap(),
            root
        );
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal);
        drop(store);
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(
            reopened
                .compute_and_commit(parent, hash, root, reordered)
                .unwrap(),
            root
        );
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal);
    }

    /// Design 3.8, a crash between the QMDB WAL and the executed-fields
    /// log: the block's operations are durable in QMDB but its result was
    /// never filed. After the restart the block is imported again (reth
    /// never made it valid, so never persisted it); the deferred commit of
    /// the same operations returns the same root without a new WAL record,
    /// and the result is filed then. Different operations under that hash
    /// are refused.
    #[test]
    fn deferred_commit_after_a_crash_before_the_result_was_filed() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deferred-crash.bin");
        let log = dir.path().join("executed_fields.log");
        let parent = base.base_block_hash();
        let hash = B256::repeat_byte(0x7c);
        let operations = vec![operation(2, 2), operation(3, 3)];
        let root = expected_root(&snapshot, std::slice::from_ref(&operations));
        let store = persistent_store(&base, &snapshot, &path);
        assert_eq!(
            store.compute_and_commit_own(parent, hash, operations.clone()).unwrap(),
            root
        );
        let wal = std::fs::read(wal_path(&path)).unwrap();
        // Crash: the result is not in the log.
        drop(store);
        let registry = n42_consensus::executed_fields::ExecutedFieldsRegistry::open(&log, parent).unwrap();
        assert!(registry.get(&hash).is_none());
        drop(registry);

        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(
            reopened.compute_and_commit_own(parent, hash, operations.clone()).unwrap(),
            root,
            "the re-import commits the same root"
        );
        assert_eq!(std::fs::read(wal_path(&path)).unwrap(), wal, "no second WAL record");
        assert_eq!(
            reopened.compute_and_commit_own(parent, hash, vec![operation(2, 9)]),
            Err(Gov5QmdbStateRootError::ConflictingBlock { block_hash: hash })
        );
        let fields = n42_consensus::ExecutedFields {
            state_root: root,
            receipts_root: B256::repeat_byte(1),
            logs_bloom: Default::default(),
            gas_used: 0,
            requests_hash: n42_chainspec::profile1::PROFILE1_REQUESTS_HASH,
        };
        let mut registry = n42_consensus::executed_fields::ExecutedFieldsRegistry::open(&log, parent).unwrap();
        registry.insert(hash, fields).unwrap();
        drop(registry);
        let registry = n42_consensus::executed_fields::ExecutedFieldsRegistry::open(&log, parent).unwrap();
        assert_eq!(registry.get(&hash), Some(fields));
    }

    #[test]
    fn base_identity_cannot_be_admitted_as_a_new_block() {
        let (store, _) = store();
        let base = store.base_block_hash();
        let before = store.tree_position();
        assert_eq!(
            store.compute_and_commit(base, base, store.base_root(), vec![]),
            Err(Gov5QmdbStateRootError::ConflictingBlock { block_hash: base })
        );
        assert_eq!(store.tree_position(), before);
        assert_eq!(store.root_for(base).unwrap(), Some(store.base_root()));
        assert!(store.state.lock().unwrap().blocks.is_empty());
    }

    #[test]
    fn root_job_still_returns_a_fresh_mismatch_for_engine_validation() {
        use reth_primitives_traits::Block;
        let (store, _) = store();
        let store = Arc::new(store);
        let mut block = n42_tx_types::Block::default();
        block.header.parent_hash = store.base_block_hash();
        block.header.state_root = B256::ZERO;
        block.header.number = 1;
        let block = block.seal_slow().try_recover().unwrap();
        let mut job = Gov5QmdbStateRootJob {
            store: store.clone(),
            chain_spec: None,
            env_key: B256::ZERO,
        };
        let hashed = LazyHashedPostState::ready(Arc::new(Default::default()));
        let result = job
            .finish(&block, Arc::new(BlockExecutionOutput::default()), &hashed)
            .unwrap();
        assert_eq!(result.state_root, store.base_root());
        assert_ne!(result.state_root, block.state_root);
        assert!(!store.contains(block.hash()).unwrap());
    }

    #[test]
    fn read_cache_keeps_the_frequently_used_old_database_frontier() {
        let (store, _) = store();
        store
            .enable_read_views_with_budget(
                std::num::NonZeroUsize::new(64).unwrap(),
                std::num::NonZeroUsize::new(100).unwrap(),
            )
            .unwrap();
        store
            .prepare_read_view(store.base_block_hash())
            .unwrap()
            .unwrap();
        let mut parent = store.base_block_hash();
        for number in 1..=8 {
            // Simulate a persisted execution database staying at the base
            // while imports advance. Each provider read must refresh it.
            assert!(
                store
                    .read_view_for(store.base_block_hash())
                    .unwrap()
                    .is_some()
            );
            let hash = B256::repeat_byte(number);
            store
                .compute_and_commit(parent, hash, store.base_root(), Vec::new())
                .unwrap();
            parent = hash;
        }
        assert!(
            store
                .read_view_for(store.base_block_hash())
                .unwrap()
                .is_some()
        );
        assert!(store.read_view_for(B256::repeat_byte(1)).unwrap().is_none());
        assert!(store.read_view_for(parent).unwrap().is_some());
    }

    #[test]
    fn read_cache_keeps_the_recent_views_past_the_byte_budget() {
        let (store, _) = store();
        store
            .enable_read_views_with_minimum(
                std::num::NonZeroUsize::new(64).unwrap(),
                std::num::NonZeroUsize::new(1).unwrap(),
                4,
            )
            .unwrap();
        let mut parent = store.base_block_hash();
        for number in 1..=8 {
            let hash = B256::repeat_byte(number);
            store
                .compute_and_commit(parent, hash, store.base_root(), Vec::new())
                .unwrap();
            parent = hash;
        }
        // Every view alone exceeds the budget; the four newest stay.
        for number in 1..=4 {
            assert!(store.read_view_for(B256::repeat_byte(number)).unwrap().is_none());
        }
        for number in 5..=8 {
            assert!(store.read_view_for(B256::repeat_byte(number)).unwrap().is_some());
        }
    }

    #[test]
    fn read_cache_byte_budget_keeps_pinned_and_oversized_versions_correct() {
        let (store, _) = store();
        store
            .enable_read_views_with_budget(
                std::num::NonZeroUsize::new(64).unwrap(),
                std::num::NonZeroUsize::new(100).unwrap(),
            )
            .unwrap();
        let base = store
            .prepare_read_view(store.base_block_hash())
            .unwrap()
            .unwrap();
        assert_eq!(base.logical_bytes(), 33);
        let first = B256::repeat_byte(0x81);
        let ops = vec![operation(2, 2)];
        let root = store
            .compute_candidate(store.base_block_hash(), &ops)
            .unwrap();
        store
            .compute_and_commit(store.base_block_hash(), first, root, ops)
            .unwrap();
        let pinned = store.read_view_for(first).unwrap().unwrap();
        assert_eq!(pinned.logical_bytes(), 66);
        // Third key makes this view alone exceed the budget. Keep that view,
        // evict earlier cache ownership, and leave pinned providers intact.
        let second = B256::repeat_byte(0x82);
        let ops = vec![QmdbOperation {
            key: [3; 32],
            value: Some(vec![3; 100]),
        }];
        let root = store.compute_candidate(first, &ops).unwrap();
        store.compute_and_commit(first, second, root, ops).unwrap();
        assert!(store.read_view_for(first).unwrap().is_none());
        assert!(
            store
                .read_view_for(store.base_block_hash())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .read_view_for(second)
                .unwrap()
                .unwrap()
                .logical_bytes(),
            198
        );
        assert_eq!(pinned.value(&[2; 32]), Some(&[2][..]));
        assert_eq!(base.value(&[2; 32]), None);
        // Reconstruct an evicted durable version; no false missing account.
        assert_eq!(
            store
                .prepare_read_view(first)
                .unwrap()
                .unwrap()
                .value(&[2; 32]),
            Some(&[2][..])
        );
        let cache = store.read_views.read().unwrap();
        let cache = cache.as_ref().unwrap();
        assert_eq!(cache.logical_bytes, 66);
        assert_eq!(cache.views.len(), 1);
    }

    #[test]
    fn immutable_read_views_pin_siblings_across_cache_eviction() {
        let (store, snapshot) = store();
        store
            .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
            .unwrap();
        let base = store
            .prepare_read_view(store.base_block_hash())
            .unwrap()
            .unwrap();
        let left = B256::repeat_byte(0x71);
        let right = B256::repeat_byte(0x72);
        let child = B256::repeat_byte(0x73);
        let left_ops = vec![operation(2, 2)];
        let right_ops = vec![operation(2, 3)];
        for (hash, ops) in [(left, left_ops.clone()), (right, right_ops)] {
            let root = expected_root(&snapshot, std::slice::from_ref(&ops));
            store
                .compute_and_commit(store.base_block_hash(), hash, root, ops)
                .unwrap();
        }
        let left_view = store.read_view_for(left).unwrap().unwrap();
        let right_view = store.read_view_for(right).unwrap().unwrap();
        assert_eq!(left_view.value(&[2; 32]), Some(&[2][..]));
        assert_eq!(right_view.value(&[2; 32]), Some(&[3][..]));
        let deleted = vec![QmdbOperation {
            key: [2; 32],
            value: None,
        }];
        let root = expected_root(&snapshot, &[left_ops, deleted.clone()]);
        store
            .compute_and_commit(left, child, root, deleted)
            .unwrap();
        assert!(store.read_view_for(left).unwrap().is_none());
        assert_eq!(left_view.value(&[2; 32]), Some(&[2][..]));
        assert_eq!(right_view.value(&[2; 32]), Some(&[3][..]));
        assert_eq!(base.value(&[2; 32]), None);
        assert_eq!(
            store.read_view_for(child).unwrap().unwrap().value(&[2; 32]),
            None
        );
        let restored = store.prepare_read_view(left).unwrap().unwrap();
        assert_eq!(restored.value(&[2; 32]), left_view.value(&[2; 32]));
        assert_eq!(restored.root(), left_view.root());
        assert!(
            store
                .prepare_read_view(B256::repeat_byte(0xff))
                .unwrap()
                .is_none()
        );

        // These reads must complete even while root calculation owns the tree.
        let forest_guard = store.state.lock().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..16 {
                let view = &left_view;
                scope.spawn(move || {
                    for _ in 0..1_000 {
                        assert_eq!(view.value(&[2; 32]), Some(&[2][..]));
                    }
                });
            }
        });
        drop(forest_guard);
    }

    #[test]
    fn read_view_preparation_error_restores_the_applied_tree() {
        let (store, _) = store();
        store
            .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
            .unwrap();
        let pinned = store
            .prepare_read_view(store.base_block_hash())
            .unwrap()
            .unwrap();
        std::thread::scope(|scope| {
            assert!(
                scope
                    .spawn(|| {
                        let _cache = store.read_views.write().unwrap();
                        panic!("injected read-cache poisoning");
                    })
                    .join()
                    .is_err()
            );
        });
        let hash = B256::repeat_byte(0x87);
        let ops = vec![operation(1, 9), operation(2, 2)];
        let root = store
            .compute_candidate(store.base_block_hash(), &ops)
            .unwrap();
        assert_eq!(
            store.compute_and_commit(store.base_block_hash(), hash, root, ops),
            Err(Gov5QmdbStateRootError::LockPoisoned)
        );
        assert!(!store.contains(hash).unwrap());
        assert_eq!(store.tree_position(), (store.base_block_hash(), 0, 0));
        let mut state = store.state.lock().unwrap();
        assert_eq!(B256::from(state.tree.root()), store.base_root());
        assert_eq!(pinned.value(&[1; 32]), Some(&[1][..]));
    }

    #[test]
    fn rejected_large_candidate_reverts_before_retry_and_view_publication() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single-apply.bin");
        let persistent = persistent_store(&base, &snapshot, &path);
        persistent
            .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
            .unwrap();
        // No parent view is cached: admission must materialize the applied
        // child's values, not tag its parent's values with the child's root.
        let ops: Vec<_> = (0u64..5000)
            .map(|n| {
                let mut key = [0u8; 32];
                key[..8].copy_from_slice(&n.to_le_bytes());
                QmdbOperation {
                    key,
                    value: Some(vec![0x56; 32]),
                }
            })
            .collect();
        let root = expected_root(&snapshot, std::slice::from_ref(&ops));
        let hash = B256::repeat_byte(0x85);
        let parent = base.base_block_hash();
        let before = persistent.tree_stats().unwrap();
        assert!(
            persistent
                .compute_and_commit(parent, hash, B256::ZERO, ops.clone())
                .is_err()
        );
        assert_eq!(persistent.tree_position(), (parent, 0, 0));
        assert_eq!(persistent.tree_stats().unwrap(), before);
        assert_eq!(
            B256::from(persistent.state.lock().unwrap().tree.root()),
            base.base_root()
        );
        assert_eq!(
            persistent.compute_candidate(parent, &[]).unwrap(),
            base.base_root()
        );
        assert!(!persistent.contains(hash).unwrap());

        persistent.inject_wal_fault(WalFault::FailEncode);
        let error = persistent
            .compute_and_commit(parent, hash, root, ops.clone())
            .unwrap_err();
        assert!(error.to_string().contains("encoding failure"));
        assert_eq!(persistent.tree_stats().unwrap(), before);
        assert_eq!(
            B256::from(persistent.state.lock().unwrap().tree.root()),
            base.base_root()
        );
        assert_eq!(persistent.tree_position(), (parent, 0, 0));
        assert_eq!(
            persistent.compute_candidate(parent, &[]).unwrap(),
            base.base_root()
        );
        assert!(persistent.read_view_for(hash).unwrap().is_none());
        assert!(!persistent.contains(hash).unwrap());
        assert_eq!(std::fs::metadata(wal_path(&path)).unwrap().len(), 0);

        persistent
            .compute_and_commit(parent, hash, root, ops.clone())
            .unwrap();
        let view = persistent.read_view_for(hash).unwrap().unwrap();
        assert_eq!(view.root(), root);
        for op in &ops {
            assert_eq!(view.value(&op.key), op.value.as_deref());
        }
        assert_eq!(persistent.tree_position(), (hash, 1, 1));
        // The original application undo must support a real sibling reorg.
        let sibling = B256::repeat_byte(0x86);
        persistent
            .compute_and_commit(parent, sibling, base.base_root(), Vec::new())
            .unwrap();
        assert_eq!(
            persistent
                .read_view_for(sibling)
                .unwrap()
                .unwrap()
                .value(&[0; 32]),
            None
        );
        assert_eq!(view.value(&[0; 32]), Some(&[0x56; 32][..]));
        drop(persistent);
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(reopened.root_for(hash).unwrap(), Some(root));
        assert_eq!(
            reopened
                .prepare_read_view(hash)
                .unwrap()
                .unwrap()
                .value(&[0; 32]),
            Some(&[0x56; 32][..])
        );
    }

    #[test]
    fn read_view_publication_requires_root_match_and_durable_wal() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("read-views.bin");
        let persistent = persistent_store(&base, &snapshot, &path);
        persistent
            .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
            .unwrap();
        let hash = B256::repeat_byte(0x74);
        let ops = vec![operation(2, 5)];
        let root = expected_root(&snapshot, std::slice::from_ref(&ops));
        assert!(
            persistent
                .compute_and_commit(base.base_block_hash(), hash, B256::ZERO, ops.clone())
                .is_err()
        );
        assert!(persistent.read_view_for(hash).unwrap().is_none());
        persistent.inject_wal_fault(WalFault::FailWrite);
        assert!(
            persistent
                .compute_and_commit(base.base_block_hash(), hash, root, ops.clone())
                .is_err()
        );
        assert!(persistent.read_view_for(hash).unwrap().is_none());
        assert!(persistent.prepare_read_view(hash).unwrap().is_none());
        persistent
            .compute_and_commit(base.base_block_hash(), hash, root, ops)
            .unwrap();
        let pinned = persistent.read_view_for(hash).unwrap().unwrap();
        assert_eq!(pinned.value(&[2; 32]), Some(&[5][..]));
        drop(persistent);
        let reopened = persistent_store(&base, &snapshot, &path);
        reopened
            .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
            .unwrap();
        let restored = reopened.prepare_read_view(hash).unwrap().unwrap();
        assert_eq!(restored.root(), root);
        assert_eq!(restored.value(&[2; 32]), pinned.value(&[2; 32]));
    }

    #[test]
    fn candidate_is_published_only_after_root_match() {
        let (store, snapshot) = store();
        let block = B256::repeat_byte(0x20);
        let operations = vec![operation(2, 2)];
        let expected = expected_root(&snapshot, std::slice::from_ref(&operations));
        assert_eq!(
            store
                .compute_candidate(store.base_block_hash(), &operations)
                .unwrap(),
            expected
        );
        assert!(!store.contains(block).unwrap());
        assert!(matches!(
            store.compute_and_commit(
                store.base_block_hash(),
                block,
                B256::repeat_byte(0xff),
                operations.clone(),
            ),
            Err(Gov5QmdbStateRootError::RootMismatch { .. })
        ));
        assert!(!store.contains(block).unwrap());

        assert_eq!(
            store
                .compute_and_commit(store.base_block_hash(), block, expected, operations)
                .unwrap(),
            expected
        );
        assert!(store.contains(block).unwrap());
    }

    #[test]
    fn sibling_candidates_reconstruct_from_their_exact_parent_branch() {
        let (store, snapshot) = store();
        let left = B256::repeat_byte(0x21);
        let right = B256::repeat_byte(0x22);
        let left_ops = vec![operation(2, 2)];
        let right_ops = vec![operation(3, 3)];
        let left_root = expected_root(&snapshot, std::slice::from_ref(&left_ops));
        let right_root = expected_root(&snapshot, std::slice::from_ref(&right_ops));
        store
            .compute_and_commit(store.base_block_hash(), left, left_root, left_ops.clone())
            .unwrap();
        store
            .compute_and_commit(store.base_block_hash(), right, right_root, right_ops)
            .unwrap();

        let child = B256::repeat_byte(0x31);
        let child_ops = vec![operation(4, 4)];
        let child_root = expected_root(&snapshot, &[left_ops, child_ops.clone()]);
        assert_eq!(
            store
                .compute_and_commit(left, child, child_root, child_ops)
                .unwrap(),
            child_root
        );
        assert_eq!(
            store.distance_from_base(store.base_block_hash()).unwrap(),
            Some(0)
        );
        assert_eq!(store.distance_from_base(left).unwrap(), Some(1));
        assert_eq!(store.distance_from_base(child).unwrap(), Some(2));
        assert_eq!(store.parent_for(child).unwrap(), Some(left));
        assert_eq!(store.parent_for(store.base_block_hash()).unwrap(), None);
        assert_eq!(
            store.distance_from_base(B256::repeat_byte(0xFE)).unwrap(),
            None
        );
        assert_ne!(left_root, right_root);
    }

    #[test]
    fn historical_snapshot_and_proof_are_bound_to_exact_block() {
        let (store, snapshot) = store();
        let first = B256::repeat_byte(0x61);
        let second = B256::repeat_byte(0x62);
        let first_ops = vec![operation(2, 2)];
        let second_ops = vec![operation(2, 3), operation(3, 3)];
        let first_root = expected_root(&snapshot, std::slice::from_ref(&first_ops));
        let second_root = expected_root(&snapshot, &[first_ops.clone(), second_ops.clone()]);
        store
            .compute_and_commit(store.base_block_hash(), first, first_root, first_ops)
            .unwrap();
        store
            .compute_and_commit(first, second, second_root, second_ops)
            .unwrap();

        let first_snapshot = store.snapshot_for(first).unwrap().unwrap();
        let first_tree = QmdbCompatTree::from_snapshot(&first_snapshot).unwrap();
        assert_eq!(B256::from(first_tree.root()), first_root);
        assert_eq!(first_tree.get(&[2; 32]), Some([2].as_slice()));

        let first_proof = store.proof_for(first, [2; 32]).unwrap().unwrap();
        assert!(first_proof.verify_for_key(first_root.as_ref(), &[2; 32]));
        assert_eq!(first_proof.value, vec![2]);
        let second_proof = store.proof_for(second, [2; 32]).unwrap().unwrap();
        assert!(second_proof.verify_for_key(second_root.as_ref(), &[2; 32]));
        assert_eq!(second_proof.value, vec![3]);
        assert!(store.proof_for(first, [3; 32]).unwrap().is_none());
        assert!(
            store
                .snapshot_for(B256::repeat_byte(0xff))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn missing_parent_and_depth_limit_fail_closed() {
        let (store, snapshot) = store();
        assert_eq!(
            store.compute_and_commit(
                B256::repeat_byte(0xee),
                B256::repeat_byte(0x20),
                B256::ZERO,
                Vec::new(),
            ),
            Err(Gov5QmdbStateRootError::MissingParent(B256::repeat_byte(
                0xee
            )))
        );

        let shallow = Gov5QmdbStateRootStore::with_max_replay_depth(
            store.base_block_hash(),
            store.base_root(),
            snapshot.clone(),
            1,
        )
        .unwrap();
        let first = B256::repeat_byte(0x40);
        let first_ops = vec![operation(5, 5)];
        let first_root = expected_root(&snapshot, std::slice::from_ref(&first_ops));
        shallow
            .compute_and_commit(
                shallow.base_block_hash(),
                first,
                first_root,
                first_ops.clone(),
            )
            .unwrap();
        let second_ops = vec![operation(6, 6)];
        let second_root = expected_root(&snapshot, &[first_ops, second_ops.clone()]);
        shallow
            .compute_and_commit(first, B256::repeat_byte(0x41), second_root, second_ops)
            .unwrap();
        assert!(matches!(
            shallow.compute_and_commit(
                B256::repeat_byte(0x41),
                B256::repeat_byte(0x42),
                B256::ZERO,
                Vec::new(),
            ),
            Err(Gov5QmdbStateRootError::ReplayDepthExceeded(1))
        ));
    }

    #[test]
    fn production_default_exceeds_legacy_65536_boundary() {
        const {
            assert!(DEFAULT_QMDB_REPLAY_DEPTH > 65_537);
        }
    }

    #[test]
    fn persistent_store_replays_and_rejects_wrong_base() {
        let (store, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("branches.bin");
        let persistent = Gov5QmdbStateRootStore::persistent(
            store.base_block_hash(),
            store.base_root(),
            snapshot.clone(),
            8,
            path.clone(),
        )
        .unwrap();
        let block = B256::repeat_byte(0x51);
        let operations = vec![operation(7, 7)];
        let root = expected_root(&snapshot, std::slice::from_ref(&operations));
        persistent
            .compute_and_commit(persistent.base_block_hash(), block, root, operations)
            .unwrap();

        let reopened = Gov5QmdbStateRootStore::persistent(
            store.base_block_hash(),
            store.base_root(),
            snapshot.clone(),
            8,
            path.clone(),
        )
        .unwrap();
        assert_eq!(reopened.root_for(block).unwrap(), Some(root));
        assert_eq!(
            Gov5QmdbStateRootStore::persistent(
                B256::repeat_byte(0xff),
                store.base_root(),
                snapshot,
                8,
                path,
            )
            .unwrap_err(),
            Gov5QmdbStateRootError::PersistedBaseMismatch
        );
    }

    #[test]
    fn persistent_empty_chain_uses_linear_wal_and_recovers_torn_tail() {
        let (store, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty-chain.bin");
        let persistent = Gov5QmdbStateRootStore::persistent(
            store.base_block_hash(),
            store.base_root(),
            snapshot.clone(),
            512,
            path.clone(),
        )
        .unwrap();
        let mut parent = persistent.base_block_hash();
        for number in 1u64..=256 {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&number.to_le_bytes());
            let hash = B256::from(hash);
            assert_eq!(
                persistent
                    .compute_and_commit(parent, hash, store.base_root(), Vec::new())
                    .unwrap(),
                store.base_root()
            );
            parent = hash;
        }

        let wal = wal_path(&path);
        let valid_len = std::fs::metadata(&wal).unwrap().len();
        assert!(valid_len < 64 * 1024, "WAL unexpectedly large: {valid_len}");
        OpenOptions::new()
            .append(true)
            .open(&wal)
            .unwrap()
            .write_all(&[0xaa, 0xbb, 0xcc])
            .unwrap();

        let reopened = Gov5QmdbStateRootStore::persistent(
            store.base_block_hash(),
            store.base_root(),
            snapshot,
            512,
            path,
        )
        .unwrap();
        assert_eq!(reopened.root_for(parent).unwrap(), Some(store.base_root()));
        assert_eq!(std::fs::metadata(wal).unwrap().len(), valid_len);
    }

    /// The cached tip is an accelerator, so every root it produces must equal
    /// what a cold store computes from the base snapshot for the same blocks.
    #[test]
    fn cached_tip_reproduces_cold_reconstruction() {
        let (warm, snapshot) = store();
        let (cold, _) = store();
        let mut parent = warm.base_block_hash();
        let mut all_ops = Vec::new();

        for block in 0u8..24 {
            let block_hash = B256::repeat_byte(0x30 + block);
            let operations = vec![operation(block, block.wrapping_mul(3))];
            all_ops.push(operations.clone());
            let expected = expected_root(&snapshot, &all_ops);

            // The warm store carries a cached tip from the previous iteration.
            assert_eq!(
                warm.compute_and_commit(parent, block_hash, expected, operations.clone())
                    .unwrap(),
                expected
            );
            // The cold one is rebuilt each time, so it never has a usable cache.
            let (fresh, _) = store();
            for (i, ops) in all_ops.iter().enumerate() {
                let hash = B256::repeat_byte(0x30 + i as u8);
                let prev = if i == 0 {
                    cold.base_block_hash()
                } else {
                    B256::repeat_byte(0x30 + i as u8 - 1)
                };
                fresh
                    .compute_and_commit(
                        prev,
                        hash,
                        expected_root(&snapshot, &all_ops[..=i]),
                        ops.clone(),
                    )
                    .unwrap();
            }
            assert_eq!(
                warm.snapshot_for(block_hash).unwrap(),
                fresh.snapshot_for(block_hash).unwrap(),
                "cached and cold reconstructions diverged at block {block}"
            );
            parent = block_hash;
        }
    }

    /// A fork off an older block cannot resume from a cached tip on the other
    /// branch, and must still produce that fork's own root.
    #[test]
    fn cached_tip_does_not_leak_across_branches() {
        let (store_, snapshot) = store();
        let base = store_.base_block_hash();

        let a_ops = vec![operation(1, 11)];
        let a_hash = B256::repeat_byte(0x41);
        let a_root = expected_root(&snapshot, std::slice::from_ref(&a_ops));
        store_
            .compute_and_commit(base, a_hash, a_root, a_ops.clone())
            .unwrap();

        // Extends A, so the cache now describes A's descendant.
        let a2_ops = vec![operation(2, 22)];
        let a2_hash = B256::repeat_byte(0x42);
        let a2_root = expected_root(&snapshot, &[a_ops, a2_ops.clone()]);
        store_
            .compute_and_commit(a_hash, a2_hash, a2_root, a2_ops)
            .unwrap();

        // Sibling of A off the base: the cached tip is not an ancestor.
        let b_ops = vec![operation(9, 99)];
        let b_hash = B256::repeat_byte(0x4B);
        let b_root = expected_root(&snapshot, std::slice::from_ref(&b_ops));
        assert_eq!(
            store_
                .compute_and_commit(base, b_hash, b_root, b_ops)
                .unwrap(),
            b_root
        );
        assert_ne!(b_root, a2_root);
        assert_eq!(store_.root_for(a2_hash).unwrap(), Some(a2_root));
    }

    /// Resuming from the cache shortens the ancestry walk, so the bound has to
    /// be measured from the base rather than from where the walk started.
    /// Pins that by rejecting at exactly the same block a cache-less store
    /// rejects at — the boundary itself, not a hardcoded guess about it.
    #[test]
    fn cached_tip_rejects_at_the_same_depth_as_a_cold_store() {
        const MAX_DEPTH: usize = 3;

        fn bounded_store(snapshot: &QmdbSnapshot, root: [u8; 32]) -> Gov5QmdbStateRootStore {
            Gov5QmdbStateRootStore::with_max_replay_depth(
                B256::repeat_byte(0x10),
                B256::from(root),
                snapshot.clone(),
                MAX_DEPTH,
            )
            .unwrap()
        }

        let mut base = QmdbCompatTree::new();
        base.set([1; 32], vec![1]);
        let snapshot = base.snapshot();
        let base_root = base.root();

        let warm = bounded_store(&snapshot, base_root);
        let mut parent = warm.base_block_hash();
        let mut all_ops: Vec<Vec<QmdbOperation>> = Vec::new();
        let mut first_rejected = None;

        for block in 0u8..8 {
            let operations = vec![operation(block, block)];
            all_ops.push(operations.clone());
            let hash = B256::repeat_byte(0x50 + block);
            let root = expected_root(&snapshot, &all_ops);

            // The warm store has a cached tip from the previous block; the cold
            // one is built from scratch and replays the whole ancestry.
            let cold = bounded_store(&snapshot, base_root);
            let mut cold_parent = cold.base_block_hash();
            let mut cold_result = None;
            for (i, ops) in all_ops.iter().enumerate() {
                let h = B256::repeat_byte(0x50 + i as u8);
                cold_result = Some(cold.compute_and_commit(
                    cold_parent,
                    h,
                    expected_root(&snapshot, &all_ops[..=i]),
                    ops.clone(),
                ));
                cold_parent = h;
            }

            let warm_result = warm.compute_and_commit(parent, hash, root, operations);
            let warm_depth_error = matches!(
                warm_result,
                Err(Gov5QmdbStateRootError::ReplayDepthExceeded(MAX_DEPTH))
            );
            let cold_depth_error = matches!(
                cold_result,
                Some(Err(Gov5QmdbStateRootError::ReplayDepthExceeded(MAX_DEPTH)))
            );
            assert_eq!(
                warm_depth_error, cold_depth_error,
                "cached and cold stores disagreed about the depth bound at block {block}"
            );
            if warm_depth_error {
                first_rejected = Some(block);
                break;
            }
            all_ops.truncate(usize::from(block) + 1);
            parent = hash;
        }

        assert!(
            first_rejected.is_some(),
            "the bound never triggered, so the test proved nothing"
        );
    }

    /// Measures how QMDB import and archive reads scale with chain depth.
    ///
    /// Imports reuse the in-place tree at the committed tip. This measurement
    /// checks that growing retained history does not reintroduce a full replay
    /// on every import, and reports the archive-read cost separately.
    ///
    ///   cargo test -p n42-node --release qmdb_replay_scaling --     ///     --ignored --nocapture
    ///
    /// Compare per-block import time with the configured slot. The growth rate
    /// between depths matters more than any single value: if it is linear in
    /// depth, the store needs a base-checkpoint fold before a long run, and
    /// the depth at which import crosses the slot budget is the deadline.
    #[test]
    #[ignore = "measurement, not a correctness gate"]
    fn qmdb_replay_scaling_by_depth() {
        // 32 keys per block, roughly a small real block's write footprint.
        const OPS_PER_BLOCK: usize = 32;

        fn block_ops(block: usize) -> Vec<QmdbOperation> {
            (0..OPS_PER_BLOCK)
                .map(|k| {
                    let mut key = [0u8; 32];
                    key[..8].copy_from_slice(&((block * OPS_PER_BLOCK + k) as u64).to_le_bytes());
                    QmdbOperation {
                        key,
                        value: Some(vec![(block % 251) as u8; 32]),
                    }
                })
                .collect()
        }

        for depth in [300usize, 600, 1_200] {
            let (store, _snapshot) = store();
            let mut parent = store.base_block_hash();
            let mut tip = parent;
            let mut last_import = std::time::Duration::ZERO;
            let total_start = std::time::Instant::now();

            for block in 0..depth {
                let block_hash = B256::from(blake3::hash(&block.to_le_bytes()).as_bytes());
                let operations = block_ops(block);
                let root = store.compute_candidate(parent, &operations).unwrap();
                let start = std::time::Instant::now();
                store
                    .compute_and_commit(parent, block_hash, root, operations)
                    .unwrap();
                last_import = start.elapsed();
                parent = block_hash;
                tip = block_hash;
            }
            let build_secs = total_start.elapsed().as_secs_f64();

            let start = std::time::Instant::now();
            assert!(store.snapshot_for(tip).unwrap().is_some());
            let archive_ms = start.elapsed().as_secs_f64() * 1000.0;

            println!(
                "depth {depth}: import of the tip block {:.0}ms ({:.2}% of an 8s slot),                  archive snapshot_for {archive_ms:.0}ms holding the import mutex,                  building the chain took {build_secs:.1}s",
                last_import.as_secs_f64() * 1000.0,
                last_import.as_secs_f64() / 8.0 * 100.0,
            );
        }
    }
    fn persistent_store(
        base: &Gov5QmdbStateRootStore,
        snapshot: &QmdbSnapshot,
        path: &Path,
    ) -> Gov5QmdbStateRootStore {
        Gov5QmdbStateRootStore::persistent(
            base.base_block_hash(),
            base.base_root(),
            snapshot.clone(),
            64,
            path.to_path_buf(),
        )
        .unwrap()
    }

    #[test]
    fn borrowed_wal_record_encodes_identically_to_the_owned_record() {
        let block = StoredQmdbBlock {
            parent_hash: B256::repeat_byte(0x31),
            root: B256::repeat_byte(0x32),
            operations: vec![operation(2, 2), operation(3, 0)],
        };
        let block_hash = B256::repeat_byte(0x33);
        let owned = bincode::serialize(&PersistedQmdbWalRecord {
            block_hash,
            block: block.clone(),
        })
        .unwrap();
        let borrowed = bincode::serialize(&PersistedQmdbWalRecordRef {
            block_hash,
            block: StoredQmdbBlockRef {
                parent_hash: block.parent_hash,
                root: block.root,
                operations: &block.operations,
            },
        })
        .unwrap();
        assert_eq!(owned, borrowed);
        let decoded: PersistedQmdbWalRecord = bincode::deserialize(&borrowed).unwrap();
        assert_eq!(decoded.block_hash, block_hash);
        assert_eq!(decoded.block, block);
    }

    /// A block whose WAL append fails must not be committed: it leaves the
    /// in-memory graph, the cached tip and the file exactly as they were, and
    /// a store reopened from disk does not know it. A retry then succeeds.
    #[test]
    fn wal_append_failure_rolls_back_the_insert() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal-failure.bin");
        let persistent = persistent_store(&base, &snapshot, &path);

        let first_ops = vec![operation(2, 2)];
        let first = B256::repeat_byte(0x21);
        let first_root = expected_root(&snapshot, std::slice::from_ref(&first_ops));
        persistent
            .compute_and_commit(base.base_block_hash(), first, first_root, first_ops.clone())
            .unwrap();
        let wal = wal_path(&path);
        let durable_len = std::fs::metadata(&wal).unwrap().len();

        let second_ops = vec![operation(3, 3)];
        let second = B256::repeat_byte(0x22);
        let second_root = expected_root(&snapshot, &[first_ops.clone(), second_ops.clone()]);
        persistent.inject_wal_fault(WalFault::FailWrite);
        let error = persistent
            .compute_and_commit(first, second, second_root, second_ops.clone())
            .unwrap_err();
        assert!(
            matches!(error, Gov5QmdbStateRootError::Persistence(_)),
            "unexpected error: {error:?}"
        );

        assert!(!persistent.contains(second).unwrap());
        assert_eq!(persistent.root_for(second).unwrap(), None);
        assert_eq!(persistent.parent_for(second).unwrap(), None);
        assert_eq!(persistent.retained_block_count().unwrap(), 1);
        assert!(!persistent.wal_in_flight());
        {
            let state = persistent.state.lock().unwrap();
            assert!(!state.blocks.contains_key(&second));
            assert_eq!(
                state.tree_at, first,
                "the tree must step back to the last durable block"
            );
        }
        assert_eq!(
            std::fs::metadata(&wal).unwrap().len(),
            durable_len,
            "the torn frame must be rolled back on disk"
        );
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(reopened.root_for(first).unwrap(), Some(first_root));
        assert_eq!(reopened.root_for(second).unwrap(), None);
        drop(reopened);

        assert_eq!(
            persistent
                .compute_and_commit(first, second, second_root, second_ops)
                .unwrap(),
            second_root
        );
        assert!(persistent.contains(second).unwrap());
        drop(persistent);
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(reopened.root_for(second).unwrap(), Some(second_root));
    }

    /// When the torn frame cannot be truncated, `len` no longer describes the
    /// file. The store must refuse further commits rather than append behind
    /// the garbage, and a reopen recovers the durable prefix from disk.
    #[test]
    fn wal_rollback_failure_poisons_the_handle_until_reopen() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal-poison.bin");
        let persistent = persistent_store(&base, &snapshot, &path);

        let first_ops = vec![operation(2, 2)];
        let first = B256::repeat_byte(0x21);
        let first_root = expected_root(&snapshot, std::slice::from_ref(&first_ops));
        persistent
            .compute_and_commit(base.base_block_hash(), first, first_root, first_ops.clone())
            .unwrap();
        let wal = wal_path(&path);
        let durable_len = std::fs::metadata(&wal).unwrap().len();

        let second_ops = vec![operation(3, 3)];
        let second = B256::repeat_byte(0x22);
        let second_root = expected_root(&snapshot, &[first_ops.clone(), second_ops.clone()]);
        persistent.inject_wal_fault(WalFault::FailWriteAndRollback);
        let error = persistent
            .compute_and_commit(first, second, second_root, second_ops.clone())
            .unwrap_err();
        assert!(
            matches!(&error, Gov5QmdbStateRootError::Persistence(reason) if reason.contains("rollback")),
            "unexpected error: {error:?}"
        );
        assert!(!persistent.contains(second).unwrap());
        assert!(!persistent.wal_in_flight());
        let torn_len = std::fs::metadata(&wal).unwrap().len();
        assert!(torn_len > durable_len, "the torn half-frame stays on disk");

        // Every later commit is refused without touching the file; reads and
        // candidates on the durable graph still work.
        let error = persistent
            .compute_and_commit(first, second, second_root, second_ops.clone())
            .unwrap_err();
        assert!(
            matches!(&error, Gov5QmdbStateRootError::Persistence(reason) if reason.contains("failed rollback")),
            "unexpected error: {error:?}"
        );
        assert!(!persistent.contains(second).unwrap());
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), torn_len);
        assert_eq!(persistent.root_for(first).unwrap(), Some(first_root));
        assert_eq!(
            persistent.compute_candidate(first, &second_ops).unwrap(),
            second_root
        );
        drop(persistent);

        // Reopen: recovery truncates the torn tail, keeps the durable prefix,
        // and commits resume.
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), durable_len);
        assert_eq!(reopened.root_for(first).unwrap(), Some(first_root));
        assert_eq!(reopened.root_for(second).unwrap(), None);
        assert_eq!(
            reopened
                .compute_and_commit(first, second, second_root, second_ops)
                .unwrap(),
            second_root
        );
        drop(reopened);
        let reopened = persistent_store(&base, &snapshot, &path);
        assert_eq!(reopened.root_for(second).unwrap(), Some(second_root));
    }

    /// The WAL write and fsync run with the `state` lock released: while a
    /// commit is stalled inside its append, a candidate on top of the pending
    /// block and archive reads of durable blocks proceed immediately, and the
    /// pending block stays invisible to archive readers until it is durable.
    #[test]
    fn wal_append_does_not_hold_the_state_lock() {
        const DELAY: std::time::Duration = std::time::Duration::from_millis(400);

        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal-delay.bin");
        let persistent = Arc::new(persistent_store(&base, &snapshot, &path));
        persistent.state.lock().unwrap().operations_budget = 1;
        persistent
            .enable_read_views(std::num::NonZeroUsize::new(2).unwrap())
            .unwrap();

        let first_ops = vec![operation(2, 2)];
        let first = B256::repeat_byte(0x21);
        let first_root = expected_root(&snapshot, std::slice::from_ref(&first_ops));
        persistent
            .compute_and_commit(base.base_block_hash(), first, first_root, first_ops.clone())
            .unwrap();

        let mut second_ops = read_overlap_operations(3);
        second_ops.push(operation(3, 3));
        let second = B256::repeat_byte(0x22);
        let second_root = expected_root(&snapshot, &[first_ops.clone(), second_ops.clone()]);
        persistent.inject_wal_fault(WalFault::Delay(DELAY));
        let committer = Arc::clone(&persistent);
        let commit_ops = second_ops.clone();
        let commit_started = std::time::Instant::now();
        let commit = std::thread::spawn(move || {
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let result = committer.compute_and_commit(first, second, second_root, commit_ops);
            assert_eq!(
                read_overlap_counts(&snapshotter).0,
                u64::from(QmdbReadView::supports_parallel_updates(8193))
            );
            result
        });
        let wait_started = std::time::Instant::now();
        while !persistent.wal_in_flight() {
            assert!(
                wait_started.elapsed() < std::time::Duration::from_secs(5),
                "commit never reached its WAL append"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let third_ops = vec![operation(4, 4)];
        {
            let state = persistent.state.lock().unwrap();
            assert!(state.blocks[&first].operations.is_none());
            assert!(state.blocks[&second].operations.is_some());
            assert!(state.blocks[&second].wal.is_none());
        }
        let reads_started = std::time::Instant::now();
        let candidate = persistent.compute_candidate(second, &third_ops).unwrap();
        assert!(!persistent.contains(second).unwrap());
        assert_eq!(persistent.root_for(second).unwrap(), None);
        assert_eq!(persistent.root_for(first).unwrap(), Some(first_root));
        assert!(persistent.snapshot_for(first).unwrap().is_some());
        assert!(persistent.read_view_for(second).unwrap().is_none());
        assert_eq!(
            persistent
                .read_view_for(first)
                .unwrap()
                .unwrap()
                .value(&[2; 32]),
            Some(&[2][..])
        );
        let reads_elapsed = reads_started.elapsed();
        assert!(
            reads_elapsed < DELAY / 4,
            "reads were blocked behind the WAL append for {reads_elapsed:?}"
        );

        assert_eq!(commit.join().unwrap().unwrap(), second_root);
        assert!(
            commit_started.elapsed() >= DELAY,
            "the injected stall must have been inside the commit"
        );
        assert!(persistent.contains(second).unwrap());
        assert!(
            persistent.state.lock().unwrap().blocks[&second]
                .operations
                .is_none()
        );
        assert_eq!(persistent.root_for(second).unwrap(), Some(second_root));
        assert_eq!(
            persistent
                .read_view_for(second)
                .unwrap()
                .unwrap()
                .value(&[3; 32]),
            Some(&[3][..])
        );
        assert_eq!(
            candidate,
            expected_root(&snapshot, &[first_ops, second_ops, third_ops]),
            "a candidate built on the in-flight block must equal the cold reconstruction"
        );
    }

    #[test]
    fn tip_cache_metric_counts_resumed_and_cold_reconstructions() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (store, snapshot) = store();
        let first_ops = vec![operation(2, 2)];
        let first = B256::repeat_byte(0x21);
        let first_root = expected_root(&snapshot, std::slice::from_ref(&first_ops));
        // Hit: the tree stands at the base, which is the parent.
        store
            .compute_and_commit(
                store.base_block_hash(),
                first,
                first_root,
                first_ops.clone(),
            )
            .unwrap();
        // Hit: the candidate builds on the committed tip the tree stands at.
        store.compute_candidate(first, &[operation(3, 3)]).unwrap();
        // Miss: a sibling branch off the base makes the tree step back.
        store
            .compute_candidate(store.base_block_hash(), &[operation(4, 4)])
            .unwrap();

        let outcomes: HashMap<String, u64> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, _, _, _)| key.key().name() == "n42_qmdb_tip_cache_total")
            .map(|(key, _, _, value)| {
                let outcome = key
                    .key()
                    .labels()
                    .find(|label| label.key() == "outcome")
                    .map(|label| label.value().to_string())
                    .unwrap();
                let DebugValue::Counter(count) = value else {
                    panic!("counter expected");
                };
                (outcome, count)
            })
            .collect();
        assert_eq!(outcomes.get("hit"), Some(&2));
        assert_eq!(outcomes.get("miss"), Some(&1));
    }

    /// The in-place tree walks to any retained block and back: siblings,
    /// deeper forks, and a return to the base, each time with the root the
    /// cold reconstruction gives, and it never forgets its way back.
    #[test]
    fn the_tree_walks_the_graph_in_place_and_returns_to_the_base() {
        let (store, snapshot) = store();
        let base = store.base_block_hash();
        let a_ops = vec![operation(2, 2), operation(3, 3)];
        let b_ops = vec![operation(2, 9), operation(4, 4)];
        let c_ops = vec![operation(3, 7)];
        let a = B256::repeat_byte(0xA1);
        let b = B256::repeat_byte(0xB1);
        let c = B256::repeat_byte(0xC1);
        let a_root = expected_root(&snapshot, std::slice::from_ref(&a_ops));
        let b_root = expected_root(&snapshot, &[a_ops.clone(), b_ops.clone()]);
        let c_root = expected_root(&snapshot, &[a_ops.clone(), c_ops.clone()]);
        store
            .compute_and_commit(base, a, a_root, a_ops.clone())
            .unwrap();
        store
            .compute_and_commit(a, b, b_root, b_ops.clone())
            .unwrap();
        assert_eq!(store.tree_position(), (b, 2, 2));
        // A sibling of b: the tree steps back to a, prices, and stays at a.
        assert_eq!(store.compute_candidate(a, &c_ops).unwrap(), c_root);
        assert_eq!(store.tree_position(), (a, 1, 1));
        store
            .compute_and_commit(a, c, c_root, c_ops.clone())
            .unwrap();
        assert_eq!(store.tree_position(), (c, 2, 2));
        // Back to b's branch (revert c, replay b) and to the base.
        assert_eq!(
            store.compute_candidate(b, &[operation(5, 5)]).unwrap(),
            expected_root(
                &snapshot,
                &[a_ops.clone(), b_ops.clone(), vec![operation(5, 5)]]
            )
        );
        assert_eq!(store.tree_position(), (b, 2, 2));
        assert_eq!(
            store.compute_candidate(base, &[operation(6, 6)]).unwrap(),
            expected_root(&snapshot, &[vec![operation(6, 6)]])
        );
        assert_eq!(store.tree_position(), (base, 0, 0));
        // And forward again to c, replaying two retained blocks.
        assert_eq!(store.compute_candidate(c, &[]).unwrap(), c_root);
        assert_eq!(store.tree_position(), (c, 2, 2));
        assert_eq!(store.root_for(b).unwrap(), Some(b_root));
    }

    /// A base file written from the tree restores to the same root and
    /// carries the block it was taken at.
    #[test]
    fn a_base_file_round_trips_the_tree_at_the_committed_tip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("branches.bin");
        let (_, snapshot) = store();
        let base = B256::repeat_byte(0x10);
        let base_root = B256::from(QmdbCompatTree::from_snapshot(&snapshot).unwrap().root());
        let store = Gov5QmdbStateRootStore::persistent(
            base,
            base_root,
            snapshot.clone(),
            DEFAULT_QMDB_REPLAY_DEPTH,
            path.clone(),
        )
        .unwrap()
        .with_identity(QmdbBaseIdentity {
            chain_id: 94,
            genesis_hash: B256::repeat_byte(0x42),
            block_number: 100,
        });
        let ops = vec![operation(2, 2)];
        let first = B256::repeat_byte(0x21);
        let first_root = expected_root(&snapshot, std::slice::from_ref(&ops));
        store
            .compute_and_commit(base, first, first_root, ops)
            .unwrap();
        assert_eq!(store.write_base_file().unwrap(), Some((first, 101)));
        let (mut tree, header) =
            Gov5QmdbStateRootStore::read_base_file(&base_file_path(&path)).unwrap();
        assert_eq!(B256::from(tree.root()), first_root);
        assert_eq!(header.block_number, 101);
        assert_eq!(B256::from(header.block_hash), first);
        assert_eq!(header.chain_id, 94);
        // A store opened on that base checks the root and starts there.
        let reopened = Gov5QmdbStateRootStore::from_leaf_tree(
            first,
            first_root,
            tree,
            DEFAULT_QMDB_REPLAY_DEPTH,
        )
        .unwrap();
        assert_eq!(reopened.base_root(), first_root);
        assert_eq!(
            reopened
                .compute_candidate(first, &[operation(3, 3)])
                .unwrap(),
            expected_root(&snapshot, &[vec![operation(2, 2)], vec![operation(3, 3)]])
        );
    }

    #[test]
    fn memory_store_metadata_and_base_export_report_the_authenticated_frontier() {
        let (store, _) = store();
        let base = store.base_block_hash();
        assert!(!store.wal_enabled());
        assert_eq!(
            store.base_identity(),
            QmdbBaseIdentity {
                chain_id: 0,
                genesis_hash: B256::ZERO,
                block_number: 0,
            }
        );
        let (live_entries, next_slot, twig_count) = store.tree_stats().unwrap();
        assert_eq!(live_entries, 1);
        assert!(next_slot >= 1);
        assert!(twig_count >= 1);
        assert_eq!(store.retained_block_count().unwrap(), 0);
        assert_eq!(store.write_base_file().unwrap(), None);
        assert_eq!(store.root_for(base).unwrap(), Some(store.base_root()));
    }

    #[test]
    fn persistent_open_refuses_unknown_checkpoint_versions_without_rewriting_them() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unknown-version.bin");
        let persistent = persistent_store(&base, &snapshot, &path);
        drop(persistent);

        let mut checkpoint: PersistedQmdbBranchState =
            bincode::deserialize(&std::fs::read(&path).unwrap()).unwrap();
        checkpoint.version = PERSISTED_BRANCH_STATE_VERSION + 1;
        let bytes = bincode::serialize(&checkpoint).unwrap();
        std::fs::write(&path, &bytes).unwrap();

        assert_eq!(
            Gov5QmdbStateRootStore::persistent(
                base.base_block_hash(),
                base.base_root(),
                snapshot,
                DEFAULT_QMDB_REPLAY_DEPTH,
                path.clone(),
            )
            .unwrap_err(),
            Gov5QmdbStateRootError::PersistedBaseMismatch
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn pending_tip_durability_prevents_exporting_an_uncommitted_base() {
        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending-base.bin");
        let persistent = persistent_store(&base, &snapshot, &path);
        {
            let mut state = persistent.state.lock().unwrap();
            state.pending_durable = Some(state.tree_at);
        }

        assert_eq!(persistent.write_base_file().unwrap(), None);
        assert!(!base_file_path(&path).exists());
        assert_eq!(
            persistent.root_for(persistent.base_block_hash()).unwrap(),
            Some(base.base_root())
        );
    }

    #[test]
    fn cold_operation_reads_fail_closed_when_the_wal_locator_is_missing() {
        let block = IndexedQmdbBlock {
            parent_hash: B256::repeat_byte(1),
            root: B256::repeat_byte(2),
            operations: None,
            wal: None,
        };
        assert!(matches!(
            block.operations(B256::repeat_byte(3)),
            Err(Gov5QmdbStateRootError::Persistence(reason))
                if reason == "QMDB operations have no backing record"
        ));
    }

    #[test]
    fn atomic_checkpoint_write_creates_parent_directories_and_replaces_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("state.bin");
        atomic_write(&path, b"first checkpoint").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first checkpoint");

        atomic_write(&path, b"replacement checkpoint").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement checkpoint");
        assert!(!path.with_extension("tmp").exists());
    }

    /// Measurement, not a gate: how long a commit holds the shared `state`
    /// mutex versus how long its WAL append and fsync take. Run with
    /// `--ignored --nocapture` on a persistent store so the WAL path is live.
    #[test]
    #[ignore = "measurement, not a correctness gate"]
    fn qmdb_commit_lock_hold_vs_wal_append() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        const BLOCKS: usize = 200;
        const OPS_PER_BLOCK: usize = 32;

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (base, snapshot) = store();
        let dir = tempfile::tempdir().unwrap();
        let persistent = Gov5QmdbStateRootStore::persistent(
            base.base_block_hash(),
            base.base_root(),
            snapshot,
            DEFAULT_QMDB_REPLAY_DEPTH,
            dir.path().join("qmdb-lock-hold.bin"),
        )
        .unwrap();
        let mut parent = persistent.base_block_hash();
        let started = std::time::Instant::now();
        for block in 0..BLOCKS {
            let operations: Vec<QmdbOperation> = (0..OPS_PER_BLOCK)
                .map(|k| {
                    let mut key = [0u8; 32];
                    key[..8].copy_from_slice(&((block * OPS_PER_BLOCK + k) as u64).to_le_bytes());
                    QmdbOperation {
                        key,
                        value: Some(vec![(block % 251) as u8; 32]),
                    }
                })
                .collect();
            let block_hash = B256::from(blake3::hash(&block.to_le_bytes()).as_bytes());
            let root = persistent.compute_candidate(parent, &operations).unwrap();
            persistent
                .compute_and_commit(parent, block_hash, root, operations)
                .unwrap();
            parent = block_hash;
        }
        let total_ms = started.elapsed().as_secs_f64() * 1000.0;

        let mut rows = Vec::new();
        for (key, _, _, value) in snapshotter.snapshot().into_vec() {
            let DebugValue::Histogram(samples) = value else {
                continue;
            };
            let name = key.key().name().to_string();
            let labels: Vec<String> = key
                .key()
                .labels()
                .map(|label| format!("{}={}", label.key(), label.value()))
                .collect();
            let mut sorted: Vec<f64> = samples.into_iter().map(|v| v.into_inner()).collect();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let n = sorted.len();
            let mean = sorted.iter().sum::<f64>() / n.max(1) as f64;
            let p50 = sorted[n / 2];
            let p99 = sorted[(n * 99 / 100).min(n - 1)];
            let max = sorted[n - 1];
            rows.push(format!(
                "{name}{{{}}}: n={n} mean={mean:.3}ms p50={p50:.3}ms p99={p99:.3}ms max={max:.3}ms",
                labels.join(",")
            ));
        }
        rows.sort();
        println!(
            "qmdb commit lock-hold measurement: {BLOCKS} blocks x {OPS_PER_BLOCK} ops in {total_ms:.1}ms"
        );
        for row in rows {
            println!("  {row}");
        }
    }

    /// Actual store commit timing, including framing, fsync and optional read
    /// view derivation. Oracle root calculation and restart are outside timing.
    #[test]
    #[ignore = "measurement, not a correctness gate"]
    fn bench_persistent_commit_path() {
        use alloy_primitives::U256;
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        use n42_twig_core::qmdb_compat::{encode_gov5_account_value, gov5_account_key};
        let keys = std::env::var("N42_COMMIT_BENCH_KEYS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(200_000);
        let blocks = std::env::var("N42_COMMIT_BENCH_BLOCKS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(3);
        let reads = match std::env::var("N42_COMMIT_BENCH_READS").as_deref() {
            Ok("0") => false,
            Err(_) | Ok("1") => true,
            Ok(other) => panic!("invalid read benchmark mode {other}"),
        };
        let overlap = match std::env::var("N42_COMMIT_BENCH_OVERLAP").as_deref() {
            Ok("0") => false,
            Err(_) | Ok("1") => true,
            Ok(other) => panic!("invalid overlap benchmark mode {other}"),
        };
        let preparation =
            std::env::var("N42_COMMIT_BENCH_PREPARATION").unwrap_or_else(|_| "none".into());
        assert!(matches!(
            preparation.as_str(),
            "none" | "discard" | "retain"
        ));
        assert!(keys > 0 && blocks > 0);
        let address = |n: u64| {
            let mut address = [0u8; 20];
            address[12..].copy_from_slice(&n.to_be_bytes());
            address
        };
        let operations = |count: u64, generation: u64| -> Vec<QmdbOperation> {
            (0..count)
                .map(|n| QmdbOperation {
                    key: gov5_account_key(&address(n)),
                    value: Some(encode_gov5_account_value(
                        generation,
                        &U256::from(generation * 1_000_000_000).to_be_bytes(),
                        &B256::ZERO.0,
                    )),
                })
                .collect()
        };
        let mut reference = QmdbLeafTree::new();
        let base_root = B256::from(reference.apply_sorted_ops(operations(keys, 1)).unwrap());
        let base_tree = reference.clone();
        let base_hash = B256::repeat_byte(0x77);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bench-store.bin");
        let store = Gov5QmdbStateRootStore::persistent_from_leaf_tree(
            base_hash,
            base_root,
            reference.clone(),
            DEFAULT_QMDB_REPLAY_DEPTH,
            path.clone(),
        )
        .unwrap();
        store.read_overlap.store(overlap, Ordering::Relaxed);
        println!("overlap_bench enabled={overlap}");
        if reads {
            store
                .enable_read_views(std::num::NonZeroUsize::new(64).unwrap())
                .unwrap();
            store.prepare_read_view(base_hash).unwrap().unwrap();
        }
        let mut parent = base_hash;
        for generation in 2..blocks + 2 {
            let mut ops = operations(keys.min(147_000), generation);
            let root = B256::from(reference.apply_sorted_ops(ops.clone()).unwrap());
            let hash = B256::from(blake3::hash(&generation.to_le_bytes()).as_bytes());
            // Builder and import independently produce their deltas. Their
            // construction/copy is outside both timings, like EVM execution.
            let mut builder_ops = if preparation == "none" {
                Vec::new()
            } else {
                ops.clone()
            };
            let start = std::time::Instant::now();
            let mut retained = false;
            if preparation != "none" {
                builder_ops.sort_unstable_by_key(|op| op.key);
                ops.sort_unstable_by_key(|op| op.key);
                let candidate = if preparation == "retain" {
                    store.prepare_candidate(parent, builder_ops).unwrap()
                } else {
                    let root = store.compute_candidate(parent, &builder_ops).unwrap();
                    drop(builder_ops);
                    root
                };
                assert_eq!(candidate, root);
                retained = store.state.lock().unwrap().prepared.is_some();
                assert_eq!(retained, preparation == "retain");
            }
            let candidate_ms = start.elapsed().as_secs_f64() * 1000.0;
            let commit_start = std::time::Instant::now();
            if preparation == "none" {
                ops.sort_unstable_by_key(|op| op.key);
            }
            let committed = store.compute_and_commit(parent, hash, root, ops).unwrap();
            let commit_ms = commit_start.elapsed().as_secs_f64() * 1000.0;
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            let joined = read_overlap_counts(&snapshotter).0;
            let eligible = reads
                && overlap
                && preparation == "none"
                && QmdbReadView::supports_parallel_updates(keys.min(147_000) as usize);
            assert_eq!(joined, u64::from(eligible));
            println!("overlap_bench generation={generation} joined={joined}");
            assert_eq!(committed, root);
            assert!(store.contains(hash).unwrap());
            assert_eq!(B256::from(store.state.lock().unwrap().tree.root()), root);
            if reads {
                assert_eq!(
                    store
                        .read_view_for(hash)
                        .unwrap()
                        .unwrap()
                        .account(&alloy_primitives::Address::from(address(0)))
                        .unwrap()
                        .unwrap()
                        .nonce,
                    generation
                );
            }
            println!(
                "commit_bench reads={} keys={keys} updates={} generation={generation} elapsed_ms={elapsed_ms:.3} root={root} wal_bytes={}",
                u8::from(reads),
                keys.min(147_000),
                std::fs::metadata(wal_path(&path)).unwrap().len()
            );
            println!(
                "prepare_bench mode={preparation} retained={retained} generation={generation} candidate_ms={candidate_ms:.3} commit_ms={commit_ms:.3}"
            );
            parent = hash;
        }
        drop(store);
        let reopened = Gov5QmdbStateRootStore::persistent_from_leaf_tree(
            base_hash,
            base_root,
            base_tree,
            DEFAULT_QMDB_REPLAY_DEPTH,
            path,
        )
        .unwrap();
        assert_eq!(
            reopened.root_for(parent).unwrap(),
            Some(B256::from(reference.root()))
        );
        assert_eq!(
            reopened
                .prepare_read_view(parent)
                .unwrap()
                .unwrap()
                .account(&alloy_primitives::Address::from(address(0)))
                .unwrap()
                .unwrap()
                .nonce,
            blocks + 1
        );
        println!("commit_bench restart_verified=true");
    }
}
