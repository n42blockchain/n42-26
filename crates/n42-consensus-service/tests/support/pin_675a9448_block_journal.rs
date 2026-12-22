//! The pin's block-journal read path, frozen: `BlockJournal::open` and what
//! it needs, `is_durable` and `records`, from
//! `crates/n42-consensus-service/src/block_journal.rs` at 675a9448, copied
//! verbatim (lines 34-357, 379-383, 471-474, 779-789 and 800-810). The tree's
//! own `open` syncs the directory at every start since the durability audit
//! of 2026-12-22; the rollback tests run this copy, and
//! `view_entry_journal.rs` checks its text against the pin's hashes.

use alloy_primitives::B256;
use alloy_rpc_types_engine::ExecutionData;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

/// File name of the journal inside the consensus data directory.
pub const BLOCK_JOURNAL_FILE: &str = "blocks.journal";

const FRAME_MAGIC: [u8; 4] = *b"N42J";
const FRAME_VERSION: u8 = 1;
const FRAME_HEADER_BYTES: usize = 4 + 1 + 3 + 4 + 32;
/// Largest record accepted. A full native block is tens of MiB.
const MAX_RECORD_BYTES: u32 = 1 << 30;
/// Block data staged (held in memory, not yet durable) at most.
const MAX_STAGED_BLOCKS: usize = 256;
/// Longest unpersisted ancestry one append may write.
const MAX_ANCESTOR_WALK: usize = 4096;
/// Dead space below which compaction is not worth a rewrite.
const COMPACT_MIN_DEAD_BYTES: u64 = 64 << 20;
/// Live journal size above which every append warns: the execution layer's
/// persistence is far behind the chain.
const WARN_LIVE_BYTES: u64 = 4 << 30;

/// The execution layer's persisted chain, as far as the journal needs it.
pub trait PersistedChain: Send + Sync {
    /// Highest block number durably committed by the execution layer (a
    /// synced commit: reth `save_blocks` with static files, RocksDB and MDBX
    /// in `Durable` mode). `None` when unknown.
    fn persisted_number(&self) -> Option<u64>;

    /// Hash of the persisted canonical block at `number`, for `number` at or
    /// below [`Self::persisted_number`].
    fn persisted_hash(&self, number: u64) -> Option<B256>;
}

/// A [`PersistedChain`] built from two closures over the execution layer's
/// provider, so the node binary need not name the provider type here.
pub struct FnPersistedChain<N, H> {
    number: N,
    hash: H,
}

impl<N, H> FnPersistedChain<N, H>
where
    N: Fn() -> Option<u64> + Send + Sync,
    H: Fn(u64) -> Option<B256> + Send + Sync,
{
    pub const fn new(number: N, hash: H) -> Self {
        Self { number, hash }
    }
}

impl<N, H> PersistedChain for FnPersistedChain<N, H>
where
    N: Fn() -> Option<u64> + Send + Sync,
    H: Fn(u64) -> Option<B256> + Send + Sync,
{
    fn persisted_number(&self) -> Option<u64> {
        (self.number)()
    }

    fn persisted_hash(&self, number: u64) -> Option<B256> {
        (self.hash)(number)
    }
}

/// One journalled block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    pub block_hash: B256,
    pub parent_hash: B256,
    pub number: u64,
    pub view: u64,
    /// The block's native (Gov5 / Profile-1) header RLP when the node knew
    /// it at append time; a restart needs it to admit the block again.
    pub native_header: Option<Vec<u8>>,
    /// bincode `BlockDataBroadcast`: the block exactly as the block-data
    /// path carries it (payload possibly zstd-compressed).
    pub block_data: Vec<u8>,
}

/// Result of [`BlockJournal::ensure_durable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// The block and its unpersisted ancestors are durable.
    Durable(AppendStats),
    /// The data of `missing` is not staged here yet.
    Unavailable { missing: B256 },
}

/// What one durability call wrote.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AppendStats {
    /// Blocks appended (0 when already durable or persisted).
    pub blocks: usize,
    /// Bytes appended, frame headers included.
    pub bytes: u64,
    /// Time to build and write the frames, microseconds.
    pub write_us: u64,
    /// Time in `fdatasync`, microseconds.
    pub sync_us: u64,
}

/// What [`BlockJournal::open`] found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpenReport {
    pub records: usize,
    pub truncated_bytes: u64,
    pub truncation_reason: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct DurableMeta {
    number: u64,
    view: u64,
    offset: u64,
    len: u64,
}

enum StagedSource {
    Data(Arc<Vec<u8>>),
    Execution {
        data: Box<ExecutionData>,
        timestamp: u64,
    },
}

struct Staged {
    view: u64,
    source: StagedSource,
}

struct Inner {
    file: File,
    len: u64,
    live_bytes: u64,
    durable: HashMap<B256, DurableMeta>,
    staged: HashMap<B256, Staged>,
    staged_order: VecDeque<B256>,
    lineage: Lineage,
    /// Height of the highest block consensus finalized (committed and made
    /// canonical). A journal entry at or below it whose height the
    /// execution layer persisted under another hash is a dead fork.
    finalized_number: Option<u64>,
}

/// The block journal. Shared between the vote log (appends before R2) and
/// the orchestrator (stages block data, replays on restart, compacts).
pub struct BlockJournal {
    path: PathBuf,
    inner: Mutex<Inner>,
    persisted: RwLock<Option<Arc<dyn PersistedChain>>>,
}

impl std::fmt::Debug for BlockJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockJournal")
            .field("path", &self.path)
            .finish()
    }
}

/// `hash -> (parent, number)` known without decoding a payload, with
/// insertion order for the bound.
#[derive(Default)]
struct Lineage {
    map: HashMap<B256, (B256, u64)>,
    order: VecDeque<B256>,
}

/// Lineage entries remembered at most.
const LINEAGE_REMEMBERED: usize = 2048;

impl Lineage {
    fn note(&mut self, hash: B256, parent_hash: B256, number: u64) {
        if self.map.insert(hash, (parent_hash, number)).is_none() {
            self.order.push_back(hash);
            if self.order.len() > LINEAGE_REMEMBERED
                && let Some(old) = self.order.pop_front()
            {
                self.map.remove(&old);
            }
        }
    }
}

fn encode_frame(record: &JournalRecord) -> io::Result<Vec<u8>> {
    let payload = bincode::serialize(record)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|len| *len <= MAX_RECORD_BYTES)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "journal record too large"))?;
    let mut frame = Vec::with_capacity(FRAME_HEADER_BYTES + payload.len());
    frame.extend_from_slice(&FRAME_MAGIC);
    frame.push(FRAME_VERSION);
    frame.extend_from_slice(&[0u8; 3]);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(blake3::hash(&payload).as_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Reads the frame at the reader's position. `Ok(None)` at a clean end of
/// file; `Err` with a reason for a torn or damaged frame.
fn read_frame(
    reader: &mut impl Read,
    remaining: u64,
) -> Result<Option<(JournalRecord, u64)>, String> {
    if remaining == 0 {
        return Ok(None);
    }
    if remaining < FRAME_HEADER_BYTES as u64 {
        return Err(format!("torn frame header ({remaining} bytes)"));
    }
    let mut header = [0u8; FRAME_HEADER_BYTES];
    reader
        .read_exact(&mut header)
        .map_err(|e| format!("read frame header: {e}"))?;
    if header[..4] != FRAME_MAGIC {
        return Err("bad frame magic".to_string());
    }
    if header[4] != FRAME_VERSION {
        return Err(format!("unknown frame version {}", header[4]));
    }
    let len = u32::from_le_bytes(header[8..12].try_into().expect("four length bytes"));
    if len > MAX_RECORD_BYTES {
        return Err(format!("frame length {len} over the limit"));
    }
    let frame_len = FRAME_HEADER_BYTES as u64 + u64::from(len);
    if frame_len > remaining {
        return Err(format!(
            "torn frame payload ({} of {len} bytes)",
            remaining - FRAME_HEADER_BYTES as u64
        ));
    }
    let mut payload = vec![0u8; len as usize];
    reader
        .read_exact(&mut payload)
        .map_err(|e| format!("read frame payload: {e}"))?;
    if blake3::hash(&payload).as_bytes() != &header[12..44] {
        return Err("frame checksum mismatch".to_string());
    }
    let record: JournalRecord =
        bincode::deserialize(&payload).map_err(|e| format!("frame record: {e}"))?;
    Ok(Some((record, frame_len)))
}

impl BlockJournal {
    /// Opens (creating if needed) the journal at `path`, indexes its frames
    /// and truncates a torn or damaged tail.
    pub fn open(path: PathBuf) -> io::Result<(Self, OpenReport)> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let created = !path.exists();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let file_len = file.metadata()?.len();
        let mut report = OpenReport::default();
        let mut durable = HashMap::new();
        let mut offset = 0u64;
        {
            file.seek(SeekFrom::Start(0))?;
            let mut reader = BufReader::with_capacity(1 << 20, &mut file);
            loop {
                match read_frame(&mut reader, file_len - offset) {
                    Ok(Some((record, frame_len))) => {
                        durable.insert(
                            record.block_hash,
                            DurableMeta {
                                number: record.number,
                                view: record.view,
                                offset,
                                len: frame_len,
                            },
                        );
                        offset += frame_len;
                        report.records += 1;
                    }
                    Ok(None) => break,
                    Err(reason) => {
                        report.truncated_bytes = file_len - offset;
                        report.truncation_reason = Some(reason);
                        break;
                    }
                }
            }
        }
        if report.truncated_bytes > 0 {
            file.set_len(offset)?;
            file.sync_all()?;
        }
        if created {
            n42_jmt::snapshot::sync_parent_directory(&path)?;
        }
        let live_bytes = durable.values().map(|meta| meta.len).sum();
        Ok((
            Self {
                path,
                inner: Mutex::new(Inner {
                    file,
                    len: offset,
                    live_bytes,
                    durable,
                    staged: HashMap::new(),
                    staged_order: VecDeque::new(),
                    lineage: Lineage::default(),
                    finalized_number: None,
                }),
                persisted: RwLock::new(None),
            },
            report,
        ))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether `hash` is durable in the journal.
    pub fn is_durable(&self, hash: &B256) -> bool {
        self.lock().durable.contains_key(hash)
    }

    fn read_at(inner: &mut Inner, meta: DurableMeta) -> io::Result<JournalRecord> {
        inner.file.seek(SeekFrom::Start(meta.offset))?;
        match read_frame(&mut inner.file, meta.len) {
            Ok(Some((record, _))) => Ok(record),
            Ok(None) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "empty journal frame",
            )),
            Err(reason) => Err(io::Error::new(io::ErrorKind::InvalidData, reason)),
        }
    }

    /// Every live record in height order (then view), for restart replay.
    pub fn records(&self) -> io::Result<Vec<JournalRecord>> {
        let mut inner = self.lock();
        let mut metas: Vec<DurableMeta> = inner.durable.values().copied().collect();
        metas.sort_by_key(|meta| (meta.number, meta.view, meta.offset));
        metas
            .into_iter()
            .map(|meta| Self::read_at(&mut inner, meta))
            .collect()
    }
}
