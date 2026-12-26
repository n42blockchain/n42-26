mod abstention;
mod ahead;
pub(crate) mod bad_block_cache;
mod consensus_loop;
mod consensus_msg;
mod early_proposal;
mod execution_bridge;
mod journal_replay;
mod publish_gate;
pub mod frame_ref;
pub use execution_bridge::{compact_block_enabled, shared_execution_enabled};
mod range_import;
mod range_sync;
mod rejoin;
mod state_mgmt;
mod unbound_bodies;
mod unnamed;
mod view_cert;
mod view_jump_throttle;
mod view_report;

use crate::blob_port::BlobStorePort;
use crate::consensus_state::{PoolDepthSnapshot, SharedConsensusState};
use crate::el::{ExecutionLayer, ExecutionPath};
use crate::epoch_schedule::EpochSchedule;
use crate::exec_cache::ExecutionOutputCache;
use crate::net_port::ConsensusNetwork;
use crate::range_catchup::FAULT_WINDOW;
use crate::sinks::{StakingSink, StateSink, WithdrawalSource, ZkSink};
use alloy_primitives::{Address, B256};
use alloy_rpc_types_engine::{ExecutionData, ForkchoiceState, PayloadStatusEnum};
use metrics::{counter, gauge, histogram};
use n42_consensus::{
    AuthenticatedConsensusMessage, ConsensusEngine, EngineOutput, FUTURE_VIEW_WINDOW, ValidatorSet,
};
use n42_network::{NetworkError, NetworkEvent, PeerId, SyncPayload};
#[cfg(debug_assertions)]
use n42_primitives::BlsSecretKey;
use n42_primitives::{ConsensusMessage, QuorumCertificate};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

/// Batched network transaction import payload sent to the tx-pool bridge. Defined
/// locally (identical to `tx_bridge::TxImportBatch`) so the consensus service does
/// not depend on the reth-coupled `tx_bridge` module — both are `Vec<Vec<u8>>`, so
/// the channel ends stay compatible.
pub type TxImportBatch = Vec<Vec<u8>>;

/// zstd magic bytes: all zstd frames start with 0x28B52FFD.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// 1M transfer transactions are about 78 MiB before envelope/sidecar data.
/// Keep a bounded but non-blocking ceiling above that target; the old 64 MiB
/// limit made the new chunk transport succeed only to fail during decode.
const MAX_DECOMPRESSED_BLOCK_COMPONENT_SIZE: usize = 512 * 1024 * 1024;

/// Committed blocks below the last committed one that a start puts into the
/// E12 height record.
const COMMITTED_HEIGHTS_SEEDED: usize = 64;

/// TX forwarding batches are latency-bounded by a 50ms flush timer, so we can
/// use a larger batch target to reduce cross-task and cross-peer overhead.
const TX_FORWARD_BATCH_TARGET: usize = 512;
/// AM35: how often a held R2 (commit) vote is retried while held.
const HELD_COMMIT_VOTE_RETRY: Duration = Duration::from_millis(200);
/// devlog-283: how often a vote held by the committed-head rule is
/// re-checked (headers can land on paths that send the engine no event).
/// A re-check only re-evaluates the verdict; time never releases a vote.
const COMMITTED_HEAD_RECHECK: Duration = Duration::from_millis(200);
/// Between two re-checks that a commit which begins to wait brings forward.
const COMMITTED_HEAD_HURRY: Duration = Duration::from_millis(50);

/// Rejected participant messages are logged at most once per this interval
/// per kind, with the count suppressed since (the flood sweep of 2026-12-16
/// wrote one WARN per forged message: 363 MB on one validator).
const REJECTED_MESSAGE_LOG_EVERY: Duration = Duration::from_secs(10);

/// Whether a WARN line for a rejected participant message of `kind` is due;
/// returns the number of lines suppressed since the last one.
fn rejected_message_log_due(kind: &'static str) -> Option<u64> {
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<HashMap<&'static str, (Instant, u64)>>> = OnceLock::new();
    let mut last = LAST
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    match last.get_mut(kind) {
        Some((at, suppressed)) if now.duration_since(*at) < REJECTED_MESSAGE_LOG_EVERY => {
            *suppressed += 1;
            None
        }
        Some((at, suppressed)) => {
            *at = now;
            Some(std::mem::take(suppressed))
        }
        None => {
            last.insert(kind, (now, 0));
            Some(0)
        }
    }
}
// Gov5 serves block-by-hash from its local database. A healthy local validator
// responds well inside this deadline; waiting for the ten-second transport
// timeout makes a long reverse ancestry effectively serial at one block per
// timeout whenever a command is suppressed or a swarm terminal event is lost.
const H2_V4_FETCH_RETRY_TIMEOUT: Duration = Duration::from_secs(2);
/// Peers whose wrong bodies by hash are remembered.
const MAX_WRONG_BODY_PEERS: usize = 1024;
const H2_V4_FETCH_RETRY_ROUND: Duration = Duration::from_secs(30);
// A body can be delivered and committed before duplicate H2 proposals/QCs
// already queued on the consensus lane are drained. Keep the same short
// fulfillment tombstone as the network service so those duplicates cannot
// re-arm an orchestrator-local retry timer for a request the network suppresses.
const H2_V4_FETCH_FULFILLED_RETENTION: Duration = Duration::from_secs(30);
const MAX_H2_V4_FETCH_FULFILLED: usize = 4096;
/// When a command about a fetch that found the network's lane full is sent again.
const H2_V4_FETCH_REQUEUE: Duration = Duration::from_millis(250);
const DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS: usize = 2048;
const MAX_H2_V4_CATCHUP_BUFFER_BLOCKS: usize = 131_072;

fn h2_v4_catchup_buffer_blocks() -> usize {
    std::env::var("N42_GOV5_CATCHUP_BUFFER_BLOCKS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS)
        .clamp(
            DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS,
            MAX_H2_V4_CATCHUP_BUFFER_BLOCKS,
        )
}

/// Maximum number of already-queued R1/R2 votes verified in one randomized
/// BLS multi-pairing. Draining is non-blocking, so this adds no timer latency.
const CONSENSUS_VOTE_BATCH_MAX: usize = 256;

/// How long the event loop handles consensus messages of the network before
/// it looks at its timers and this node's own events again. A message costs up
/// to a few pairing checks, so a full batch could take half a second.
const CONSENSUS_STEP: Duration = Duration::from_millis(20);

/// Consensus messages taken from the channel and not handled yet, each with
/// its result of the batch signature check.
type ConsensusBacklog = VecDeque<(NetworkEvent, Option<Option<AuthenticatedConsensusMessage>>)>;

/// Keeps `at` while `wanted`, or sets it `after` from now; none otherwise.
fn arm(at: &mut Option<Instant>, wanted: bool, after: Duration) -> Option<Instant> {
    *at = wanted.then(|| at.unwrap_or_else(|| Instant::now() + after));
    *at
}

/// Minimum gossip warm-up before leader proposal attempts.
const DEFAULT_LEADER_PROPOSE_WARMUP_MS: u64 = 500;

/// Re-check interval while waiting for validator quorum.
const LEADER_QUORUM_RETRY_MS: u64 = 500;

/// Default interval for re-sending the current view's locally signed R1/R2
/// vote when the collector may have missed the first delivery.
const DEFAULT_VOTE_RESEND_MS: u64 = 2_000;

/// Minimum spacing between two publishes of a byte-identical H2 message.
const H2_REBROADCAST_MIN_INTERVAL: Duration = Duration::from_millis(750);

/// A locally signed vote awaiting evidence that the view progressed. Re-sending
/// the exact bytes is safe because collectors deduplicate by `(view, voter)`.
#[derive(Clone)]
struct PendingVoteResend {
    view: u64,
    target: u32,
    message: n42_primitives::ConsensusMessage,
    next_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaderBuildWaitMode {
    /// The pending leader build should be executed directly once quorum is reached.
    Direct,
    /// The pending leader build should resume through `schedule_payload_build` once quorum is reached.
    Scheduled,
}

thread_local! {
    // One zstd context per thread. `zstd::bulk::compress`/`decompress` build
    // and tear down a `ZSTD_CCtx`/`ZSTD_DCtx` (window buffers included) on
    // every call; a reused context is reset per frame and produces the same
    // bytes for the same level (see `pooled_zstd_matches_one_shot`).
    static ZSTD_COMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { std::cell::RefCell::new(None) };
    static ZSTD_DECOMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { std::cell::RefCell::new(None) };
}

/// zstd-compress `payload` at `level` with this thread's pooled context.
pub fn zstd_compress_pooled(payload: &[u8], level: i32) -> std::io::Result<Vec<u8>> {
    ZSTD_COMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(zstd::bulk::Compressor::new(level)?);
        }
        let compressor = slot.as_mut().expect("compressor was just created");
        // The level is process-wide in practice (`payload_zstd_level` is
        // cached), but keep the context honest if a caller passes another.
        compressor.set_compression_level(level)?;
        compressor.compress(payload)
    })
}

/// zstd-decompress `data` into at most `capacity` bytes with this thread's
/// pooled context.
pub fn zstd_decompress_pooled(data: &[u8], capacity: usize) -> std::io::Result<Vec<u8>> {
    ZSTD_DECOMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(zstd::bulk::Decompressor::new()?);
        }
        slot.as_mut()
            .expect("decompressor was just created")
            .decompress(data, capacity)
    })
}

/// Compress a block-data component with zstd. Production keeps level 3; throughput
/// qualification can choose a faster level through `N42_ZSTD_LEVEL`.
pub fn compress_payload(payload: &[u8]) -> Vec<u8> {
    let level = payload_zstd_level();
    zstd_compress_pooled(payload, level).unwrap_or_else(|e| {
        tracing::warn!(target: "n42::cl", len = payload.len(), error = %e, "zstd compression failed, sending uncompressed");
        payload.to_vec()
    })
}

/// Compress the execution-payload wire image, with an explicit benchmark switch
/// that does not also disable compression of the compact execution sidecar.
pub fn compress_execution_payload(payload: &[u8]) -> Vec<u8> {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("N42_PAYLOAD_ZSTD").ok().as_deref(),
            Some("0") | Some("false") | Some("off")
        )
    });
    if !enabled {
        return payload.to_vec();
    }
    compress_payload(payload)
}

fn payload_zstd_level() -> i32 {
    static LEVEL: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        std::env::var("N42_ZSTD_LEVEL")
            .ok()
            .and_then(|value| value.parse::<i32>().ok())
            .map(|value| value.clamp(1, 9))
            .unwrap_or(3)
    })
}

/// Decompress payload if zstd-compressed; pass through an uncompressed wire image.
/// Backward-compatible with old nodes that sent uncompressed JSON.
pub fn decompress_payload(data: &[u8]) -> std::io::Result<Vec<u8>> {
    if data.len() >= 4 && data[..4] == ZSTD_MAGIC {
        match zstd_decompress_pooled(data, MAX_DECOMPRESSED_BLOCK_COMPONENT_SIZE) {
            Ok(payload) => Ok(payload),
            Err(pooled_error) => {
                // An error can leave a reused DCtx in a bad state. Retry the
                // same frame with an independent context before declaring a
                // committed block unexecutable. A genuinely damaged frame is
                // still rejected by both decoders.
                // The pooled context is dropped whether or not the retry
                // succeeds: a context that failed once must not decode the
                // next frame on this thread.
                ZSTD_DECOMPRESSOR.with(|slot| *slot.borrow_mut() = None);
                let independent =
                    zstd::bulk::decompress(data, MAX_DECOMPRESSED_BLOCK_COMPONENT_SIZE);
                if independent.is_ok() {
                    tracing::warn!(target: "n42::cl", error = %pooled_error,
                        "pooled zstd decompression failed; independent retry succeeded");
                }
                independent
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            }
        }
    } else {
        Ok(data.to_vec())
    }
}

/// Decompress with a context of its own, bypassing this thread's pooled one.
/// Used to decode a payload a second time after the first decode failed.
pub(super) fn decompress_payload_independent(data: &[u8]) -> std::io::Result<Vec<u8>> {
    if data.len() >= 4 && data[..4] == ZSTD_MAGIC {
        ZSTD_DECOMPRESSOR.with(|slot| *slot.borrow_mut() = None);
        zstd::bulk::decompress(data, MAX_DECOMPRESSED_BLOCK_COMPONENT_SIZE)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    } else {
        Ok(data.to_vec())
    }
}

/// Versioned execution-payload framing. The JSON header retains Alloy's exact
/// V1-V4/sidecar representation with an empty transaction array; transactions
/// follow as raw bytes so JSON hex encoding no longer doubles the dominant data.
const EXECUTION_PAYLOAD_BINARY_V1_MAGIC: [u8; 8] = *b"N42EPB01";
const EXECUTION_PAYLOAD_BINARY_HEADER_BYTES: usize = 16;
const MAX_EXECUTION_PAYLOAD_HEADER_BYTES: usize = 1024 * 1024;
/// Commas of a payload in JSON beside those between its transactions: four for
/// each entry of its other lists, and its fields.
const JSON_PAYLOAD_OTHER_COMMAS: usize = 4 * n42_network::MAX_BODY_ENTRIES + 1_024;

pub(super) struct EncodedExecutionPayload {
    pub bytes: Vec<u8>,
    pub format: &'static str,
    pub header_bytes: usize,
    pub transaction_bytes: usize,
}

fn execution_payload_binary_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("N42_EXECUTION_PAYLOAD_BINARY")
            .map(|value| value != "0")
            .unwrap_or(true)
    })
}

fn invalid_payload(error: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
}

/// Encode without cloning the transaction bodies. The transaction vector is
/// removed only while the small JSON header is serialized and is restored on
/// every return path.
pub(super) fn encode_execution_payload(
    execution: &mut ExecutionData,
) -> std::io::Result<EncodedExecutionPayload> {
    if !execution_payload_binary_enabled() {
        let bytes = serde_json::to_vec(execution).map_err(invalid_payload)?;
        return Ok(EncodedExecutionPayload {
            transaction_bytes: execution
                .payload
                .transactions()
                .iter()
                .map(|transaction| transaction.len())
                .sum(),
            header_bytes: bytes.len(),
            bytes,
            format: "json",
        });
    }

    let transactions = std::mem::take(execution.payload.transactions_mut());
    let header_result = serde_json::to_vec(execution);
    *execution.payload.transactions_mut() = transactions;
    let header = header_result.map_err(invalid_payload)?;

    let header_len = u32::try_from(header.len())
        .map_err(|_| invalid_payload("execution payload header exceeds u32"))?;
    let transactions = execution.payload.transactions();
    let transaction_count = u32::try_from(transactions.len())
        .map_err(|_| invalid_payload("execution payload transaction count exceeds u32"))?;
    let transaction_bytes = transactions.iter().try_fold(0usize, |total, transaction| {
        let _ = u32::try_from(transaction.len())
            .map_err(|_| invalid_payload("execution transaction exceeds u32"))?;
        total
            .checked_add(transaction.len())
            .ok_or_else(|| invalid_payload("execution transaction bytes overflow"))
    })?;
    let capacity = EXECUTION_PAYLOAD_BINARY_HEADER_BYTES
        .checked_add(header.len())
        .and_then(|size| size.checked_add(transactions.len().saturating_mul(4)))
        .and_then(|size| size.checked_add(transaction_bytes))
        .ok_or_else(|| invalid_payload("execution payload size overflow"))?;

    let mut bytes = Vec::with_capacity(capacity);
    bytes.extend_from_slice(&EXECUTION_PAYLOAD_BINARY_V1_MAGIC);
    bytes.extend_from_slice(&header_len.to_le_bytes());
    bytes.extend_from_slice(&transaction_count.to_le_bytes());
    bytes.extend_from_slice(&header);
    for transaction in transactions {
        let transaction_len =
            u32::try_from(transaction.len()).expect("transaction length was validated above");
        bytes.extend_from_slice(&transaction_len.to_le_bytes());
        bytes.extend_from_slice(transaction);
    }

    Ok(EncodedExecutionPayload {
        bytes,
        format: "binary-v1",
        header_bytes: header.len(),
        transaction_bytes,
    })
}

/// AM35 block journal: the execution parent and number of the block that
/// serialized block data `data` carries, if it is the block `hash`.
pub(crate) fn block_data_lineage(hash: B256, data: &[u8]) -> Option<(B256, u64)> {
    let broadcast = bincode::deserialize::<BlockDataBroadcast>(data).ok()?;
    if broadcast.block_hash != hash {
        return None;
    }
    ConsensusService::execution_parent_and_number(data)
}

/// AM35 block journal: block data (bincode `BlockDataBroadcast`, payload in
/// the uncompressed binary wire image) for a block held only as an execution
/// payload, such as a catch-up import.
pub(crate) fn block_data_from_execution(
    hash: B256,
    view: u64,
    timestamp: u64,
    execution: &ExecutionData,
) -> std::io::Result<Vec<u8>> {
    let mut execution = execution.clone();
    let encoded = encode_execution_payload(&mut execution)?;
    bincode::serialize(&BlockDataBroadcast {
        block_hash: hash,
        view,
        payload_json: encoded.bytes,
        timestamp,
        execution_output: None,
        leader_ready_unix_ms: 0,
        native_header_rlp: n42_consensus::gov5_native_header_rlp(&hash).map(|raw| raw.to_vec()),
    })
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))
}

pub(super) fn execution_payload_wire_format(payload: &[u8]) -> &'static str {
    if payload.starts_with(&EXECUTION_PAYLOAD_BINARY_V1_MAGIC) {
        "binary-v1"
    } else {
        "json"
    }
}

pub(super) fn decode_execution_payload(payload: &[u8]) -> std::io::Result<ExecutionData> {
    if !payload.starts_with(&EXECUTION_PAYLOAD_BINARY_V1_MAGIC) {
        return decode_json_execution_payload(payload);
    }
    decode_binary_execution_payload(payload, None)
}

/// Decode a received payload while retaining the decompressed allocation as the
/// backing store for every transaction body. A full block otherwise copies
/// roughly 20 MiB into 163K independent `Bytes` values on every follower.
pub(crate) fn decode_execution_payload_owned(payload: Vec<u8>) -> std::io::Result<ExecutionData> {
    if !payload.starts_with(&EXECUTION_PAYLOAD_BINARY_V1_MAGIC) {
        return decode_json_execution_payload(&payload);
    }
    let backing = alloy_primitives::Bytes::from(payload);
    decode_binary_execution_payload(backing.as_ref(), Some(&backing))
}

/// The JSON form. Its entries are counted by the commas between them before
/// any is built.
fn decode_json_execution_payload(payload: &[u8]) -> std::io::Result<ExecutionData> {
    let max = n42_network::max_body_transactions();
    let commas = payload.iter().filter(|byte| **byte == b',').count();
    if commas > max.saturating_add(JSON_PAYLOAD_OTHER_COMMAS) {
        return Err(invalid_payload(
            "JSON execution payload has too many entries",
        ));
    }
    let execution: ExecutionData = serde_json::from_slice(payload).map_err(invalid_payload)?;
    if execution.payload.transactions().len() > max {
        return Err(invalid_payload(
            "JSON execution payload has too many transactions",
        ));
    }
    Ok(execution)
}

fn decode_binary_execution_payload(
    payload: &[u8],
    backing: Option<&alloy_primitives::Bytes>,
) -> std::io::Result<ExecutionData> {
    if payload.len() < EXECUTION_PAYLOAD_BINARY_HEADER_BYTES {
        return Err(invalid_payload("truncated binary execution payload header"));
    }

    let header_len = u32::from_le_bytes(
        payload[8..12]
            .try_into()
            .expect("four-byte header length slice"),
    ) as usize;
    let transaction_count = u32::from_le_bytes(
        payload[12..16]
            .try_into()
            .expect("four-byte transaction count slice"),
    ) as usize;
    if header_len > MAX_EXECUTION_PAYLOAD_HEADER_BYTES {
        return Err(invalid_payload(
            "binary execution payload header is too large",
        ));
    }
    if transaction_count > n42_network::max_body_transactions() {
        return Err(invalid_payload(
            "binary execution payload transaction count is too large",
        ));
    }
    let header_end = EXECUTION_PAYLOAD_BINARY_HEADER_BYTES
        .checked_add(header_len)
        .filter(|end| *end <= payload.len())
        .ok_or_else(|| invalid_payload("truncated binary execution payload JSON header"))?;
    let mut execution: ExecutionData =
        serde_json::from_slice(&payload[EXECUTION_PAYLOAD_BINARY_HEADER_BYTES..header_end])
            .map_err(invalid_payload)?;
    if !execution.payload.transactions().is_empty() {
        return Err(invalid_payload(
            "binary execution payload JSON header contains transactions",
        ));
    }

    let minimum_transaction_bytes = transaction_count
        .checked_mul(4)
        .and_then(|lengths| header_end.checked_add(lengths))
        .filter(|minimum| *minimum <= payload.len())
        .ok_or_else(|| invalid_payload("truncated binary execution transaction lengths"))?;
    let _ = minimum_transaction_bytes;
    let mut cursor = header_end;
    let mut transactions = Vec::with_capacity(transaction_count);
    let mut shared_transaction_bytes = 0u64;
    for _ in 0..transaction_count {
        let length_end = cursor
            .checked_add(4)
            .filter(|end| *end <= payload.len())
            .ok_or_else(|| invalid_payload("truncated binary execution transaction length"))?;
        let transaction_len = u32::from_le_bytes(
            payload[cursor..length_end]
                .try_into()
                .expect("four-byte transaction length slice"),
        ) as usize;
        cursor = length_end;
        let transaction_end = cursor
            .checked_add(transaction_len)
            .filter(|end| *end <= payload.len())
            .ok_or_else(|| invalid_payload("truncated binary execution transaction"))?;
        transactions.push(match backing {
            Some(backing) => {
                shared_transaction_bytes =
                    shared_transaction_bytes.saturating_add(transaction_len as u64);
                backing.slice(cursor..transaction_end)
            }
            None => alloy_primitives::Bytes::copy_from_slice(&payload[cursor..transaction_end]),
        });
        cursor = transaction_end;
    }
    if cursor != payload.len() {
        return Err(invalid_payload("trailing binary execution payload bytes"));
    }
    *execution.payload.transactions_mut() = transactions;
    if shared_transaction_bytes > 0 {
        metrics::counter!("n42_execution_payload_decode_copy_avoided_bytes_total")
            .increment(shared_transaction_bytes);
    }
    Ok(execution)
}

/// The staking sink still consumes the historical JSON representation. This
/// conversion is only reached for blocks whose validated metadata did not
/// already prove that the staking address is absent.
pub(super) fn execution_payload_json_for_staking(payload: &[u8]) -> std::io::Result<Vec<u8>> {
    if payload.starts_with(&EXECUTION_PAYLOAD_BINARY_V1_MAGIC) {
        serde_json::to_vec(&decode_execution_payload(payload)?).map_err(invalid_payload)
    } else {
        Ok(payload.to_vec())
    }
}

/// Exact RLP call-target marker for the native staking address inside a raw
/// Ethereum transaction envelope.
const STAKING_TARGET_RLP: [u8; 21] = [
    0x94, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x42,
];

/// Cheap typed prefilter run before the payload is moved into reth.
pub(super) fn execution_might_contain_staking_target(execution: &ExecutionData) -> bool {
    execution.payload.transactions().iter().any(|transaction| {
        transaction
            .windows(STAKING_TARGET_RLP.len())
            .any(|window| window == STAKING_TARGET_RLP)
    })
}

fn elapsed_since_unix_ms(start_ms: u64) -> Option<u64> {
    if start_ms == 0 {
        return None;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    Some(now_ms.saturating_sub(start_ms))
}

/// Block data broadcast via /n42/blocks/1 GossipSub topic.
///
/// NOTE: Serialized with bincode. Adding new fields requires all nodes to upgrade
/// simultaneously — bincode does not support missing trailing fields on deserialization.
/// New→old is fine (bincode ignores trailing bytes), but old→new will fail.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct BlockDataBroadcast {
    pub block_hash: B256,
    pub view: u64,
    /// Execution payload — zstd-compressed binary-v1 or legacy JSON.
    /// Use `decompress_payload()` and `decode_execution_payload()`.
    pub payload_json: Vec<u8>,
    /// Block timestamp (seconds since epoch). Stored directly to avoid JSON re-parsing.
    /// Defaults to 0 for backwards compatibility with older serialized broadcasts.
    #[serde(default)]
    pub timestamp: u64,
    /// Compact Block: zstd-compressed bincode of `CompactBlockExecution`.
    /// When present, followers load this into `payload_cache` to skip EVM re-execution.
    /// None for backwards compatibility with older peers.
    #[serde(default)]
    pub execution_output: Option<Vec<u8>>,
    /// Leader wall-clock timestamp in unix milliseconds when payload became ready
    /// for broadcast. Used only for cross-task timing diagnostics.
    #[serde(default)]
    pub leader_ready_unix_ms: u64,
    /// Canonical Gov5 native header for this payload. The direct block path
    /// can arrive before the separate Gov5 block gossip under load.
    #[serde(default)]
    pub native_header_rlp: Option<Vec<u8>>,
}

/// The highest header view a fetched parent may have, from one child. A parent is
/// made before its child: on Profile 1 `parent.view <= justify.view < child.view`
/// (AM38 item 6), so it lies below; the early devnet profile may repeat a view.
/// View 0 in a child's header says nothing, so what bounds the child itself bounds
/// the parent (rule 5e iii). A child with an unreadable view is refused before this.
const fn parent_view_limit(child_view: u64, child_bound: u64, profile1: bool) -> u64 {
    match child_view {
        0 => child_bound,
        view if profile1 => view - 1,
        view => view,
    }
}

/// Whether the native header known for `hash` carries a CommitQC.
fn header_carries_commit(hash: &B256) -> bool {
    n42_consensus::gov5_native_header_rlp(hash)
        .and_then(|raw| decode_native_header(&raw))
        .is_some_and(|header| {
            matches!(
                crate::range_catchup::extra_qc(&header.extra_data),
                crate::range_catchup::ExtraQc::Present(_)
            )
        })
}

/// A reverse walk that found no body for one parent, and the execution head meanwhile.
struct StandingWalk {
    missing: B256,
    head: B256,
    since: Instant,
    logged: Option<Instant>,
}

/// The view in the native header known for `hash`; `None` without one.
fn native_header_view(hash: &B256) -> Option<u64> {
    let raw = n42_consensus::gov5_native_header_rlp(hash)?;
    n42_network::gov5_header_view(&decode_native_header(&raw)?).ok()
}

const MAX_NATIVE_HEADER_BYTES: usize = 4096;

/// A native header in the layout of Profile 1 or of the chains before it.
fn decode_native_header(raw: &[u8]) -> Option<alloy_consensus::Header> {
    match n42_chainspec::profile1::Profile1Header::decode(raw) {
        Ok(native) => Some(native.header),
        Err(_) => Some(n42_consensus::Gov5NativeHeader::decode(raw).ok()?.header),
    }
}

fn remember_direct_native_header(hash: B256, raw: &[u8]) -> bool {
    // The direct path may win the race against native block gossip. Only
    // register a canonical header whose own hash matches this envelope; the
    // engine subsequently checks every payload field against that header.
    if raw.len() > MAX_NATIVE_HEADER_BYTES {
        return false;
    }
    let Ok(header) = n42_consensus::Gov5NativeHeader::decode(raw) else {
        return false;
    };
    if header.encode() != raw || header.hash() != hash {
        return false;
    }
    n42_consensus::remember_gov5_native_header(raw) == hash
}

/// Consensus context captured when a leader starts an asynchronous payload build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PayloadBuildContext {
    view: u64,
    parent_hash: B256,
}

/// A resolved payload together with the context it was built under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PayloadBuildReady {
    context: PayloadBuildContext,
    block_hash: B256,
    kind: ReadyKind,
}

/// What a [`PayloadBuildReady`] reports about its block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadyKind {
    /// The block may be proposed. Its build task waits for the publish
    /// permit: the engine signed the Proposal for exactly this block.
    Payload,
    /// Not a proposal release: the build task asks, before it seals the
    /// Profile-1 header, whether the engine may still propose in the view
    /// and the view is reserved durably (seal permit).
    SealCheck,
    /// Not a proposal release: the holder of the seal permit for the block
    /// sealed its header; the view's seal mark is final.
    SealConfirmed,
    /// Not a proposal release: the holder of the seal permit for the block
    /// ended without sealing; the view's seal mark is released.
    SealAborted,
    /// Not a proposal release: the leader's own block is sealed and its
    /// output published, so a child can be built on that output
    /// (`N42_BUILD_ON_OUTPUT`).
    OwnBlockSealed,
    /// Not a proposal release: the leader's own execution layer has accepted
    /// the block, so a child can be built on it (`N42_BUILD_ON_SEAL`).
    OwnBlockValidated,
}

/// A child build started on an own block's output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OutputBuild {
    context: PayloadBuildContext,
    /// The build released a payload.
    produced: bool,
    /// The parent's validation, kept to build the child the usual way if
    /// this build produces nothing.
    validated: Option<PayloadBuildReady>,
}

/// What a leader does with an own block's sealed or validated report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AheadStep {
    /// The block's view has not started: wait for it.
    Hold,
    /// Nothing to build.
    Skip,
    /// Build the child on the block's output.
    BuildOnOutput(PayloadBuildContext),
    /// The child is built on the output already: make the block the
    /// execution layer's head.
    AnnounceHead,
    /// Build the child through a forkchoice update.
    Build(PayloadBuildContext),
}

/// What an own block's sealed or validated report records before its
/// child build starts: the block's own build context, so that its view does
/// not start a second build on its parent while the block is on its way to
/// its proposal (the child build takes over `ahead_building`); and, once the
/// execution layer has accepted the block, `(tip, parent)`, so that a
/// finalize of its parent leaves the block as the head.
pub(super) fn own_block_guards(
    ready: &PayloadBuildReady,
    current_view: u64,
) -> (Option<PayloadBuildContext>, Option<(B256, B256)>) {
    if ready.context.view < current_view {
        return (None, None);
    }
    let tip = (ready.kind == ReadyKind::OwnBlockValidated)
        .then_some((ready.block_hash, ready.context.parent_hash));
    (Some(ready.context), tip)
}

/// The step for `ready` while `current_view` is current. `depth`: how many
/// views past the current one a leader builds (`N42_BUILD_AHEAD_DEPTH`);
/// the child of a block `depth - 1` views ahead may be built on its output.
/// `leads_next`: this node leads the view after the block's.
/// `child_covered`: a build of the block's child exists already.
pub(super) fn ahead_step(
    ready: &PayloadBuildReady,
    current_view: u64,
    depth: u64,
    leads_next: bool,
    output_enabled: bool,
    child_covered: bool,
) -> AheadStep {
    if ready.context.view >= current_view.saturating_add(depth.max(1)) {
        // `depth` blocks ahead at most: wait for a later view.
        return AheadStep::Hold;
    }
    if ready.context.view < current_view || !leads_next {
        return AheadStep::Skip;
    }
    let child = PayloadBuildContext {
        view: ready.context.view.saturating_add(1),
        parent_hash: ready.block_hash,
    };
    match ready.kind {
        ReadyKind::Payload
        | ReadyKind::SealCheck
        | ReadyKind::SealConfirmed
        | ReadyKind::SealAborted => AheadStep::Skip,
        ReadyKind::OwnBlockSealed if output_enabled && !child_covered => {
            AheadStep::BuildOnOutput(child)
        }
        ReadyKind::OwnBlockSealed => AheadStep::Skip,
        ReadyKind::OwnBlockValidated if child_covered => AheadStep::AnnounceHead,
        // A forkchoice build of a block two views ahead waits for its
        // parent's view, as with one block ahead.
        ReadyKind::OwnBlockValidated if ready.context.view > current_view => AheadStep::Hold,
        ReadyKind::OwnBlockValidated => AheadStep::Build(child),
    }
}

/// Serializable proxy for `(BlockExecutionOutput<Receipt>, Vec<Address>)`.
/// `BlockExecutionResult` from reth-evm doesn't derive serde, so we flatten it.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct CompactBlockExecution {
    pub bundle_state: evm2::block::bundle_state::BundleState,
    pub receipts: Vec<n42_tx_types::Receipt>,
    pub requests: alloy_eips::eip7685::Requests,
    pub gas_used: u64,
    pub blob_gas_used: u64,
    pub senders: Vec<Address>,
    /// Transaction trie root authenticated by the leader's block hash.  This
    /// lets followers avoid rebuilding the same 163K-transaction trie before
    /// decoding the body.  Older compact messages omit it and retain the
    /// standard full-root computation.
    #[serde(default)]
    pub transactions_root: Option<B256>,
    /// Storage slots the block changed and then set back to their parent
    /// value, as (address, slot, value). The QMDB root counts them as writes,
    /// and only a node that executed the block knows them, so a shared
    /// execution output carries the list. `None` outside shared execution.
    #[serde(default)]
    pub restored_slots: Option<Vec<(Address, alloy_primitives::U256, alloy_primitives::U256)>>,
}

/// First byte of a MessagePack compact execution blob. A JSON blob starts with
/// `{`, so the decoder tells the two apart and still reads the JSON that older
/// leaders send.
const COMPACT_EXECUTION_MSGPACK: u8 = 0x01;

/// The MessagePack body. Receipts get their own plain form: the receipt's serde
/// writes quantities that do not read back in a binary format.
#[derive(serde::Serialize, serde::Deserialize)]
struct CompactExecutionWire<B> {
    bundle_state: B,
    receipts: Vec<ReceiptWire>,
    requests: alloy_eips::eip7685::Requests,
    gas_used: u64,
    blob_gas_used: u64,
    senders: Vec<Address>,
    transactions_root: Option<B256>,
    #[serde(default)]
    restored_slots: Option<Vec<(Address, alloy_primitives::U256, alloy_primitives::U256)>>,
}

/// One receipt: EIP-2718 type byte, status, cumulative gas, and each log as
/// (address, topics, data).
#[derive(serde::Serialize, serde::Deserialize)]
struct ReceiptWire(
    u8,
    bool,
    u64,
    Vec<(Address, Vec<B256>, alloy_primitives::Bytes)>,
);

impl From<&n42_tx_types::Receipt> for ReceiptWire {
    fn from(receipt: &n42_tx_types::Receipt) -> Self {
        Self(
            u8::from(receipt.tx_type),
            receipt.success,
            receipt.cumulative_gas_used,
            receipt
                .logs
                .iter()
                .map(|log| {
                    (
                        log.address,
                        log.data.topics().to_vec(),
                        log.data.data.clone(),
                    )
                })
                .collect(),
        )
    }
}

impl TryFrom<ReceiptWire> for n42_tx_types::Receipt {
    type Error = String;

    fn try_from(
        ReceiptWire(ty, success, cumulative_gas_used, logs): ReceiptWire,
    ) -> Result<Self, String> {
        Ok(Self {
            tx_type: n42_tx_types::N42TxType::try_from(ty)
                .map_err(|_| format!("unknown receipt type {ty:#x}"))?,
            success,
            cumulative_gas_used,
            logs: logs
                .into_iter()
                .map(|(address, topics, data)| alloy_primitives::Log {
                    address,
                    data: alloy_primitives::LogData::new_unchecked(topics, data),
                })
                .collect(),
        })
    }
}

impl CompactBlockExecution {
    /// The uncompressed wire form: [`COMPACT_EXECUTION_MSGPACK`], then
    /// [`CompactExecutionWire`] as positional MessagePack. Hashes,
    /// balances and addresses stay raw bytes instead of JSON's hex strings,
    /// which is where JSON spent its time.
    pub fn encode(&self) -> Result<Vec<u8>, rmp_serde::encode::Error> {
        let wire = CompactExecutionWire {
            bundle_state: &self.bundle_state,
            receipts: self.receipts.iter().map(ReceiptWire::from).collect(),
            requests: self.requests.clone(),
            gas_used: self.gas_used,
            blob_gas_used: self.blob_gas_used,
            senders: self.senders.clone(),
            transactions_root: self.transactions_root,
            restored_slots: self.restored_slots.clone(),
        };
        let mut out = vec![COMPACT_EXECUTION_MSGPACK];
        rmp_serde::encode::write(&mut out, &wire)?;
        Ok(out)
    }

    /// Reads either form of [`Self::encode`]: MessagePack, or legacy JSON.
    pub fn decode(bytes: &[u8]) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let Some((&COMPACT_EXECUTION_MSGPACK, body)) = bytes.split_first() else {
            return Ok(serde_json::from_slice(bytes)?);
        };
        let wire: CompactExecutionWire<evm2::block::bundle_state::BundleState> =
            rmp_serde::from_slice(body)?;
        Ok(Self {
            bundle_state: wire.bundle_state,
            receipts: wire
                .receipts
                .into_iter()
                .map(n42_tx_types::Receipt::try_from)
                .collect::<Result<_, _>>()?,
            requests: wire.requests,
            gas_used: wire.gas_used,
            blob_gas_used: wire.blob_gas_used,
            senders: wire.senders,
            transactions_root: wire.transactions_root,
            restored_slots: wire.restored_slots,
        })
    }
}

#[cfg(test)]
mod compact_execution_codec_tests {
    use super::CompactBlockExecution;
    use alloy_primitives::{Address, B256, Bytes, Log, LogData, U256};
    use evm2::{block::bundle_state::BundleState, bytecode::Bytecode, evm::AccountInfo};

    fn sample(accounts: usize) -> CompactBlockExecution {
        let code = Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]));
        let code_hash = code.hash_slow();
        let state = (0..accounts).map(|i| {
            let address = Address::with_last_byte(i as u8).create(i as u64);
            let info = |nonce: u64| AccountInfo {
                balance: U256::from(10u128.pow(20)) - U256::from(i),
                nonce,
                code_hash: if i == 0 {
                    code_hash
                } else {
                    alloy_primitives::KECCAK256_EMPTY
                },
                code: None,
                ..Default::default()
            };
            let storage = if i % 10 == 0 {
                [(U256::from(i), (U256::ZERO, U256::from(i + 1)))]
                    .into_iter()
                    .collect()
            } else {
                Default::default()
            };
            (
                address,
                Some(info(i as u64)),
                Some(info(i as u64 + 1)),
                storage,
            )
        });
        let bundle = BundleState::new(
            state,
            Vec::<Vec<(Address, Option<Option<AccountInfo>>, Vec<(U256, U256)>)>>::new(),
            [(code_hash, code)],
        );
        let receipts = (0..accounts)
            .map(|i| n42_tx_types::Receipt {
                tx_type: if i % 2 == 0 {
                    n42_tx_types::N42TxType::AltSig
                } else {
                    n42_tx_types::N42TxType::Eth(alloy_consensus::TxType::Eip1559)
                },
                success: true,
                cumulative_gas_used: 21_000 * (i as u64 + 1),
                logs: if i % 50 == 0 {
                    vec![Log {
                        address: Address::repeat_byte(7),
                        data: LogData::new_unchecked(
                            vec![B256::repeat_byte(1)],
                            Bytes::from_static(b"data"),
                        ),
                    }]
                } else {
                    Vec::new()
                },
            })
            .collect();
        CompactBlockExecution {
            bundle_state: bundle,
            receipts,
            requests: Default::default(),
            gas_used: 21_000 * accounts as u64,
            blob_gas_used: 0,
            senders: (0..accounts)
                .map(|i| Address::with_last_byte(i as u8))
                .collect(),
            transactions_root: Some(B256::repeat_byte(9)),
            restored_slots: Some(vec![(
                Address::with_last_byte(7),
                U256::from(1),
                U256::from(2),
            )]),
        }
    }

    fn same(a: &CompactBlockExecution, b: &CompactBlockExecution) {
        assert_eq!(a.bundle_state, b.bundle_state);
        assert_eq!(a.receipts, b.receipts);
        assert_eq!(a.requests, b.requests);
        assert_eq!((a.gas_used, a.blob_gas_used), (b.gas_used, b.blob_gas_used));
        assert_eq!(a.senders, b.senders);
        assert_eq!(a.transactions_root, b.transactions_root);
        assert_eq!(a.restored_slots, b.restored_slots);
    }

    #[test]
    fn msgpack_round_trips_and_json_still_decodes() {
        let compact = sample(200);
        same(
            &compact,
            &CompactBlockExecution::decode(&compact.encode().unwrap()).unwrap(),
        );
        same(
            &compact,
            &CompactBlockExecution::decode(&serde_json::to_vec(&compact).unwrap()).unwrap(),
        );
        assert!(CompactBlockExecution::decode(&[0x01, 0xff]).is_err());
        assert!(CompactBlockExecution::decode(&[]).is_err());
    }

    /// `cargo test -p n42-consensus-service --release compact_codec_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn compact_codec_speed() {
        let compact = sample(95_238);
        let time = |label: &str, f: &dyn Fn() -> usize| {
            let start = std::time::Instant::now();
            let len = f();
            println!("{label}: {:?} ({len} bytes)", start.elapsed());
        };
        let json = serde_json::to_vec(&compact).unwrap();
        let msgpack = compact.encode().unwrap();
        time("json encode", &|| {
            serde_json::to_vec(&compact).unwrap().len()
        });
        time("msgpack encode", &|| compact.encode().unwrap().len());
        time("json decode", &|| {
            CompactBlockExecution::decode(&json).unwrap().receipts.len()
        });
        time("msgpack decode", &|| {
            CompactBlockExecution::decode(&msgpack)
                .unwrap()
                .receipts
                .len()
        });
    }
}

/// Blob sidecar broadcast via /n42/blobs/1 GossipSub topic.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct BlobSidecarBroadcast {
    pub block_hash: B256,
    pub view: u64,
    pub sidecars: Vec<(B256, Vec<u8>)>,
}

/// Per-block pipeline timing tracker.
///
/// The consensus slot interval acts as a "bus clock": within each tick,
/// build / import / consensus / communication stages run in parallel.
/// This struct records wall-clock timestamps for each stage so we can
/// quantify overlap and identify serialization bottlenecks.
///
/// ```text
/// Slot N clock tick ──────────────────────────────────────── slot_time
/// ├── [Build]           tx_pack + evm_exec + state_root
/// ├── [Broadcast]       block data + blob sidecars
/// ├── [Consensus]       voting rounds (overlaps with import)
/// ├── [Import]          new_payload + fcu (overlaps with consensus)
/// └── [Commit]          finalize
/// ```
#[derive(Debug, Clone)]
pub(crate) struct PipelineTiming {
    /// When we first learned about this block (build trigger or block_data received).
    pub(crate) created: Instant,
    /// Role of this node for the block.
    pub(crate) is_leader: bool,
    /// Leader: payload resolved & broadcast. Follower: block data received.
    pub(crate) build_complete: Option<Instant>,
    /// Eager import (new_payload + fcu) completed.
    pub(crate) import_complete: Option<Instant>,
    /// Consensus committed (Decide received or CommitQC formed).
    pub(crate) committed: Option<Instant>,
}

#[derive(Debug, Default)]
struct TimeoutViewDiag {
    build_start: Option<Instant>,
    build_pool_pending: usize,
    build_pool_queued: usize,
    block_data_received_count: u32,
    first_block_data_received: Option<Instant>,
    timeout_at: Option<Instant>,
    timeout_pool_pending: usize,
    timeout_pool_queued: usize,
}

impl PipelineTiming {
    fn new_follower() -> Self {
        Self {
            created: Instant::now(),
            is_leader: false,
            build_complete: None,
            import_complete: None,
            committed: None,
        }
    }

    /// Produces a one-line summary of pipeline stage durations (ms).
    fn summary(&self) -> String {
        let role = if self.is_leader { "L" } else { "F" };
        let build_ms = self
            .build_complete
            .map(|t| t.duration_since(self.created).as_millis() as u64);
        let import_ms = self
            .import_complete
            .map(|t| t.duration_since(self.created).as_millis() as u64);
        let commit_ms = self
            .committed
            .map(|t| t.duration_since(self.created).as_millis() as u64);
        // Overlap: how much of import happened during consensus (before commit)
        let import_before_commit = match (self.import_complete, self.committed) {
            (Some(imp), Some(com)) if imp <= com => {
                Some(com.duration_since(imp).as_millis() as u64)
            }
            _ => None,
        };
        format!(
            "role={role} build={build}ms import={import}ms commit={commit}ms import_headroom={headroom}ms",
            build = build_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
            import = import_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
            commit = commit_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
            headroom = import_before_commit
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
        )
    }

    /// Emit per-stage metrics histograms.
    fn emit_metrics(&self) {
        if let Some(t) = self.build_complete {
            histogram!("n42_pipeline_build_ms")
                .record(t.duration_since(self.created).as_millis() as f64);
        }
        if let Some(t) = self.import_complete {
            histogram!("n42_pipeline_import_ms")
                .record(t.duration_since(self.created).as_millis() as f64);
        }
        if let Some(t) = self.committed {
            let total = t.duration_since(self.created).as_millis() as f64;
            histogram!("n42_pipeline_total_ms").record(total);
        }
        // Overlap ratio: what fraction of total time was "useful work" vs waiting
        if let (Some(build), Some(import), Some(commit)) =
            (self.build_complete, self.import_complete, self.committed)
        {
            let build_dur = build.duration_since(self.created).as_millis() as f64;
            let import_dur = import.duration_since(self.created).as_millis() as f64;
            let total = commit.duration_since(self.created).as_millis() as f64;
            if total > 0.0 {
                // Parallelism ratio: (build + import) / total.  >1.0 means good overlap.
                let parallelism = (build_dur + import_dur) / total;
                gauge!("n42_pipeline_parallelism").set(parallelism);
            }
        }
    }
}

/// Deferred finalization: Decide arrived before BlockData (f=0 race).
struct PendingFinalization {
    view: u64,
    block_hash: B256,
    #[allow(dead_code)]
    commit_qc: QuorumCertificate,
}

/// Consensus agreement and execution finality are deliberately separate.
/// A CommitQC records `Committed`; a successful speculative `new_payload`
/// promotes the exact hash to `ExecutionReady`; only a successful canonical
/// FCU records `Finalized`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AsyncCommitStage {
    Committed,
    ExecutionReady,
    Finalized,
}

struct AsyncCommitState {
    view: u64,
    block_hash: B256,
    commit_qc: QuorumCertificate,
    stage: AsyncCommitStage,
    finalize_in_flight: bool,
    committed_at: Instant,
}

type FinalizeDone = (u64, B256, QuorumCertificate, bool);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportOutcome {
    Valid,
    Syncing,
    Invalid,
    /// Executed; the committed-head rule does not place it yet, so the head stayed.
    Unplaced,
}
type ImportDone = (B256, u64, ImportOutcome, u64);
type SidecarDiffWork = (u64, B256, n42_execution::state_diff::StateDiff);
type SharedBlockData = Arc<Vec<u8>>;

/// Removes a hash from the in-flight eager import set when the import task
/// ends, whatever its outcome.
struct EagerImportInFlight {
    set: Arc<std::sync::Mutex<HashSet<B256>>>,
    hash: B256,
}

impl EagerImportInFlight {
    fn enter(set: &Arc<std::sync::Mutex<HashSet<B256>>>, hash: B256) -> Self {
        set.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(hash);
        Self {
            set: Arc::clone(set),
            hash,
        }
    }
}

impl Drop for EagerImportInFlight {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.hash);
    }
}
type StateDiffReady = (B256, n42_execution::state_diff::StateDiff);
type CommitExecutionTimeout = (u64, B256);
/// The outcome of a Profile-1 deferred proposal check of `hash`.
pub(super) struct DeferredCheckDone {
    pub(super) hash: B256,
    pub(super) parent: B256,
    pub(super) outcome: crate::deferred_check::DeferredCheck,
    /// The checked payload, kept to run a Retry again (`None`: no re-run).
    pub(super) payload: Option<ExecutionData>,
    /// How many times this check has already been run again.
    pub(super) reruns: u8,
}

/// Profile 1: a deferred check that answered Retry, waiting for the import
/// of `parent` to run again. Its re-run count is the block's, in
/// [`DeferredCheckLedger`].
pub(super) struct RetriedDeferredCheck {
    pub(super) hash: B256,
    pub(super) parent: B256,
    pub(super) payload: ExecutionData,
}

/// Profile 1: what the deferred check of one block has done, whichever run
/// reported. The cap and the stale-report rule are per block: a block can
/// be checked more than once (its block data comes again after it left
/// `pending_block_data`, or an earlier run reports late), and each report
/// used to carry its own re-run count.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeferredCheckLedger {
    /// Re-runs started for the block (at most [`MAX_DEFERRED_CHECK_RERUNS`]).
    pub(super) reruns: u8,
    /// A re-run of the block is running; its report is the one to act on.
    pub(super) rerun_in_flight: bool,
    /// A definite verdict (Checked or Refused) was reported; a later Retry
    /// is from a stale run.
    pub(super) decided: bool,
}

/// Retried checks kept at once; the oldest is dropped first (its block then
/// gets no Round-1 vote here, and the view times out without it).
const MAX_RETRIED_DEFERRED_CHECKS: usize = 32;
/// Recent imports a Retry is matched against when it lands after them.
const MAX_DEFERRED_CHECK_INPUTS: usize = 64;
/// Re-runs of one block's check: a Retry whose input is present (a
/// transient state read error) is run again at once, but not forever.
const MAX_DEFERRED_CHECK_RERUNS: u8 = 3;
/// Blocks whose deferred-check ledger is kept; the oldest is forgotten
/// first (long after its view ended).
const MAX_DEFERRED_CHECK_LEDGER: usize = 256;

type EagerImportDone = (
    B256,
    u64,
    B256,
    u64,
    bool,
    Option<n42_execution::state_diff::StateDiff>,
);

pub struct CommittedBlock {
    pub view: u64,
    pub block_hash: B256,
    pub commit_qc: QuorumCertificate,
    pub payload: Vec<u8>,
    /// Compressed payload length without materializing another owned copy.
    pub(crate) payload_len: usize,
    /// Exact live BlockData envelope, shared with the pending/recent caches.
    /// Sync/recovery paths materialize `payload` only when they actually serve it.
    pub(crate) block_data: Option<SharedBlockData>,
    pub validator_changes: Option<Vec<n42_primitives::consensus::ValidatorChange>>,
    /// Full execution lineage from the previously execution-validated head to
    /// this committed block. It may include a prepared ancestor that never
    /// obtained its own CommitQC before a timeout/restart.
    pub execution_lineage: Vec<SyncPayload>,
}

impl CommittedBlock {
    /// Bytes of block data this entry keeps alive: its payload, its envelope
    /// (shared with the short pending caches while the block is fresh) and
    /// any raw execution lineage.
    fn retained_bytes(&self) -> usize {
        self.payload.len()
            + self.block_data.as_ref().map_or(0, |data| data.len())
            + self
                .execution_lineage
                .iter()
                .map(|payload| payload.block_data.len())
                .sum::<usize>()
    }

    fn retained_payload(&self) -> Vec<u8> {
        if !self.payload.is_empty() {
            return self.payload.clone();
        }
        self.block_data
            .as_ref()
            .and_then(|data| bincode::deserialize::<BlockDataBroadcast>(data.as_slice()).ok())
            .map(|broadcast| broadcast.payload_json)
            .unwrap_or_default()
    }
}

#[derive(Clone)]
struct RecentBlockData {
    view: u64,
    block_hash: B256,
    block_data: SharedBlockData,
    payload_len: usize,
    /// Populated only after reth accepts the exact payload as valid. The raw
    /// broadcast envelope itself is unauthenticated, so lineage code must not
    /// trust metadata merely claimed by its sender.
    execution_parent_hash: Option<B256>,
    execution_block_number: Option<u64>,
    execution_has_staking_target: Option<bool>,
    /// State-tree delta derived from the locally received compact execution
    /// output. It is attached only after reth validates the matching payload,
    /// so commit-time sidecars can reuse it without trusting peer bytes.
    execution_state_diff: Option<n42_execution::state_diff::StateDiff>,
}

/// Bridges the consensus engine with the P2P network layer and reth Engine API.
///
/// Runs as a background task via `tokio::select!` over network events, engine outputs,
/// pacemaker timeouts, and BlockReady signals.
pub struct ConsensusService {
    engine: ConsensusEngine,
    /// Enables bidirectional H2-v4 consensus conversion. `None` preserves the
    /// native network and observer behavior exactly.
    h2_v4_identity: Option<n42_network::h2_v4::H2V4ChainIdentity>,
    /// Profile 1 (mixed production standard): the header gate every imported
    /// block and every Round-1 vote passes. `None` on every other chain.
    profile1: Option<crate::profile1_header::Profile1ImportGate>,
    /// E14 fork-choice tags of a deferred-execution chain (Profile 1):
    /// safe = the committed head's parent, finalized = the highest persisted
    /// block at or below safe. `None`: every tag names the committed block.
    fcu_tags: Option<crate::fcu_tags::ForkchoiceTags>,
    /// Where the committed head is published for JSON-RPC's `latest`.
    committed_head: Option<crate::committed_head::CommittedHeadHandle>,
    /// E12 halt latch of a Profile-1 node; `None` on every other chain.
    halt: Option<Arc<crate::halt::Halt>>,
    /// Committed block per height (Profile 1), for conflicting commits.
    committed_heights: crate::halt::CommittedHeights,
    /// H2-authenticated block hash -> consensus view. Gov5 block gossip is not
    /// executed until one of these bindings exists.
    h2_v4_block_views: BTreeMap<B256, u64>,
    /// The highest header view allowed for a parent still bound to the
    /// sentinel 0 ([`parent_view_limit`]), the highest over the children that
    /// asked for it. An entry lives as long as the sentinel does.
    h2_v4_parent_view_limits: HashMap<B256, u64>,
    /// Insertion order for the bounded binding map above. `BTreeMap::pop_first`
    /// is hash order, not age order: once the map reached capacity, a live
    /// low-valued block hash could otherwise evict itself immediately and
    /// strand its already-received body in the unbound cache forever.
    h2_v4_block_view_order: VecDeque<B256>,
    /// Header-derived execution height for authenticated/interoperable blocks.
    /// This lets asynchronous `Valid` completions advance the exact height
    /// floor without confusing a newer consensus count for executed state.
    h2_v4_block_numbers: BTreeMap<B256, u64>,
    /// Structurally valid gov5 bodies that arrived before their H2 binding.
    h2_v4_unbound_blocks: unbound_bodies::UnboundBodies,
    /// Authenticated ancestry collected newest-to-oldest during far catch-up.
    /// It is released to Engine API only in ascending block order.
    h2_v4_catchup_blocks: BTreeMap<u64, (PeerId, Vec<u8>, u64)>,
    /// Explicitly bounded block count for authenticated reverse-ancestry
    /// catch-up. Production keeps the conservative default; qualification can
    /// opt into a larger, hard-capped window for a known retained chain.
    h2_v4_catchup_buffer_blocks: usize,
    /// Avoids rescanning the bounded hash-indexed execution metadata while a
    /// reverse catch-up holds the same durable head for many thousands of
    /// incoming ancestors.
    h2_v4_last_pruned_head_block_number: Option<u64>,
    h2_v4_catchup_active: bool,
    /// Blocks reth already holds as persisted canonical above the recovered
    /// consensus head (hash -> number), set once at start-up. Startup can
    /// rewind the consensus head below reth's persisted head (a stale
    /// snapshot); catch-up must then not FCU to these blocks, since an FCU to
    /// an ancestor of reth's persisted head fails with "too deep reorg".
    persisted_canonical_suffix: HashMap<B256, u64>,
    /// Journalled blocks the AM35 replay brought back to `new_payload(Valid)`
    /// above the committed head without a forkchoice update (an uncommitted
    /// lock and its unpersisted ancestors), hash -> number. Reth holds them as
    /// validated side blocks, so a Gov5 child of one is not missing its
    /// parent; it is imported like a child of any eagerly validated block.
    replayed_side_blocks: HashMap<B256, u64>,
    /// Range catch-up client over gov5 bodies-by-range (`range_sync.rs`).
    /// Idle unless an authenticated block reveals a gap above its threshold.
    range_catchup: crate::range_catchup::RangeCatchup,
    /// AM42 catch-up and entry bookkeeping.
    am42: rejoin::Am42Tracker,
    /// Range replies decoded off the loop (`spawn_blocking`), back in order
    /// of completion. Polled only while the client is active.
    range_decoded: range_sync::RangeDecodeLane,
    /// The CP1 anchor Commit QC of a start whose restored lock is genesis,
    /// adopted through the engine's QC jump when the loop starts (after the
    /// signing profile is configured).
    cp1_anchor_qc: Option<QuorumCertificate>,
    /// Adoptions of the CP1 anchor QC the engine refused (its output
    /// channel was full); retried from the loop up to
    /// [`range_sync::CP1_ANCHOR_MAX_ATTEMPTS`].
    cp1_anchor_attempts: u32,
    /// Block P+1 of a CP1 start whose bundle carried `next-block.rlp`, with
    /// the path of its stored copy: imported once at start
    /// ([`Self::import_cp1_next_block`]), then the copy is removed.
    cp1_next_block: Option<(n42_network::Gov5GossipBlock, std::path::PathBuf)>,
    /// The stored copy of an imported CP1 next block, kept until reth holds
    /// the block persisted (hash, number, path, last check): reth persists
    /// asynchronously, and a crash before that must find the copy again.
    cp1_next_block_cleanup: Option<(B256, u64, std::path::PathBuf, Option<Instant>)>,
    /// Stage timings of the current range catch-up run (devlog-195).
    catchup_timings: range_import::CatchupTimings,
    /// Payloads prepared ahead of the engine in range catch-up; 0 imports
    /// block by block (`N42_RANGE_PIPELINE`).
    range_pipeline_depth: usize,
    /// Blocks ahead of the engine whose senders the pipelined range import
    /// verifies into the engine's caches; 0 leaves them to the engine
    /// (`N42_RANGE_SENDER_AHEAD`).
    range_sender_ahead: usize,
    /// Peers that failed to serve an authenticated block hash during the
    /// current bounded retry round. A mixed Rust/Gov set may gossip a child
    /// from a Rust validator whose execution head is also behind; retrying
    /// that same peer forever prevents either Rust node from reaching a Gov
    /// peer that already has the missing parent.
    h2_v4_fetch_failed_peers: BTreeMap<B256, (Instant, HashSet<PeerId>)>,
    /// When a peer last answered a fetch by hash, of whatever block, with a
    /// wrong body.
    h2_v4_wrong_body_at: HashMap<PeerId, Instant>,
    /// When an expired fetch of a hash was last warned about.
    h2_v4_fetch_warned_at: HashMap<B256, Instant>,
    /// The missing header the committed-head rule asks for now. It may be the
    /// execution head's own, which no other request asks for.
    committed_head_gap: Option<B256>,
    /// Accepted Gov5 block-by-hash commands awaiting a body. The network layer
    /// has its own bounded request table, but capacity/cooldown suppression is
    /// intentionally non-blocking; this orchestrator-owned deadline guarantees
    /// that a consensus-authenticated body is retried even if no failure event
    /// can be emitted for a command that was suppressed before transmission.
    h2_v4_fetch_requested_at: HashMap<B256, (Instant, PeerId)>,
    /// Exponential backoff per hash after refused or failed fetches. While a
    /// hash is held, every request for it is parked (peer, native-copy flag)
    /// and sent once the hold ends; a fulfilled fetch clears it.
    h2_v4_fetch_backoff: crate::fetch_backoff::FetchBackoff<B256, (PeerId, bool)>,
    /// Round-robin cursor over connected peers for the gov5 execution pull
    /// (see `state_mgmt::initiate_gov5_execution_pull`).
    gov5_execution_pull_rounds: u64,
    /// When the last gov5 execution pull was issued; throttles the per-view
    /// re-arm to one pull per fetch deadline.
    gov5_execution_pull_last_at: Option<Instant>,
    /// The execution head last seen by the per-view re-arm and when it was
    /// first seen there. A head unchanged for a fetch deadline while a staged
    /// block waits for its parent marks the reverse walk as stalled
    /// (see `state_mgmt::refetch_natively_cached_ancestry_gap`).
    gov5_ancestry_stall_probe: Option<(Instant, B256)>,
    /// The missing parent at which the reverse walk stands.
    gov5_standing_walk: Option<StandingWalk>,
    /// How often the start head of the void views was asked for, and when last.
    start_head_asked: (usize, Option<Instant>),
    /// Recently delivered block hashes. This mirrors the network-layer
    /// fulfillment tombstones because request commands are fire-and-forget:
    /// a network-side suppression cannot otherwise stop this orchestrator from
    /// recording a nonexistent request and retrying it two seconds later.
    h2_v4_fetch_fulfilled_at: HashMap<B256, Instant>,
    /// Dropped bodies whose fetch the network still notes as done, because it
    /// could not be told, and when it is told again.
    h2_v4_unlifted_fetches: (HashSet<B256>, Option<Instant>),
    /// Network port (Caplin sentinel-client seam). One in-process adapter today
    /// (`NetworkHandle`); the trait object lets the orchestrator move into a
    /// service crate without depending on `n42-network` / libp2p internals.
    network: Arc<dyn ConsensusNetwork>,
    /// High-priority: consensus messages only (Vote, Proposal, PrepareQC, etc.)
    consensus_event_rx: Option<mpsc::Receiver<NetworkEvent>>,
    consensus_backlog: ConsensusBacklog,
    /// Where the engine stands, for the network's checks.
    engine_marks: Arc<n42_network::message_checks::EngineMarks>,
    /// When the held R2 vote, and the vote held by the committed-head rule,
    /// are looked at next: fixed times, since the loop makes its timers anew
    /// in every step and a relative one would never end under load.
    held_commit_retry_at: Option<Instant>,
    committed_head_recheck_at: Option<Instant>,
    /// When it was looked at last, and how many commits had begun to wait
    /// ([`Self::hurry_committed_head_recheck`]).
    committed_head_checked_at: Option<Instant>,
    committed_head_held_seen: u64,
    /// Views of late commits in the commit lifecycle: they do not move a build
    /// that is planned.
    late_commit_views: BTreeSet<u64>,
    /// What an abstaining engine waits for before its abstention ends.
    arrivals: abstention::ArrivalWait,
    /// When each peer was last asked for its highest CommitQC.
    commit_asked: HashMap<PeerId, Instant>,
    /// Lower-priority: data events (BlockData, TX, Sync, Peers)
    net_event_rx: mpsc::Receiver<NetworkEvent>,
    output_rx: mpsc::Receiver<EngineOutput>,
    /// The execution-layer seam (Caplin-style `ExecutionEngine`). `None` for
    /// tests / EL-less observer paths. One in-process adapter
    /// (`RethExecutionLayer`) wraps the reth engine + payload-builder handles.
    el: Option<Arc<dyn ExecutionLayer>>,
    consensus_state: Option<Arc<SharedConsensusState>>,
    /// Most recent locally execution-validated committed head. This is deliberately
    /// distinct from `committed_block_count`: HotStuff agreement may advance before
    /// reth has accepted the corresponding payload.
    head_block_hash: B256,
    /// Canonical execution height paired with `head_block_hash`. Historical
    /// H2 bodies released from the unbound cache at or below this floor are
    /// already executed and must not consume the bounded catch-up suffix.
    head_block_number: u64,
    /// Highest committed/sync view whose block reth confirmed as `Valid`.
    /// Guards async finalize/import completions from regressing the executed head.
    execution_validated_head_view: u64,
    /// Bounded record of speculative eager imports that reth already accepted.
    /// A matching commit may promote the block without waiting for a second EL result.
    eager_execution_validated: VecDeque<B256>,
    /// State-tree sidecar diffs staged at commit time, applied only once
    /// execution is CONFIRMED (advance_execution_validated_head) - never on a
    /// block reth could still reject.
    pending_sidecar_diffs: BTreeMap<u64, (B256, n42_execution::state_diff::StateDiff)>,
    /// Exact block hash reth confirmed for each staged sidecar view. A diff is
    /// never flushed merely because a later view advanced; its staged hash
    /// must match this execution-valid canonical binding first.
    execution_validated_sidecar_hashes: BTreeMap<u64, B256>,
    /// Committed views whose compact execution output was unavailable or
    /// malformed when the block committed. A gap is an ordering barrier:
    /// later diffs remain staged until late BlockData recovers the missing one.
    missing_sidecar_diffs: BTreeMap<u64, B256>,
    /// Confirmed sidecar diffs waiting for the single FIFO background worker.
    /// A shared queue is required because separate spawn_blocking calls can
    /// acquire the StateSink lock out of commit order.
    sidecar_apply_queue: Arc<std::sync::Mutex<VecDeque<SidecarDiffWork>>>,
    sidecar_apply_worker_running: Arc<std::sync::atomic::AtomicBool>,
    /// Highest view accepted by the sidecar worker, retained across worker
    /// lifetimes so a later queue cannot replay or regress an already-applied
    /// append-ordered diff.
    last_sidecar_applied_view: Arc<std::sync::atomic::AtomicU64>,
    last_commit_qc: Option<QuorumCertificate>,
    /// Cached `keccak256(commit_qc.aggregate_signature)` — avoids re-hashing on every payload build.
    prev_randao_cache: B256,
    block_ready_tx: mpsc::Sender<PayloadBuildReady>,
    block_ready_rx: mpsc::Receiver<PayloadBuildReady>,
    /// Seal and publish permits of the leader's build tasks: a sealed block
    /// leaves the node only after the engine signed its Proposal.
    publish_gate: Arc<publish_gate::PublishGate>,
    fee_recipient: Address,
    slot_time: Duration,
    next_build_at: Option<Instant>,
    next_slot_timestamp: Option<u64>,
    consecutive_empty_skips: u32,
    pending_block_data: BTreeMap<B256, SharedBlockData>,
    /// Raw proposal payloads retained across ordinary pending-cache clears so
    /// CommitQC descendants can prove and serve any prepared execution
    /// ancestors needed by a restarting reth tree.
    recent_block_data: VecDeque<RecentBlockData>,
    pending_executions: HashSet<B256>,
    pending_finalization: Option<PendingFinalization>,
    /// Ordered commit lifecycle. A later execution-ready child never overtakes
    /// an earlier committed parent when canonical FCUs are dispatched.
    async_commit_states: BTreeMap<u64, AsyncCommitState>,
    /// When it was last told that the first of them waits long.
    long_wait_told: Option<Instant>,
    /// Catch-up can complete its Valid FCU before the CommitQC output arrives.
    /// Retain exact hashes so late outputs do not re-arm a completed lifecycle.
    h2_v4_catchup_finalized: HashSet<B256>,
    h2_v4_catchup_finalized_order: VecDeque<B256>,
    /// Blocks that returned `Syncing` from new_payload, queued for retry.
    /// Each entry is `(serialized_data, retry_count)` — dropped after 3 retries.
    syncing_blocks: VecDeque<(Vec<u8>, u32)>,
    /// Deterministic `new_payload(INVALID)` verdicts, bounded by an LRU policy.
    bad_blocks: bad_block_cache::BadBlockCache,
    tx_import_tx: Option<mpsc::Sender<TxImportBatch>>,
    tx_broadcast_rx: Option<mpsc::Receiver<Vec<u8>>>,
    committed_blocks: VecDeque<CommittedBlock>,
    connected_peers: HashSet<PeerId>,
    /// V14-1 signed view report (Profile-1 validators): `None` disables it.
    view_report: Option<view_report::ViewReportNode>,
    /// TC gap `/rpc/view_cert/1` (Profile-1 validators): `None` disables it.
    view_cert: Option<view_cert::ViewCertNode>,
    /// AM42 transport: the delivered set and the receiver's live settings.
    consensus_msg: consensus_msg::ConsensusMsgNode,
    /// The domain of each held QC (`(view, block, aggregate)` -> `Some(true)`
    /// Commit, `Some(false)` Vote, `None` neither), checked once; read by
    /// the view-report and view-cert servers.
    held_qc_domains: Vec<(view_report::QcKey, Option<bool>)>,
    /// Pending leader-proposal quorum gate for a specific view.
    ///
    /// `LeaderBuildWaitMode::Direct` means the gate will call
    /// `do_trigger_payload_build` directly once quorum is reached.
    /// `LeaderBuildWaitMode::Scheduled` means the gate re-enters
    /// `schedule_payload_build` once quorum is reached.
    leader_build_waiting_view: Option<(u64, LeaderBuildWaitMode)>,
    /// Earliest instant at which the startup leader may propose for the
    /// associated view. Peer-connect events can satisfy the quorum gate before
    /// the configured warmup floor, so the floor must be tracked separately
    /// from the recheck timer.
    leader_build_not_before: Option<(u64, Instant)>,
    sync_in_flight: bool,
    sync_started_at: Option<Instant>,
    /// `[from_view, to_view]` of the most recent in-flight sync / catch-up
    /// request. Sync responses are validated against this range so a peer
    /// cannot inject blocks we never asked for (T2a). Cleared together with
    /// `sync_requested_peers` when that request group completes.
    sync_request_range: Option<(u64, u64)>,
    /// Peers to which the active sync range was actually sent. Responses from
    /// any other peer are unsolicited and must not clear or mutate active sync
    /// state. Catch-up fan-out keeps every successful recipient here until one
    /// returns useful data or all recipients finish.
    sync_requested_peers: HashSet<PeerId>,
    state_file: Option<PathBuf>,
    /// AM38 item 9: the current view of the last snapshot written to
    /// `state_file`. A view change above it writes a new snapshot, so the
    /// current view and `c` survive a crash during a run of timeouts.
    persisted_view: std::sync::atomic::AtomicU64,
    /// AM38 item 9 / E15: the view whose view-change snapshot failed to
    /// persist (0 = none). No block is built, sealed or proposed at or below
    /// it until a later snapshot covering it succeeds; a restart would
    /// restore a lower view and could propose a second block in it.
    unpersisted_view: std::sync::atomic::AtomicU64,
    validator_set_for_sync: Option<ValidatorSet>,
    /// View at which a validator_changes block was applied during sync.
    /// Guards the epoch-advance check in the sync loop: we only fire advance_epoch
    /// at a boundary if the staging came from a block we actually replayed in sync
    /// (not from pre-existing live-consensus state), preventing premature advances.
    epoch_sync_staged_view: Option<u64>,
    mobile_packet_tx: Option<mpsc::Sender<(B256, u64)>>,
    leader_payload_rx: mpsc::Receiver<(B256, SharedBlockData)>,
    leader_payload_tx: mpsc::Sender<(B256, SharedBlockData)>,
    /// Receives notifications when a background `import_and_notify` task completes.
    /// Tuple: (block_hash, view, execution outcome, block timestamp).
    import_done_rx: mpsc::Receiver<ImportDone>,
    import_done_tx: mpsc::Sender<ImportDone>,
    /// Receives finalize-FCU completion from the optional async finalize path.
    /// Tuple: (view, block_hash, commit_qc, finalized).
    finalize_done_rx: mpsc::Receiver<FinalizeDone>,
    finalize_done_tx: mpsc::Sender<FinalizeDone>,
    /// Highest view whose committed block the execution layer has finalized.
    /// Finalize tasks finish out of order; one that arrives after a later
    /// committed block was finalized is refused as a reorg and reads this to
    /// tell that case from a real failure.
    finalized_view_mark: Arc<std::sync::atomic::AtomicU64>,
    blob_store: Option<Arc<dyn BlobStorePort>>,
    /// Compact-block execution-output cache behind the [`ExecutionOutputCache`]
    /// port. `None` ⇒ compact-block inject/take are no-ops (tests / EL-less).
    exec_output_cache: Option<Arc<dyn ExecutionOutputCache>>,
    /// True while a background import task is running.
    bg_import_in_flight: bool,
    /// Hashes already queued or in-flight for background import.
    /// Prevents duplicate Case B work for the same block.
    bg_import_hashes: HashSet<B256>,
    /// Queue of pending imports waiting for the current bg import to finish.
    /// Entries: (serialized_block_data, block_hash, view).
    bg_import_queue: VecDeque<(SharedBlockData, B256, u64)>,
    /// Speculative build: eager import tasks notify when a block is imported to reth.
    /// Allows the next leader to start building before consensus commits the current block.
    eager_import_done_tx: mpsc::Sender<EagerImportDone>,
    eager_import_done_rx: mpsc::Receiver<EagerImportDone>,
    /// Profile 1, Phase B: deferred proposal checks run beside the eager
    /// import report `(block, parent, outcome)` here.
    deferred_check_tx: mpsc::Sender<DeferredCheckDone>,
    deferred_check_rx: mpsc::Receiver<DeferredCheckDone>,
    /// Profile 1: checks that answered Retry, run again when the import of
    /// their parent completes ([`Self::rerun_deferred_checks_after`]).
    deferred_check_retries: VecDeque<RetriedDeferredCheck>,
    /// Profile 1: the latest blocks whose import completed here, so that a
    /// Retry reported after its parent's import is run again at once.
    deferred_check_inputs: VecDeque<B256>,
    /// Profile 1: per checked block, its re-runs and verdict
    /// ([`DeferredCheckLedger`]), oldest first.
    deferred_check_ledger: VecDeque<(B256, DeferredCheckLedger)>,
    /// Wakes a committed lifecycle that did not receive `new_payload(Valid)`
    /// within the bounded grace period. The timer runs outside the consensus
    /// loop; its handler starts the retained-data import/catch-up fallback.
    commit_execution_timeout_tx: mpsc::Sender<CommitExecutionTimeout>,
    commit_execution_timeout_rx: mpsc::Receiver<CommitExecutionTimeout>,
    /// State-tree delta completion is deliberately separate from eager import.
    /// `new_payload(Valid)` unblocks finalization and the next leader; deriving
    /// an auxiliary QMDB/Twig sidecar must never extend that critical cadence.
    state_diff_ready_tx: mpsc::Sender<StateDiffReady>,
    state_diff_ready_rx: mpsc::Receiver<StateDiffReady>,
    /// Hash of the block whose speculative build is in progress.
    /// Set when build is triggered by eager import (before consensus commit).
    /// Cleared on ViewChanged or when finalize confirms the block.
    speculative_build_hash: Option<B256>,
    /// Blocks this leader builds ahead of their views: held payloads and
    /// reports, child builds, guards and execution-layer tips, per view.
    ahead: ahead::AheadState,
    /// View and parent hash for which a payload build task is currently running.
    /// Prevents duplicate builds based on the same parent, which produce different
    /// blocks at the same height and overwhelm reth with conflicting `new_payload` calls
    /// — triggering pipeline sync and chain stalls.
    building_on_parent: Option<PayloadBuildContext>,
    /// When the current payload build was triggered. Used to measure actual build duration
    /// in PipelineTiming (created → build_complete). Reset when build finishes or is cancelled.
    build_triggered_at: Option<Instant>,
    /// Notifies the orchestrator when a payload resolve task finishes (success or failure).
    /// Used to clear `building_on_parent` so new builds are not permanently blocked
    /// when a resolve task takes longer than the pacemaker timeout.
    build_complete_tx: mpsc::Sender<PayloadBuildContext>,
    build_complete_rx: mpsc::Receiver<PayloadBuildContext>,
    /// Staking scan/persist behind the [`StakingSink`] port.
    staking_sink: Option<Arc<dyn StakingSink>>,
    /// Validated staking classifications waiting for execution-block order.
    /// Commit can overtake eager validation, so unknown blocks are filled in
    /// later without ever skipping the durable staking watermark forward.
    pending_staking_scans: BTreeMap<u64, (B256, bool)>,
    /// Reward + matured-stake withdrawal computation behind the
    /// [`WithdrawalSource`] port (build-path query).
    withdrawal_source: Option<Arc<dyn WithdrawalSource>>,
    committed_block_count: u64,
    /// Tracks the timestamp of the last built/committed block to prevent
    /// "invalid timestamp" errors from the Engine API.  The Engine API requires
    /// `new_payload_attributes.timestamp > head_block.timestamp` (strictly greater).
    /// Without this guard, fast block production (slot_time=0 or f=0 single-node)
    /// can produce two blocks within the same wall-clock second, violating the rule.
    last_committed_timestamp: u64,
    /// Timestamp when the current view started (recorded on ViewChanged).
    /// Used to measure commit latency: time from view start to BlockCommitted.
    view_started_at: Option<tokio::time::Instant>,
    /// Epoch schedule loaded from `epoch_schedule.json`.
    /// Used to pre-stage the next epoch's validator set at each epoch transition.
    epoch_schedule: Option<EpochSchedule>,
    /// Buffer for batching tx forwards to the current leader.
    tx_forward_buffer: Vec<Vec<u8>>,
    /// View in which a missing remote tx-forward leader was already reported.
    /// A deliberately absent validator can hold a view for the full pacemaker
    /// timeout, so the 50 ms flush tick must not emit the same warning repeatedly.
    tx_forward_missing_leader_warned_view: Option<u64>,
    /// Last R1/R2 vote sent in the current view. If direct delivery was lost and
    /// the view has not advanced, retry it periodically to the collector.
    pending_vote_resend: Option<PendingVoteResend>,
    /// Last H2 publish time per distinct encoded message. An identical
    /// message is published at most once per `H2_REBROADCAST_MIN_INTERVAL`:
    /// on the H2 transport every broadcast is a gossip publish plus one direct
    /// stream to every validator, so any echo between this node and its peers
    /// (a relayed timeout answered with a timeout, a duplicate that a peer
    /// re-forwards) amplifies into hundreds of streams per second, exhausts
    /// request-response capacity on both ends and starves block delivery
    /// (observed on chain 94: 3,151 dropped inbound streams in 40 s, then no
    /// block bodies for 20 minutes). Intentional resends run at 2 s and 12 s.
    recent_h2_broadcasts: std::sync::Mutex<HashMap<[u8; 32], Instant>>,
    /// gov5's simulated committee pool when the chain's genesis enables one.
    /// A leader then stamps `parentBeaconRoot = Blake3(parent evidence)` into
    /// the payload it builds, as gov5's `Prepare` does; without the parent's
    /// native header the build is refused rather than stamped wrongly.
    committee_pool: Option<Arc<n42_consensus::SimulatedCommitteePool>>,
    /// The member cannot seal a gov5 block (no local QMDB root); never start a
    /// payload build, let the view time out like an absent validator.
    leader_disabled: bool,
    /// Profile-1 follower (AM6): a verifying non-validator. It imports and
    /// checks every block like a validator but never votes, times out,
    /// proposes or builds; see [`Self::with_follower`].
    follower: bool,
    /// Per-block pipeline timing tracker. Populated incrementally as events flow
    /// through the orchestrator. Logged and emitted as metrics at commit time.
    /// Bounded to 32 entries; older entries are evicted.
    pipeline_timings: HashMap<B256, PipelineTiming>,
    /// Last local consensus commit wall-clock. Used for inter-block cadence metrics.
    last_commit_instant: Option<Instant>,
    last_commit_view: Option<u64>,
    last_commit_hash: Option<B256>,
    /// Observation-only high-TPS timeout diagnostics keyed by consensus view.
    timeout_view_diags: BTreeMap<u64, TimeoutViewDiag>,
    /// Last committed parent for which commit->build_start has already been recorded.
    commit_to_build_recorded_parent: Option<B256>,
    /// Block hashes for which eager import received a deterministic
    /// `new_payload(Valid)` verdict. Non-Valid attempts are never recorded, so
    /// an out-of-order child cannot suppress the missing parents needed for
    /// catch-up, and a validated block never hides its fork sibling.
    eager_import_block_guard: Arc<execution_bridge::EagerImportGuard>,
    /// Hashes whose follower eager import is still executing. The
    /// execution-ready deadline must not start a second import of a block
    /// that is already being executed: both would run the same block at once.
    eager_imports_in_flight: Arc<std::sync::Mutex<HashSet<B256>>>,
    /// Profile 1: blocks that arrived before anything named them.
    unnamed: unnamed::UnnamedBlocks,
    early: early_proposal::EarlyBlocks,
    /// Hashes whose cached block data an eager import task found not to be
    /// that block: bytes that do not decompress or decode, a payload of
    /// another hash, or one the engine called invalid. The envelope's hash is
    /// only claimed until then, so the loop drops such an entry
    /// ([`Self::drop_rejected_block_data`]) before it lets the entry stand in
    /// for the block.
    rejected_block_data: Arc<std::sync::Mutex<HashSet<B256>>>,
    /// AM35 block journal (shared with the vote log): block data is staged
    /// here as it arrives, made durable before an R2 vote, and replayed into
    /// the execution layer on restart.
    block_journal: Option<Arc<crate::block_journal::BlockJournal>>,
    /// Fast propose mode: skip slot boundary alignment, build immediately after
    /// ViewChanged/BlockCommitted. Consensus voting naturally paces block production.
    /// Enabled by `N42_FAST_PROPOSE=1`. Default: false (grid-aligned slots).
    fast_propose: bool,
    /// Moves finalize forkchoiceUpdated off the consensus select-loop hot path.
    /// Enabled by default; `N42_ASYNC_FINALIZE_FCU=0` is the controlled fallback.
    async_finalize_fcu: bool,
    /// Deferred state-root mode (env `N42_DEFER_STATE_ROOT`, read once by the node
    /// at construction). When set, finalized blocks log a deferred-state-root note.
    /// Cached as a `bool` so the orchestrator no longer calls the reth EVM helper.
    defer_state_root: bool,
    /// Sparse Binary Merkle Tree for parallel state commitment, behind the
    /// [`StateSink`] port. Updated asynchronously after each committed block.
    jmt: Option<Arc<dyn StateSink>>,
    /// Twig state tree for append-only state commitments, behind the
    /// [`StateSink`] port. Updated asynchronously after each committed block.
    twig: Option<Arc<dyn StateSink>>,
    /// ZK proof scheduler behind the [`ZkSink`] port: generates ZK proofs
    /// asynchronously as a sidecar. Enabled by `N42_ZK_PROOF=1`.
    zk_scheduler: Option<Arc<dyn ZkSink>>,
    /// Whether deterministic validator PeerIds may be derived when no explicit
    /// `p2p_peer_id` bindings are configured.
    allow_deterministic_validator_peers: bool,
    /// Profile 1 without PeerId bindings: validators are authenticated by
    /// BLS-signed messages only, so an epoch change installs no bindings.
    unbound_validator_peers: bool,
    /// Admin command receiver for RPC-originated validator reconfig requests.
    admin_rx: Option<mpsc::Receiver<crate::consensus_state::AdminCommand>>,
    /// MDBX-backed store for per-block consensus evidence (QC + mobile attestation).
    /// Shares the JMT MDBX environment. Written after each committed block.
    evidence_store: Option<Arc<n42_jmt::EvidenceStore>>,
    /// Per-peer rate limiter for messages that would otherwise force the engine
    /// into the BLS-heavy QC view-jump path. See `view_jump_throttle.rs`.
    view_jump_throttle: view_jump_throttle::ViewJumpThrottle,
    /// The next epoch whose scheduled set last failed to stage with a warn:
    /// the retry on every later `ViewChanged` logs at debug.
    epoch_stage_failure_warned: Option<u64>,
}

impl ConsensusService {
    fn h2_v4_fetch_fulfilled_recently(&mut self, block_hash: B256, now: Instant) -> bool {
        if self
            .h2_v4_fetch_fulfilled_at
            .get(&block_hash)
            .is_some_and(|fulfilled_at| {
                now.saturating_duration_since(*fulfilled_at) < H2_V4_FETCH_FULFILLED_RETENTION
            })
        {
            return true;
        }
        self.h2_v4_fetch_fulfilled_at.remove(&block_hash);
        false
    }

    fn remember_h2_v4_fetch_fulfilled(&mut self, block_hash: B256, now: Instant) {
        self.h2_v4_fetch_backoff.clear(&block_hash);
        // Delivered anew: the note holds again.
        self.h2_v4_unlifted_fetches.0.remove(&block_hash);
        if self.h2_v4_fetch_fulfilled_at.len() >= MAX_H2_V4_FETCH_FULFILLED {
            self.h2_v4_fetch_fulfilled_at.retain(|_, fulfilled_at| {
                now.saturating_duration_since(*fulfilled_at) < H2_V4_FETCH_FULFILLED_RETENTION
            });
        }
        if self.h2_v4_fetch_fulfilled_at.len() >= MAX_H2_V4_FETCH_FULFILLED
            && let Some(oldest) = self
                .h2_v4_fetch_fulfilled_at
                .iter()
                .min_by_key(|(_, fulfilled_at)| *fulfilled_at)
                .map(|(hash, _)| *hash)
        {
            self.h2_v4_fetch_fulfilled_at.remove(&oldest);
        }
        self.h2_v4_fetch_fulfilled_at.insert(block_hash, now);
    }

    /// The body of `block_hash` was delivered and is gone again: it can be
    /// asked for at once. The network keeps a note of its own.
    fn forget_fulfilled_fetch(&mut self, block_hash: B256) {
        // The network's note may stand without this one. If it cannot be told
        // (its lane is full), it is told again soon, at the latest before the
        // body is asked for. Both notes run out after 30 s.
        if let Err(error) = self.lift_fulfilled_fetch(block_hash)
            && self.h2_v4_unlifted_fetches.0.len() < MAX_H2_V4_FETCH_FULFILLED
            && self.h2_v4_unlifted_fetches.0.insert(block_hash)
        {
            self.h2_v4_unlifted_fetches
                .1
                .get_or_insert(Instant::now() + H2_V4_FETCH_REQUEUE);
            debug!(target: "n42::interop::h2v4", %block_hash, %error, "could not re-arm the Gov5 fetch of a dropped body yet");
        }
    }

    fn lift_fulfilled_fetch(&mut self, block_hash: B256) -> Result<(), NetworkError> {
        self.network.rearm_gov5_block_fetch(block_hash)?;
        self.h2_v4_fetch_fulfilled_at.remove(&block_hash);
        self.h2_v4_unlifted_fetches.0.remove(&block_hash);
        Ok(())
    }

    /// Tells the network of the dropped bodies it could not be told of before.
    fn lift_waiting_fetches(&mut self, now: Instant) {
        if self.h2_v4_unlifted_fetches.1.is_none_or(|at| now < at) {
            return;
        }
        let waiting: Vec<_> = self.h2_v4_unlifted_fetches.0.iter().copied().collect();
        let all = waiting
            .into_iter()
            .all(|hash| self.lift_fulfilled_fetch(hash).is_ok());
        self.h2_v4_unlifted_fetches.1 = (!all).then(|| now + H2_V4_FETCH_REQUEUE);
    }

    fn request_h2_v4_gov5_block(&mut self, peer: PeerId, block_hash: B256) {
        self.request_h2_v4_gov5_block_inner(peer, block_hash, true);
    }

    /// `native_copy_counts = false` fetches the Gov5 copy of a hash although
    /// native block data for it is cached (and its fetch was retired for that
    /// reason): the reverse walk can stage only the Gov5 copy.
    fn request_h2_v4_gov5_block_inner(
        &mut self,
        peer: PeerId,
        block_hash: B256,
        native_copy_counts: bool,
    ) {
        let now = Instant::now();
        self.drop_rejected_block_data();
        for dropped in self.unnamed.take_dropped() {
            self.forget_fulfilled_fetch(dropped);
        }
        if block_hash == B256::ZERO {
            return;
        }
        if self.h2_v4_unlifted_fetches.0.contains(&block_hash)
            && self.lift_fulfilled_fetch(block_hash).is_err()
        {
            self.h2_v4_fetch_backoff.park_until(
                block_hash,
                now + H2_V4_FETCH_REQUEUE,
                (peer, native_copy_counts),
            );
            return;
        }
        if native_copy_counts
            && (self.h2_v4_fetch_fulfilled_recently(block_hash, now)
                || self.pending_block_data.contains_key(&block_hash))
        {
            return;
        }
        if self.is_held_head(block_hash)
            || self.h2_v4_unbound_blocks.contains_key(&block_hash)
            || self
                .h2_v4_block_numbers
                .get(&block_hash)
                .is_some_and(|height| self.h2_v4_catchup_holds(*height, block_hash))
            || self.h2_v4_fetch_requested_at.contains_key(&block_hash)
        {
            return;
        }
        // Refused recently: park the request until the backoff ends instead
        // of re-sending it at once (a refusal loop reached ~1000/s).
        if self.h2_v4_fetch_backoff.is_held(&block_hash, now) {
            self.h2_v4_fetch_backoff
                .park(&block_hash, (peer, native_copy_counts));
            return;
        }
        let peer = if self.sent_wrong_body(&peer, now) {
            let asked = self.h2_v4_fetch_failed_peers.get(&block_hash);
            self.next_fetch_peer(asked.map(|(_, asked)| asked), now)
                .unwrap_or(peer)
        } else {
            peer
        };
        match self.network.request_gov5_block_by_hash(peer, block_hash) {
            Ok(()) => {
                self.h2_v4_fetch_requested_at
                    .insert(block_hash, (Instant::now(), peer));
                while self.h2_v4_fetch_requested_at.len() > 2048 {
                    let Some(oldest) = self
                        .h2_v4_fetch_requested_at
                        .iter()
                        .min_by_key(|(_, (requested_at, _))| *requested_at)
                        .map(|(hash, _)| *hash)
                    else {
                        break;
                    };
                    self.h2_v4_fetch_requested_at.remove(&oldest);
                }
                debug!(target: "n42::interop::h2v4", %peer, %block_hash, "tracking authenticated Gov5 block fetch");
            }
            Err(error) => {
                // Sent once the lane has room, by the fetch timer.
                self.h2_v4_fetch_backoff.park_until(
                    block_hash,
                    now + H2_V4_FETCH_REQUEUE,
                    (peer, native_copy_counts),
                );
                if self.warns_of_fetch(block_hash, now) {
                    warn!(target: "n42::interop::h2v4", %peer, %block_hash, %error, "could not queue authenticated Gov5 block fetch; retrying (said once a minute)");
                }
            }
        }
    }

    /// Whether `peer` lately answered a fetch by hash with a wrong body.
    fn sent_wrong_body(&self, peer: &PeerId, now: Instant) -> bool {
        self.h2_v4_wrong_body_at
            .get(peer)
            .is_some_and(|at| now.saturating_duration_since(*at) <= FAULT_WINDOW)
    }

    /// The next connected peer for a fetch by hash that is not among `asked`:
    /// validators first, others after them, one that lately sent a wrong body last.
    fn next_fetch_peer(&self, asked: Option<&HashSet<PeerId>>, now: Instant) -> Option<PeerId> {
        let validators = self.network.all_validator_peers();
        self.connected_peers
            .iter()
            .filter(|peer| asked.is_none_or(|asked| !asked.contains(*peer)))
            .min_by_key(|peer| {
                let validator = validators.iter().any(|(_, known)| known == *peer);
                (self.sent_wrong_body(peer, now), !validator)
            })
            .copied()
    }

    /// Whether `block_hash` is the execution head and nothing of it is missing.
    fn is_held_head(&self, block_hash: B256) -> bool {
        block_hash == self.head_block_hash && self.committed_head_gap != Some(block_hash)
    }

    /// Whether an expired fetch of `block_hash` is warned about now: once a minute.
    fn warns_of_fetch(&mut self, block_hash: B256, now: Instant) -> bool {
        self.h2_v4_fetch_warned_at
            .retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(60));
        if self.h2_v4_fetch_warned_at.contains_key(&block_hash) {
            return false;
        }
        self.h2_v4_fetch_warned_at.insert(block_hash, now);
        true
    }

    fn retry_expired_h2_v4_fetches(&mut self) {
        let now = Instant::now();
        self.lift_waiting_fetches(now);
        self.release_due_h2_v4_fetches(now);
        let expired = self
            .h2_v4_fetch_requested_at
            .iter()
            .filter_map(|(hash, (requested_at, peer))| {
                (now.duration_since(*requested_at) >= H2_V4_FETCH_RETRY_TIMEOUT)
                    .then_some((*hash, *peer))
            })
            .collect::<Vec<_>>();
        for (block_hash, previous_peer) in expired {
            self.h2_v4_fetch_requested_at.remove(&block_hash);
            if self.h2_v4_fetch_fulfilled_recently(block_hash, now)
                || self.is_held_head(block_hash)
                || self.pending_block_data.contains_key(&block_hash)
                || self.h2_v4_unbound_blocks.contains_key(&block_hash)
            {
                continue;
            }
            let attempted = {
                let entry = self
                    .h2_v4_fetch_failed_peers
                    .entry(block_hash)
                    .or_insert_with(|| (now, HashSet::new()));
                if now.duration_since(entry.0) >= H2_V4_FETCH_RETRY_ROUND {
                    entry.0 = now;
                    entry.1.clear();
                }
                entry.1.insert(previous_peer);
                entry.1.clone()
            };
            while self.h2_v4_fetch_failed_peers.len() > 2048 {
                self.h2_v4_fetch_failed_peers.pop_first();
            }
            let mut retry_peer = self.next_fetch_peer(Some(&attempted), now);
            if retry_peer.is_none() {
                // Every connected peer has had one bounded attempt. Start a
                // fresh round instead of leaving this ancestry hash stranded.
                if let Some(entry) = self.h2_v4_fetch_failed_peers.get_mut(&block_hash) {
                    entry.0 = now;
                    entry.1.clear();
                }
                retry_peer = self.next_fetch_peer(None, now);
            }
            if let Some(retry_peer) = retry_peer {
                counter!("n42_h2_v4_block_fetch_deadline_retries_total").increment(1);
                if self.warns_of_fetch(block_hash, now) {
                    warn!(
                        target: "n42::interop::h2v4",
                        %block_hash,
                        %previous_peer,
                        %retry_peer,
                        attempted = attempted.len(),
                        "authenticated Gov5 block fetch deadline expired; retrying (said once a minute)"
                    );
                }
                self.request_h2_v4_gov5_block(retry_peer, block_hash);
            } else {
                self.h2_v4_fetch_requested_at
                    .insert(block_hash, (now, previous_peer));
            }
        }
    }

    /// Sends the parked fetches whose backoff has ended, to the parked peer
    /// while it is connected, else to the next one in the usual order.
    fn release_due_h2_v4_fetches(&mut self, now: Instant) {
        for (block_hash, (parked_peer, native_copy_counts)) in
            self.h2_v4_fetch_backoff.take_due(now)
        {
            let peer = if self.connected_peers.contains(&parked_peer) {
                Some(parked_peer)
            } else {
                self.next_fetch_peer(None, now)
            };
            match peer {
                Some(peer) => {
                    self.request_h2_v4_gov5_block_inner(peer, block_hash, native_copy_counts)
                }
                // No peer: it stays parked for another fetch deadline.
                None => self.h2_v4_fetch_backoff.park_until(
                    block_hash,
                    now + H2_V4_FETCH_RETRY_TIMEOUT,
                    (parked_peer, native_copy_counts),
                ),
            }
        }
    }

    async fn retire_h2_v4_fetch_satisfied_elsewhere(&mut self, block_hash: B256) {
        self.h2_v4_fetch_requested_at.remove(&block_hash);
        self.h2_v4_fetch_failed_peers.remove(&block_hash);
        self.remember_h2_v4_fetch_fulfilled(block_hash, Instant::now());
        // The observer and participant orchestrators share one network
        // service, but intentionally keep independent ancestry trackers. A
        // body delivered to this orchestrator can therefore satisfy a fetch
        // started by the other one. Always retire the network-layer hash;
        // conditioning this command on the local tracker leaves that shared
        // request alive until its transport deadline.
        if let Err(error) = self
            .network
            .cancel_gov5_block_fetch_reliable(block_hash)
            .await
        {
            warn!(
                target: "n42::interop::h2v4",
                %block_hash,
                %error,
                "could not retire Gov5 fetch satisfied by another delivery path"
            );
        }
    }

    fn remember_h2_v4_block_view(&mut self, block_hash: B256, view: u64) {
        const MAX_H2_V4_BLOCK_BINDINGS: usize = 2048;
        if !self.h2_v4_block_views.contains_key(&block_hash) {
            self.h2_v4_block_view_order.push_back(block_hash);
        }
        self.h2_v4_block_views.insert(block_hash, view);
        if view != 0 {
            self.h2_v4_parent_view_limits.remove(&block_hash);
        }
        while self.h2_v4_block_views.len() > MAX_H2_V4_BLOCK_BINDINGS {
            let Some(oldest) = self.h2_v4_block_view_order.pop_front() else {
                break;
            };
            self.h2_v4_block_views.remove(&oldest);
            self.h2_v4_parent_view_limits.remove(&oldest);
        }
    }

    fn prune_executed_h2_v4_catchup_history(&mut self) {
        while self
            .h2_v4_catchup_blocks
            .first_key_value()
            .is_some_and(|(height, _)| *height <= self.head_block_number)
        {
            self.h2_v4_catchup_blocks.pop_first();
        }
        if self.h2_v4_last_pruned_head_block_number != Some(self.head_block_number) {
            self.h2_v4_block_numbers
                .retain(|_, height| *height > self.head_block_number);
            self.h2_v4_last_pruned_head_block_number = Some(self.head_block_number);
        }
        if self.h2_v4_catchup_blocks.is_empty() {
            self.h2_v4_catchup_active = false;
        }
    }

    fn remember_h2_v4_block_number(&mut self, hash: B256, number: u64) {
        self.h2_v4_block_numbers.insert(hash, number);
        let limit = self
            .h2_v4_catchup_buffer_blocks
            .saturating_add(DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS);
        while self.h2_v4_block_numbers.len() > limit {
            self.h2_v4_block_numbers.pop_first();
        }
    }

    fn stage_h2_v4_catchup_block(
        &mut self,
        source: PeerId,
        rlp: Vec<u8>,
        height: u64,
        authenticated_view: u64,
        activate: bool,
    ) -> bool {
        self.prune_executed_h2_v4_catchup_history();
        if self.h2_v4_catchup_blocks.len() >= self.h2_v4_catchup_buffer_blocks
            && !self.h2_v4_catchup_blocks.contains_key(&height)
        {
            error!(
                target: "n42::interop::h2v4",
                limit = self.h2_v4_catchup_buffer_blocks,
                height,
                "authenticated Gov5 catch-up exceeds the bounded buffer"
            );
            return false;
        }
        let hash = n42_network::gov5_attributable_hash(&rlp);
        if self.h2_v4_catchup_keeps_parent(height, &rlp, authenticated_view) {
            debug!(target: "n42::interop::h2v4", height, "sibling of a staged block's parent not staged");
        } else {
            self.h2_v4_catchup_blocks
                .insert(height, (source, rlp, authenticated_view));
        }
        if let Some(hash) = hash {
            self.offer_commit_of_header(height, hash);
        }
        if activate {
            self.h2_v4_catchup_active = true;
        }
        let buffered = self.h2_v4_catchup_blocks.len();
        if buffered == 1 || buffered.is_multiple_of(1024) {
            info!(
                target: "n42::interop::h2v4",
                buffered,
                oldest_height = self.h2_v4_catchup_blocks.first_key_value().map(|(height, _)| *height),
                newest_height = self.h2_v4_catchup_blocks.last_key_value().map(|(height, _)| *height),
                execution_head_number = self.head_block_number,
                "authenticated Gov5 reverse ancestry progress"
            );
        }
        true
    }

    /// A commit in the header of a fetched block may lie on another chain than C, and no
    /// block of that chain may ever be checked here: it is placed as soon as the headers are
    /// here. The commit in a staged child's header says more than that in its parent's.
    fn offer_commit_of_header(&self, height: u64, hash: B256) {
        let covered = height
            .checked_add(1)
            .and_then(|above| self.h2_v4_catchup_blocks.get(&above))
            .and_then(|(_, child, _)| n42_network::gov5_header_link(child))
            .is_some_and(|(child, parent)| parent == hash && header_carries_commit(&child));
        let resolver = self.engine.committed_head_resolver();
        if covered {
            // The walk of the child's commit goes on with this header.
            resolver.note_header_below();
        } else {
            resolver.note_header(hash);
        }
    }

    /// Whether the block staged at `height` is `hash`. Bytes that name no
    /// block count as it: they are not fetched again.
    fn h2_v4_catchup_holds(&self, height: u64, hash: B256) -> bool {
        self.h2_v4_catchup_blocks
            .get(&height)
            .is_some_and(|(_, rlp, _)| {
                n42_network::gov5_attributable_hash(rlp).is_none_or(|staged| staged == hash)
            })
    }

    /// Whether the block staged at `height` stays although `rlp` came for the
    /// same height: it is the parent of the block staged above it, and `rlp`
    /// is a sibling from no later view than that child. Copies of an abandoned
    /// sibling then cannot break a linked suffix again and again.
    fn h2_v4_catchup_keeps_parent(&self, height: u64, rlp: &[u8], view: u64) -> bool {
        let (Some((_, held, _)), Some((_, child, child_view))) = (
            self.h2_v4_catchup_blocks.get(&height),
            height
                .checked_add(1)
                .and_then(|above| self.h2_v4_catchup_blocks.get(&above)),
        ) else {
            return false;
        };
        let Some((_, parent)) = n42_network::gov5_header_link(child) else {
            return false;
        };
        view <= *child_view
            && n42_network::gov5_attributable_hash(rlp) != Some(parent)
            && n42_network::gov5_attributable_hash(held) == Some(parent)
    }

    /// `(source, parent)` of every staged block whose parent is neither
    /// staged, nor executed here, nor at or below the head.
    fn unlinked_h2_v4_catchup_parents(&self) -> Vec<(PeerId, B256)> {
        let mut missing = Vec::new();
        let mut below: Option<(u64, Option<B256>)> = None;
        for (&height, (source, rlp, _)) in &self.h2_v4_catchup_blocks {
            let link = n42_network::gov5_header_link(rlp);
            let staged_parent = below.filter(|(at, _)| at.checked_add(1) == Some(height));
            if let Some((_, parent)) = link
                && height.saturating_sub(1) > self.head_block_number
                && staged_parent.is_none_or(|(_, hash)| hash.is_some_and(|hash| hash != parent))
                && !self.executed_above_head(parent, height.saturating_sub(1))
            {
                missing.push((*source, parent));
            }
            below = Some((height, link.map(|(hash, _)| hash)));
        }
        missing
    }

    /// Whether reth validated block `hash` of height `number` above the head:
    /// it was executed here and is not committed yet.
    fn executed_above_head(&self, hash: B256, number: u64) -> bool {
        number > self.head_block_number
            && (self.replayed_side_blocks.get(&hash) == Some(&number)
                || (self.eager_execution_validated.contains(&hash)
                    && self.h2_v4_block_numbers.get(&hash) == Some(&number)))
    }

    /// The highest block executed here above the head that the block staged
    /// one height up builds on.
    fn executed_h2_v4_catchup_base(&self) -> Option<(u64, B256)> {
        let eager = self
            .eager_execution_validated
            .iter()
            .filter_map(|hash| Some((*self.h2_v4_block_numbers.get(hash)?, *hash)));
        let replayed = self
            .replayed_side_blocks
            .iter()
            .map(|(hash, number)| (*number, *hash));
        eager
            .chain(replayed)
            .filter(|(number, hash)| {
                *number > self.head_block_number
                    && number
                        .checked_add(1)
                        .and_then(|above| self.h2_v4_catchup_blocks.get(&above))
                        .and_then(|(_, rlp, _)| n42_network::gov5_header_link(rlp))
                        .is_some_and(|(_, parent)| parent == *hash)
            })
            .max()
    }

    fn ready_h2_v4_bound_blocks_in_height_order(&self) -> Vec<B256> {
        let mut ready = self
            .h2_v4_unbound_blocks
            .iter()
            .filter(|(hash, _)| self.h2_v4_block_views.contains_key(*hash))
            .map(|(hash, body)| {
                let height = self.decode_wire_block(&body.rlp)
                    .map(|block| block.header.number)
                    // Keep malformed entries visible to the canonical handler,
                    // which records the rejection. They sort behind valid bodies.
                    .unwrap_or(u64::MAX);
                (height, *hash)
            })
            .collect::<Vec<_>>();
        ready.sort_unstable();
        ready.into_iter().map(|(_, hash)| hash).collect()
    }

    #[cfg(test)]
    fn ready_h2_v4_catchup_heights(&self) -> Option<Vec<u64>> {
        self.ready_h2_v4_catchup_heights_from(self.head_block_number, self.head_block_hash)
    }

    /// The staged heights that extend `(base_number, base_hash)`, in order.
    /// The base is the execution head, or a block the range
    /// client imported without a forkchoice update (a repeated header view).
    fn ready_h2_v4_catchup_heights_from(
        &self,
        base_number: u64,
        base_hash: B256,
    ) -> Option<Vec<u64>> {
        if !self.h2_v4_catchup_active {
            return None;
        }
        // During a far reverse walk, the suffix is deliberately contiguous at
        // its newest end but has not reached the durable execution head yet.
        // This readiness function is called after every lifecycle event; a
        // full newest-to-oldest scan here makes catch-up quadratic. The oldest
        // buffered body can close the suffix only when it is the exact direct
        // successor of the durable head. Keep the common incomplete check O(1)
        // and perform the full hash-chain validation only once that boundary
        // is present.
        let expected_first_height = base_number.checked_add(1)?;
        // Blocks at or below the base are not part of a suffix above it.
        let (&first_height, (_, oldest_rlp, _)) = self
            .h2_v4_catchup_blocks
            .range(expected_first_height..)
            .next()?;
        if first_height != expected_first_height {
            return None;
        }
        let oldest = self.decode_wire_block(oldest_rlp).ok()?;
        if oldest.header.parent_hash != base_hash {
            return None;
        }
        // The unbound-message cache can release old, already-executed blocks
        // after a QC jump authenticates their hashes. Starting at the newest
        // authenticated block, select only the exact parent-hash chain that
        // terminates at the durable execution head.
        let (&last_height, (_, newest_rlp, _)) = self.h2_v4_catchup_blocks.last_key_value()?;
        let newest = self.decode_wire_block(newest_rlp).ok()?;
        let mut expected_hash = newest.block_hash;
        let mut height = last_height;
        let mut selected_heights = Vec::new();
        loop {
            let (_, candidate_rlp, _) = self.h2_v4_catchup_blocks.get(&height)?;
            let candidate = self.decode_wire_block(candidate_rlp).ok()?;
            if candidate.block_hash != expected_hash {
                return None;
            }
            selected_heights.push(height);
            if candidate.header.parent_hash == base_hash {
                selected_heights.reverse();
                return Some(selected_heights);
            }
            if height == 0 {
                return None;
            }
            expected_hash = candidate.header.parent_hash;
            height -= 1;
        }
    }

    async fn release_ready_h2_v4_catchup_blocks(&mut self) -> bool {
        if self
            .release_ready_h2_v4_catchup_blocks_from(self.head_block_number, self.head_block_hash)
            .await
        {
            return true;
        }
        // The suffix may build on a block that was executed here and not
        // committed (a prepared lock), whose height a sibling may hold.
        if !self.h2_v4_catchup_active {
            return false;
        }
        let Some((number, hash)) = self.executed_h2_v4_catchup_base() else {
            return false;
        };
        self.release_ready_h2_v4_catchup_blocks_from(number, hash)
            .await
    }

    /// Asks for the start head of the void views when they refused something and it was not
    /// held against them yet: one peer after the other, every five seconds.
    fn ask_for_start_head(&mut self) {
        const EVERY: Duration = Duration::from_secs(5);
        let Some(head) = n42_consensus::void_views::head_to_ask_for() else {
            return;
        };
        let (times, last) = self.start_head_asked;
        if last.is_some_and(|at| at.elapsed() < EVERY) || self.connected_peers.is_empty() {
            return;
        }
        let at = times % self.connected_peers.len();
        if let Some(peer) = self.connected_peers.iter().nth(at).copied() {
            self.start_head_asked = (times.wrapping_add(1), Some(Instant::now()));
            self.request_h2_v4_gov5_block(peer, head);
        }
    }

    /// Drops what is staged above the blocks that link to the base, when it is an older
    /// branch: the lowest of it names another parent than the block staged below it and is of
    /// an earlier view. That branch cannot grow down to the base any more, and it kept the
    /// linked blocks from being released. On a gap, or under a later view, nothing is dropped;
    /// nor when a block of it is committed, locked, waits for its commit or was named with a
    /// view that is no earlier: a proposal alone gives the linked block its view.
    fn drop_older_branch_above(&mut self, base_number: u64, base_hash: B256) -> bool {
        if !self.h2_v4_catchup_active {
            return false;
        }
        let mut below: Option<u64> = None;
        let (mut parent, mut number) = (base_hash, base_number);
        let (stale, linked_view) = loop {
            let Some(height) = number.checked_add(1) else {
                return false;
            };
            let Some((_, rlp, view)) = self.h2_v4_catchup_blocks.get(&height) else {
                return false;
            };
            let Some((hash, names)) = n42_network::gov5_header_link(rlp) else {
                return false;
            };
            if names != parent {
                match below {
                    Some(below) if *view < below => break (height, below),
                    _ => return false,
                }
            }
            (parent, number, below) = (hash, height, Some(*view));
        };
        let resolver = self.engine.committed_head_resolver();
        let needed = |height: u64, rlp: &[u8], view: u64| {
            let Some(hash) = n42_network::gov5_attributable_hash(rlp) else {
                return false;
            };
            let named = self.h2_v4_block_views.get(&hash).copied().unwrap_or(0);
            view.max(named) >= linked_view
                || self.engine.locked_qc().block_hash == hash
                || self.h2_v4_commit_names(hash)
                || resolver.committed_block().is_some_and(|(c, _)| c == hash)
                || resolver.commit_waits_for(hash)
                // Under C with any block of the branch is its lowest one: one walk.
                || (height == stale && self.under_committed_head(hash))
        };
        if (self.h2_v4_catchup_blocks.range(stale..))
            .any(|(height, (_, rlp, view))| needed(*height, rlp, *view))
        {
            return false;
        }
        let dropped = self.h2_v4_catchup_blocks.split_off(&stale);
        for (_, rlp, _) in dropped.values() {
            // Asked for again at once if a certificate names it later.
            if let Some(hash) = n42_network::gov5_attributable_hash(rlp) {
                self.forget_fulfilled_fetch(hash);
            }
        }
        warn!(
            target: "n42::interop::h2v4",
            blocks = dropped.len(),
            from = stale,
            linked_through = number,
            "staged blocks of an older branch dropped; the blocks below them go to import"
        );
        true
    }

    async fn release_ready_h2_v4_catchup_blocks_from(
        &mut self,
        base_number: u64,
        base_hash: B256,
    ) -> bool {
        let mut ready = self.ready_h2_v4_catchup_heights_from(base_number, base_hash);
        if ready.is_none() && self.drop_older_branch_above(base_number, base_hash) {
            ready = self.ready_h2_v4_catchup_heights_from(base_number, base_hash);
        }
        let Some(selected_heights) = ready else {
            return false;
        };
        let mut catchup = Vec::with_capacity(selected_heights.len());
        for height in selected_heights {
            let Some(entry) = self.h2_v4_catchup_blocks.remove(&height) else {
                error!(target: "n42::interop::h2v4", height, "selected Gov5 catch-up block disappeared");
                return false;
            };
            catchup.push(entry);
        }
        // Everything left is an unrelated historical release or a stale
        // branch at/below the selected suffix. Retaining it would poison the
        // next catch-up activation.
        self.h2_v4_catchup_blocks.clear();
        self.h2_v4_catchup_active = false;
        info!(
            target: "n42::interop::h2v4",
            blocks = catchup.len(),
            "releasing reverse-delivered authenticated Gov5 ancestry in execution order"
        );
        let mut decoded = Vec::with_capacity(catchup.len());
        for (catchup_source, catchup_rlp, catchup_view) in catchup {
            match self.decode_wire_block(&catchup_rlp) {
                Ok(block) => decoded.push((catchup_source, block, catchup_view)),
                Err(error) => {
                    error!(target: "n42::interop::h2v4", %error, "buffered Gov5 block failed repeat decoding");
                    return false;
                }
            }
        }
        // N1(b): the segment is one parent chain in execution order. A block
        // at or below the highest one a verified CommitQC names is committed;
        // the blocks above it are only certified (a PrepareQC, a justify or a
        // TC high QC) and may still be abandoned, so they are executed but do
        // not move the head, safe or the execution-validated floor.
        let covered_through = decoded
            .iter()
            .rposition(|(_, block, _)| self.h2_v4_known_committed(block.block_hash));
        for (index, (catchup_source, catchup_block, catchup_view)) in
            decoded.into_iter().enumerate()
        {
            let commit_covered = covered_through.is_some_and(|last| index <= last);
            if !self
                .import_h2_v4_catchup_block(
                    catchup_source,
                    catchup_block,
                    catchup_view,
                    commit_covered,
                )
                .await
            {
                return false;
            }
        }
        info!(
            target: "n42::interop::h2v4",
            execution_validated_view = self.execution_validated_head_view,
            execution_validated_head = %self.head_block_hash,
            "authenticated Gov5 ancestry reached a durable execution head"
        );
        true
    }

    /// Decodes a gov5-wire block with the header layout of this chain.
    fn decode_wire_block(
        &self,
        rlp: &[u8],
    ) -> Result<n42_network::Gov5GossipBlock, n42_network::Gov5BlockError> {
        n42_network::decode_block_rlp_for(rlp, self.profile1.is_some())
    }

    /// Runs `admit` on the header gate (`Ok` on every other chain). A header
    /// that neither the gate nor the header store holds may be one of a block
    /// executed here and not committed, a lock or its ancestor: the block
    /// journal has it.
    fn profile1_admit(
        &mut self,
        admit: impl Fn(
            &mut crate::profile1_header::Profile1ImportGate,
        ) -> Result<B256, crate::profile1_header::Profile1Refusal>,
    ) -> Result<(), crate::profile1_header::Profile1Refusal> {
        use crate::profile1_header::Profile1Refusal::{AncestryUnknown, ParentUnknown};
        let mut sought = HashSet::new();
        loop {
            let Some(gate) = self.profile1.as_mut() else {
                return Ok(());
            };
            let refusal = match admit(gate) {
                Ok(_) => return Ok(()),
                Err(refusal) => refusal,
            };
            let missing = match refusal {
                ParentUnknown { parent, .. } => parent,
                AncestryUnknown { missing, .. } => missing,
                _ => return Err(refusal),
            };
            // Each round finds one header more, at most the walk's length.
            if gate.refuses(&missing)
                || sought.len() > crate::profile1_header::PROFILE1_ANCESTRY_DEPTH
                || !sought.insert(missing)
            {
                return Err(refusal);
            }
            match self
                .block_journal
                .as_ref()
                .map(|journal| journal.get(&missing))
            {
                Some(Ok(Some(record))) => self.profile1_seed_persisted_record(&record),
                Some(Err(error)) => {
                    error!(target: "n42::profile1", %missing, %error, "the block journal cannot be read for a header");
                    return Err(refusal);
                }
                _ => return Err(refusal),
            }
        }
    }

    /// Profile 1: admits the header of `hash` through the gate, from `raw`
    /// or from the remembered encoding. `true` on every other chain. A
    /// refused header is logged with its rule id and must not be imported or
    /// voted on.
    pub(super) fn profile1_admit_hash(
        &mut self,
        hash: B256,
        raw: Option<&[u8]>,
        path: &'static str,
    ) -> bool {
        self.profile1_admit(|gate| gate.admit_known(hash, raw))
            .map_err(|refusal| crate::profile1_header::log_profile1_refusal(hash, path, &refusal))
            .is_ok()
    }

    /// Profile 1, live block import: [`Self::profile1_admit_hash`] plus the
    /// B4 live bound `time <= floor(now) + 2`. A block refused only for the
    /// bound is not marked bad; catch-up still imports it without a clock.
    pub(super) fn profile1_admit_live_hash(
        &mut self,
        hash: B256,
        raw: Option<&[u8]>,
        path: &'static str,
    ) -> bool {
        self.profile1_admit(|gate| gate.admit_live_known(hash, raw))
            .map_err(|refusal| self.note_live_refusal(hash, path, &refusal))
            .is_ok()
    }

    /// Profile 1, live block import of a decoded gov5-wire block, with the
    /// B4 live bound (see [`Self::profile1_admit_live_hash`]).
    pub(super) fn profile1_admit_live_block(
        &mut self,
        block: &n42_network::Gov5GossipBlock,
        path: &'static str,
    ) -> bool {
        self.profile1_admit(|gate| gate.admit_live_block(block))
            .map_err(|refusal| self.note_live_refusal(block.block_hash, path, &refusal))
            .is_ok()
    }

    /// Profile 1: admits the header of a decoded gov5-wire block.
    pub(super) fn profile1_admit_block(
        &mut self,
        block: &n42_network::Gov5GossipBlock,
        path: &'static str,
    ) -> bool {
        self.profile1_admit(|gate| gate.admit_block(block))
            .map_err(|refusal| {
                crate::profile1_header::log_profile1_refusal(block.block_hash, path, &refusal)
            })
            .is_ok()
    }

    /// Profile 1, B4 vote half and AM38 item 6: whether this node may send
    /// its Round-1 vote for `hash` in `view` now. `true` on every other chain.
    pub(super) fn profile1_vote_allowed(&mut self, hash: B256, view: u64) -> bool {
        // AM38 item 6: the justify view of the proposal the engine voted on.
        let justify_view = self.engine.round1_vote_justify_view(view, &hash);
        // The leader's vote on its own block: admit the header it sealed. One
        // that is refused is unknown to the checks below.
        if let Err(refusal) = self.profile1_admit(|gate| match gate.own_sealed(&hash) {
            Some(header) => gate.admit(header),
            None => Ok(hash),
        }) {
            crate::profile1_header::log_profile1_refusal(hash, "own_block", &refusal);
        }
        let Some(gate) = self.profile1.as_mut() else {
            return true;
        };
        if let Err(refusal) = gate.check_vote(&hash) {
            self.note_live_refusal(hash, "round1_vote", &refusal);
            return false;
        }
        // Every Profile-1 Round-1 vote is execution-gated and so comes from a
        // pending proposal whose justify view the engine recorded; a vote
        // without one cannot be judged and abstains.
        let Some(justify_view) = justify_view else {
            warn!(target: "n42::interop::h2v4", view, %hash, "Round-1 vote withheld: the proposal's justify view is not known (AM38)");
            return false;
        };
        gate.check_vote_view(&hash, view, justify_view)
            .map_err(|refusal| {
                crate::profile1_header::log_profile1_refusal(hash, "round1_vote", &refusal)
            })
            .is_ok()
    }

    async fn handle_h2_v4_gov5_block(
        &mut self,
        source: PeerId,
        rlp: Vec<u8>,
        requested_hash: Option<B256>,
    ) {
        self.drop_rejected_block_data();
        // The leader sends each block as native block data and as a Gov5
        // block; the native copy usually arrives first. Hashing the header is
        // enough to recognise it, before the full decode (every transaction
        // and the transaction root) runs on the consensus loop. A requested
        // body keeps the full path: its fetch bookkeeping needs the decode.
        // So does every body while a reverse walk waits: the staged suffix is
        // released only when it is contiguous, and the native copy of a block
        // above a missing parent is not executable, so it cannot stand in.
        if requested_hash.is_none()
            && !self.h2_v4_catchup_active
            && let Some(hash) = n42_network::gov5_attributable_hash(&rlp)
            && self.gov5_copy_adds_nothing(&hash)
        {
            counter!("n42_h2_v4_gov5_block_already_cached_total").increment(1);
            // The copy that is here may have come without its header.
            if self.engine.is_abstaining()
                && let Ok(block) = self.decode_wire_block(&rlp)
            {
                self.note_certificate_in_header(block.header.extra_data.as_ref());
            }
            // One that waits here may be dropped, and one whose contents were
            // not looked at may be refused: its fetch goes on.
            if self.profile1.is_some()
                && !self.eager_import_block_guard.already_validated(hash)
            {
                self.unnamed.keep_body(hash, source, rlp, false);
            } else if self.pending_block_data.contains_key(&hash) {
                self.retire_h2_v4_fetch_satisfied_elsewhere(hash).await;
            }
            return;
        }
        let block = match self.decode_wire_block(&rlp) {
            Ok(block) => block,
            Err(error) => {
                counter!("n42_h2_v4_blocks_rejected_total", "reason" => "decode").increment(1);
                warn!(target: "n42::interop::h2v4", %source, %error, "rejected invalid gov5 block body");
                return;
            }
        };
        if requested_hash.is_some_and(|expected| expected != block.block_hash) {
            counter!("n42_h2_v4_blocks_rejected_total", "reason" => "requested_hash").increment(1);
            warn!(target: "n42::interop::h2v4", %source, expected = ?requested_hash, received = %block.block_hash, "gov5 block response hash mismatch");
            return;
        }
        self.note_certificate_in_header(block.header.extra_data.as_ref());
        self.retire_h2_v4_fetch_satisfied_elsewhere(block.block_hash)
            .await;
        let Some(bound_view) = self.h2_v4_block_views.get(&block.block_hash).copied() else {
            self.hold_unbound_body(block.block_hash, source, rlp);
            debug!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, number = block.header.number, "holding gov5 block until H2-v4 authenticates its hash");
            return;
        };
        let header_view = match n42_network::gov5_header_view(&block.header) {
            Ok(view) => view,
            Err(error) => {
                counter!("n42_h2_v4_blocks_rejected_total", "reason" => "header_view").increment(1);
                warn!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, %error, "rejected Gov5 block without an exact header view");
                return;
            }
        };
        // A verified proposal can legitimately re-propose an already built
        // locked block in a later view, so its certificate view may be newer
        // than the immutable view committed into that block's header. The
        // authenticated hash already binds the complete header/body; only a
        // header claiming a view newer than its certificate is impossible.
        // This is the upper half of AM38 item 6 (`header.view <= proposal
        // view`); the lower half (`justify.view < header.view`) needs the
        // proposal's justify and is checked when the Round-1 vote leaves
        // (`profile1_vote_allowed`).
        // Zero remains the internal transitively-authenticated parent sentinel.
        if bound_view != 0 && header_view > bound_view {
            counter!("n42_h2_v4_blocks_rejected_total", "reason" => "consensus_header_view")
                .increment(1);
            warn!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, bound_view, header_view, "rejected Gov5 block whose header view is newer than its H2 certificate");
            return;
        }
        // The hash of a transitively authenticated parent is certain, but its
        // header names its own view, and no certificate was seen for it. A
        // parent is made before its child.
        let own_limit = self
            .h2_v4_parent_view_limits
            .get(&block.block_hash)
            .copied();
        if bound_view == 0
            && let Some(limit) = own_limit
            && header_view > limit
        {
            counter!("n42_h2_v4_blocks_rejected_total", "reason" => "parent_header_view")
                .increment(1);
            warn!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, header_view, limit, "rejected Gov5 parent whose header view does not fit its child's");
            return;
        }
        // A producer can prepare several headers in one view and propose them
        // in successive views. The verified H2 binding, when present, orders
        // these executions; the immutable header view is only its lower bound.
        // Transitively authenticated parents have no certificate binding yet.
        let view = if bound_view == 0 {
            header_view
        } else {
            bound_view
        };
        self.remember_h2_v4_block_view(block.block_hash, view);
        if block.header.number <= self.head_block_number {
            self.prune_executed_h2_v4_catchup_history();
            debug!(
                target: "n42::interop::h2v4",
                %source,
                hash = %block.block_hash,
                number = block.header.number,
                execution_head_number = self.head_block_number,
                "ignoring already-executed historical Gov5 block"
            );
            return;
        }
        // Retain heights only after the body hash has an authenticated H2
        // binding and only while it is ahead of the durable execution floor.
        // Otherwise a stream of unbound or already-executed history could
        // evict the mapping for a live asynchronous Engine API completion.
        // Keep the complete bounded reverse suffix addressable by hash. Live
        // proposals can otherwise start overlapping ancestry walkers: when an
        // already-staged parent falls out of a small hash index, re-downloading
        // it recursively walks the same historical chain again.
        self.remember_h2_v4_block_number(block.block_hash, block.header.number);
        // A consensus-authenticated child header cryptographically binds its
        // exact parent hash. Walk that ancestry newest-to-oldest, but buffer
        // execution until the complete bounded segment can be released in
        // ascending order. This still exercises reverse network delivery while
        // ensuring every parent reaches Engine API before its child.
        // A known hash binding is not proof that the parent reached execution:
        // several future Proposal/QC messages can arrive together and populate
        // the binding map while Reth is still behind. The only safe live
        // boundary is the durable execution head itself.
        // The one exception: a block reth validated above the head, live or
        // in the AM35 journal replay (an uncommitted lock). Reth holds it, but
        // forkchoice does not move to an uncommitted block, so without this
        // its child would wait for a parent no peer is asked for.
        let missing_parent = block.header.number > 0
            && block.header.parent_hash != self.head_block_hash
            && !self.parent_is_replayed_side_block(&block)
            && !self.executed_above_head(
                block.header.parent_hash,
                block.header.number.saturating_sub(1),
            );
        // Profile 1: a proposal alone names no parent. The body waits until a
        // certificate names the parent, or the parent's run has ended.
        let parent_runs = !self.h2_v4_catchup_active
            && self.parent_is_still_to_run(&block.header.parent_hash);
        if missing_parent
            && self.profile1.is_some()
            && (parent_runs
                || !self.parent_is_named(block.block_hash, block.header.parent_hash))
        {
            if self.unnamed.holds(&block.block_hash) {
                self.unnamed.keep_body(block.block_hash, source, rlp, true);
                return;
            }
            debug!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, parent = %block.header.parent_hash, parent_runs, "block waits for its parent's run, or for a certificate that names the parent");
            self.unnamed.hold_child(
                block.block_hash,
                block.header.parent_hash,
                view,
                unnamed::HeldBody::Gov5(source, rlp),
            );
            return;
        }
        // Retain even the direct successor until execution advances. If several
        // authenticated bodies are released from a backlogged consensus batch,
        // the successor may be handled asynchronously just before its child
        // reveals the gap. Without this one-block staging floor, catch-up then
        // lacks the exact first parent and cannot reconnect to the durable head.
        let activate_catchup = self.h2_v4_catchup_active || missing_parent;
        if !self.stage_h2_v4_catchup_block(
            source,
            rlp.clone(),
            block.header.number,
            view,
            activate_catchup,
        ) {
            return;
        }
        if missing_parent {
            // The child header authenticates the exact parent hash, but timeout
            // views mean the parent's view cannot be inferred arithmetically.
            // Record a sentinel until the parent header supplies its exact view.
            if !self
                .h2_v4_block_views
                .contains_key(&block.header.parent_hash)
            {
                self.remember_h2_v4_block_view(block.header.parent_hash, 0);
                // Its body may lie here since before it was bound.
                self.unnamed.note_released();
            }
            // Also one bound before: proposed, it may wait for its own parent.
            if self.unnamed.names_its_parent(&block.block_hash) {
                self.name_block(block.header.parent_hash, unnamed::NamedBy::Descendant);
            }
            // The highest of its children counts: a child is not checked against
            // its parent yet, so a wrong low view in one must not shut the parent
            // out for the others. Each child's view is bounded by its own binding.
            if self.h2_v4_block_views.get(&block.header.parent_hash) == Some(&0) {
                let child_bound = match bound_view {
                    0 => own_limit.unwrap_or(0),
                    bound => bound,
                };
                let from_child =
                    parent_view_limit(header_view, child_bound, self.profile1.is_some());
                self.h2_v4_parent_view_limits
                    .entry(block.header.parent_hash)
                    .and_modify(|limit| *limit = (*limit).max(from_child))
                    .or_insert(from_child);
            }
            // A far gap goes to the range client instead of a block-by-block
            // reverse walk; it hands the gap back if it stops.
            if self.consider_range_catchup(&block) {
                return;
            }
            self.request_h2_v4_gov5_block(source, block.header.parent_hash);
            return;
        }
        if self.h2_v4_catchup_active {
            if !self.release_ready_h2_v4_catchup_blocks().await {
                warn!(
                    target: "n42::interop::h2v4",
                    buffered = self.h2_v4_catchup_blocks.len(),
                    execution_head = %self.head_block_hash,
                    "waiting for authenticated Gov5 suffix to reach the durable execution head"
                );
            }
        } else if self.profile1.is_some() && self.native_copy_runs(&block.block_hash) {
            // Those bytes may prove not to be the block. This body is.
            self.unnamed.keep_body(block.block_hash, source, rlp, true);
        } else {
            self.process_h2_v4_gov5_block(source, block, view).await;
        }
    }

    /// Imports a transitively authenticated catch-up segment synchronously.
    ///
    /// `handle_block_data` is intentionally concurrent for the ordinary live
    /// path. A far-behind node needs the stronger property that every parent
    /// obtains `new_payload(Valid)` before its child and that each successful
    /// FCU immediately persists the exact header-derived view/hash proof.
    /// `commit_covered`: the block is at or below a block a verified
    /// CommitQC names (N1(b)). Only such a block may become reth's head,
    /// safe block and this node's execution-validated floor; any other is
    /// executed and kept as a validated side block until its commit.
    async fn import_h2_v4_catchup_block(
        &mut self,
        source: PeerId,
        block: n42_network::Gov5GossipBlock,
        view: u64,
        commit_covered: bool,
    ) -> bool {
        use range_import::Stage;
        // Profile 1: the header is checked against its parent before the
        // payload reaches execution (reverse-walk and range catch-up alike).
        let started = Instant::now();
        let admitted = self.profile1_admit_block(&block, "catchup");
        self.catchup_timings.record(Stage::Admit, started.elapsed());
        if !admitted {
            return false;
        }
        let Some(el) = self.el.clone() else {
            error!(target: "n42::interop::h2v4", "cannot import authenticated Gov5 catch-up without an execution layer");
            return false;
        };
        let block_hash = block.block_hash;
        let block_number = block.header.number;
        let block_timestamp = block.header.timestamp;
        let started = Instant::now();
        let execution_data = crate::replay_import::build_gov5_gossip_execution_data(&block);
        self.catchup_timings.record(Stage::Build, started.elapsed());
        let execution_data = match execution_data {
            Ok(data) => data,
            Err(error) => {
                error!(target: "n42::interop::h2v4", %source, %block_hash, block_number, view, %error, "could not reconstruct authenticated Gov5 catch-up payload");
                return false;
            }
        };
        // Profile 1: the live proposal block can arrive here instead of
        // through the follower import (its parent was buffered as reverse
        // ancestry, so the release carries both). Its Round-1 vote needs the
        // deferred check as well as the import; run it beside the import as
        // the follower path does, or the vote waits until the view times out.
        if !commit_covered && view >= self.engine.current_view() {
            self.spawn_catchup_deferred_check(block_hash, view, block_number, &execution_data);
        }
        // AM35: a catch-up block may be an unpersisted ancestor of the next
        // block this node commit-votes; keep it where the journal finds it.
        if let Some(journal) = self.block_journal.as_ref() {
            journal.note_lineage(block_hash, block.header.parent_hash, block_number);
            journal.stage_execution(block_hash, view, block_timestamp, &execution_data);
            self.retry_held_commit_vote();
        }

        let started = Instant::now();
        let status = el
            .new_payload_for(ExecutionPath::HISTORICAL_SEQUENTIAL, execution_data)
            .await;
        self.catchup_timings
            .record(Stage::NewPayload, started.elapsed());
        match status {
            Ok(status) if matches!(status.status, PayloadStatusEnum::Valid) => {
                info!(target: "n42::interop::h2v4", %block_hash, block_number, view, "authenticated Gov5 catch-up parent reached new_payload(Valid)");
            }
            Ok(status) => {
                error!(target: "n42::interop::h2v4", %source, %block_hash, block_number, view, status = ?status.status, "authenticated Gov5 catch-up stopped on non-Valid payload");
                return false;
            }
            Err(error) => {
                error!(target: "n42::interop::h2v4", %source, %block_hash, block_number, view, %error, "authenticated Gov5 catch-up new_payload failed");
                return false;
            }
        }

        // Blocks at/below the durable floor have already been made canonical by
        // bootstrap or an earlier run. Re-submitting them to new_payload proves
        // the complete parent chain without issuing a backward FCU.
        if view <= self.execution_validated_head_view {
            let started = Instant::now();
            self.finish_h2_v4_catchup_block(block_hash, block_number, block_timestamp, block.header.parent_hash, view, false)
                .await;
            self.catchup_timings.record(Stage::Post, started.elapsed());
            return true;
        }

        // Already reth's persisted canonical block at this height: new_payload
        // above proved the parent chain, and an FCU here would point reth at an
        // ancestor of its persisted head ("too deep reorg"). The first block
        // that differs from reth's chain still takes the FCU (a sibling reorg).
        if self.persisted_canonical_suffix.get(&block_hash) == Some(&block_number)
            && !self.engine.committed_head_diverged()
        {
            self.persisted_canonical_suffix.remove(&block_hash);
            info!(target: "n42::interop::h2v4", %block_hash, block_number, view, "authenticated Gov5 catch-up block is already reth's persisted canonical block; skipping its FCU");
            let started = Instant::now();
            let finished = self
                .finish_h2_v4_catchup_block(block_hash, block_number, block_timestamp, block.header.parent_hash, view, true)
                .await;
            self.catchup_timings.record(Stage::Post, started.elapsed());
            return finished;
        }

        if !commit_covered || !self.engine.block_under_committed_head(block_hash) {
            info!(target: "n42::interop::h2v4", %block_hash, block_number, view, commit_covered, "authenticated Gov5 catch-up block has no CommitQC here yet or is not placed on the committed chain yet; executed, head and floor unchanged");
            self.note_uncommitted_catchup_block(block_hash, block_number);
            let started = Instant::now();
            self.finish_h2_v4_catchup_block(
                block_hash,
                block_number,
                block_timestamp,
                block.header.parent_hash,
                view,
                false,
            )
            .await;
            self.catchup_timings.record(Stage::Post, started.elapsed());
            return true;
        }

        let forkchoice = self.fcu_state(block_hash, block_hash);
        self.publish_ahead_of_forkchoice(block_hash, view);
        let started = Instant::now();
        let result = el
            .fork_choice_updated_for(ExecutionPath::HISTORICAL_SEQUENTIAL, forkchoice)
            .await;
        self.catchup_timings.record(Stage::Fcu, started.elapsed());
        self.catchup_timings.note_fcu();
        let started = Instant::now();
        match result {
            Ok(result) if matches!(result.payload_status.status, PayloadStatusEnum::Valid) => {
                let finished = self
                    .finish_h2_v4_catchup_block(block_hash, block_number, block_timestamp, block.header.parent_hash, view, true)
                    .await;
                self.catchup_timings.record(Stage::Post, started.elapsed());
                finished
            }
            Ok(result) => {
                error!(target: "n42::interop::h2v4", %source, %block_hash, block_number, view, status = ?result.payload_status.status, "authenticated Gov5 catch-up FCU was not Valid");
                false
            }
            Err(error) => {
                error!(target: "n42::interop::h2v4", %source, %block_hash, block_number, view, %error, "authenticated Gov5 catch-up FCU failed");
                false
            }
        }
    }

    /// The per-block bookkeeping after a catch-up block became canonical in
    /// reth (by its FCU, by a batch FCU above it, or because reth already
    /// held it as persisted canonical). Shared by the serial and the batched
    /// range import. `advancing` is false for a block at or below the
    /// execution-validated view, which only releases its gated vote.
    pub(super) async fn finish_h2_v4_catchup_block(
        &mut self,
        block_hash: B256,
        block_number: u64,
        block_timestamp: u64,
        parent_hash: B256,
        view: u64,
        advancing: bool,
    ) -> bool {
        // Rule 5e, as in `record_eager_import_completion`.
        if self.engine.is_abstaining() {
            self.engine.note_stored_view(view);
        }
        if advancing {
            self.advance_catchup_head(block_hash, block_number, block_timestamp, view).await;
        }
        if let Err(error) = self.engine.process_event(
            n42_consensus::ConsensusEvent::BlockImportedWithParent {
                block_hash,
                parent_hash,
            },
        ) {
            error!(target: "n42::interop::h2v4", %block_hash, view, %error, "could not release execution-gated vote for Gov5 catch-up block");
        }
        self.rerun_deferred_checks_after(block_hash);
        self.release_after(block_hash);
        true
    }

    async fn advance_catchup_head(
        &mut self,
        block_hash: B256,
        block_number: u64,
        block_timestamp: u64,
        view: u64,
    ) {
        self.last_committed_timestamp = self.last_committed_timestamp.max(block_timestamp);
        self.advance_execution_validated_head(
            view,
            block_hash,
            "authenticated Gov5 catch-up",
        );
        self.head_block_number = self.head_block_number.max(block_number);
        // Reth is canonical at this exact hash now. Close
        // matching lifecycle entries so they cannot block the next
        // live commit behind a redundant execution-ready notification.
        self.mark_catchup_commits_finalized(block_hash);
        self.prune_executed_h2_v4_catchup_history();
        crate::qualification_abort_at("execution_validated");
        // This synchronous catch-up path bypasses handle_valid_import,
        // which normally releases the H2 execution-gated vote and
        // closes a matching deferred finalization. Omitting these
        // notifications leaves the consensus state machine waiting
        // forever even though Reth is already canonical at this hash.
        let imported = BlockDataBroadcast {
            block_hash,
            view,
            payload_json: Vec::new(),
            timestamp: block_timestamp,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        self.complete_deferred_finalization(&imported).await;
        // Live consensus crosses epoch boundaries as its view advances; a node
        // catching up by import does not move its view, so cross them here or
        // the first live QC past a boundary names an unresolvable epoch.
        if let Err(error) = self.engine.advance_epochs_for_committed_view(view) {
            error!(target: "n42::interop::h2v4", %block_hash, view, %error, "could not advance epochs for an imported catch-up block");
        }
        self.sync_epoch_side_effects();
    }

    /// N1(b): whether a verified CommitQC known here names `hash`: the
    /// engine's committed QC, the commit lifecycle, the committed ring, or a
    /// block an earlier catch-up made canonical under such a QC.
    pub(super) fn h2_v4_known_committed(&self, hash: B256) -> bool {
        self.h2_v4_commit_names(hash) || self.under_committed_head(hash)
    }

    /// The same without the walk down from the committed head.
    fn h2_v4_commit_names(&self, hash: B256) -> bool {
        self.engine.last_committed_qc().block_hash == hash
            || self
                .async_commit_states
                .values()
                .any(|state| state.block_hash == hash)
            || self
                .committed_blocks
                .iter()
                .any(|block| block.block_hash == hash)
            || self.h2_v4_catchup_finalized.contains(&hash)
    }

    /// Moves the execution head to the committed head's block when it was executed
    /// before its commit was placed and no commit of this run is about to do it.
    pub(super) async fn follow_committed_head(&mut self) {
        let rule = self.engine.committed_head_resolver();
        let (Some((hash, number)), Some(view)) = (rule.committed_block(), rule.committed_view())
        else {
            return;
        };
        // The engine may have told this commit a moment ago: its handler does it all.
        if view <= self.execution_validated_head_view
            || !self.output_rx.is_empty()
            || !self.executed_above_head(hash, number)
            || self.async_commit_states.values().any(|commit| {
                commit.finalize_in_flight
                    || commit.block_hash == hash && commit.stage != AsyncCommitStage::Finalized
            })
            || !self.engine.block_under_committed_head(hash)
        {
            return;
        }
        let Some(el) = self.el.clone() else {
            return;
        };
        let forkchoice = self.fcu_state(hash, hash);
        self.publish_ahead_of_forkchoice(hash, view);
        let result = el
            .fork_choice_updated_for(ExecutionPath::HISTORICAL_SEQUENTIAL, forkchoice)
            .await;
        match result {
            Ok(result) if matches!(result.payload_status.status, PayloadStatusEnum::Valid) => {
                info!(target: "n42::cl::committed_head", block_hash = %hash, block_number = number, view, "the execution head follows the committed head");
                self.advance_catchup_head(hash, number, 0, view).await;
            }
            outcome => {
                warn!(target: "n42::cl::committed_head", block_hash = %hash, block_number = number, view, ?outcome, "the execution head could not follow the committed head; asked again");
            }
        }
    }

    /// Whether `hash` is the committed head's block or one below it, also right after a
    /// start.
    fn under_committed_head(&self, hash: B256) -> bool {
        let rule = self.engine.committed_head_resolver();
        rule.committed_head_reaches(hash) == Some(true)
            && rule.on_committed_chain(hash) == Some(true)
    }

    /// N1(b): a catch-up block executed without a CommitQC. Like an
    /// uncommitted block the AM35 journal replay validated, it is reth's
    /// side block: its child is not missing a parent, and a later commit of
    /// it (or of a descendant) finds it execution-ready and moves the head.
    pub(super) fn note_uncommitted_catchup_block(&mut self, block_hash: B256, block_number: u64) {
        self.replayed_side_blocks.insert(block_hash, block_number);
        self.note_executed_unplaced(block_hash);
    }

    /// An executed block the head did not move to: a commit of it is finalized once
    /// the committed-head rule places it.
    pub(super) fn note_executed_unplaced(&mut self, block_hash: B256) {
        self.record_eager_execution_validated(block_hash);
        self.mark_async_commit_execution_ready(block_hash);
    }

    /// True when `block` builds directly on a block the AM35 journal replay
    /// validated above the execution head. Entries at or below the head are
    /// dropped: forkchoice already covers them.
    fn parent_is_replayed_side_block(&mut self, block: &n42_network::Gov5GossipBlock) -> bool {
        if self.replayed_side_blocks.is_empty() {
            return false;
        }
        let head = self.head_block_number;
        self.replayed_side_blocks.retain(|_, number| *number > head);
        self.replayed_side_blocks
            .get(&block.header.parent_hash)
            .is_some_and(|number| number.checked_add(1) == Some(block.header.number))
    }

    async fn process_h2_v4_gov5_block(
        &mut self,
        source: PeerId,
        block: n42_network::Gov5GossipBlock,
        view: u64,
    ) {
        // The leader sends each block twice: as native block data and as a Gov5
        // block. When the native copy is already cached, the envelope built
        // below is dropped by `handle_block_data` as a duplicate of this hash;
        // skip building it. Rebuilding the payload (a transactions root over
        // the whole body), encoding, compressing and decoding it again ran on
        // the consensus loop and delayed this node's vote by ~300 ms per full
        // block.
        if self.pending_block_data.contains_key(&block.block_hash) {
            counter!("n42_h2_v4_gov5_block_already_cached_total").increment(1);
            debug!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, "native block data already cached; Gov5 copy not converted");
            return;
        }
        if !self.profile1_admit_live_block(&block, "follower_import") {
            return;
        }
        let mut execution_data = match crate::replay_import::build_gov5_gossip_execution_data(
            &block,
        ) {
            Ok(data) => data,
            Err(error) => {
                counter!("n42_h2_v4_blocks_rejected_total", "reason" => "execution_payload")
                    .increment(1);
                warn!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, %error, "could not reconstruct gov5 execution payload");
                return;
            }
        };
        let payload_json = match encode_execution_payload(&mut execution_data) {
            Ok(payload) => compress_payload(&payload.bytes),
            Err(error) => {
                warn!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, %error, "could not serialize gov5 execution payload");
                return;
            }
        };
        let broadcast = BlockDataBroadcast {
            block_hash: block.block_hash,
            view,
            payload_json,
            timestamp: block.header.timestamp,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        match bincode::serialize(&broadcast) {
            Ok(data) => self.handle_block_data(data).await,
            Err(error) => {
                warn!(target: "n42::interop::h2v4", %source, hash = %block.block_hash, %error, "could not encode internal block data")
            }
        }
    }

    /// The end of each turn of the loop.
    async fn release_waiting_bodies(&mut self) {
        // A child body can arrive while its direct parent is still inside
        // an asynchronous new_payload/FCU. That child is correctly staged,
        // but no later network event is guaranteed after the parent moves
        // the durable execution head. Re-check after every selected
        // lifecycle event so an execution completion itself releases the
        // now-contiguous authenticated suffix.
        self.release_ready_h2_v4_catchup_blocks().await;
        // Whatever branch or output released them.
        self.drain_released_gov5_blocks().await;
    }

    /// Goes on with Gov5 bodies that a named block or an ended run released.
    async fn drain_released_gov5_blocks(&mut self) {
        while self.unnamed.take_released() {
            self.drain_h2_v4_bound_blocks().await;
        }
    }

    async fn drain_h2_v4_bound_blocks(&mut self) {
        // The cache is keyed by hash for authentication lookup, but execution
        // ancestry is ordered by height. A temporarily backlogged batch can
        // contain several bodies; hash-order release makes children race their
        // parents and can strand reth in Syncing even though every body arrived.
        let ready = self.ready_h2_v4_bound_blocks_in_height_order();
        for hash in ready {
            if let Some(body) = self.h2_v4_unbound_blocks.remove(&hash) {
                self.handle_h2_v4_gov5_block(body.source, body.rlp, Some(hash)).await;
            }
        }
    }

    /// Returns true when an identical H2 message was published less than
    /// `H2_REBROADCAST_MIN_INTERVAL` ago; records the publish otherwise.
    fn h2_rebroadcast_suppressed(&self, encoded: &[u8]) -> bool {
        let key = *blake3::hash(encoded).as_bytes();
        let now = Instant::now();
        let mut recent = self
            .recent_h2_broadcasts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(last) = recent.get(&key)
            && now.duration_since(*last) < H2_REBROADCAST_MIN_INTERVAL
        {
            return true;
        }
        if recent.len() >= 512 {
            recent.retain(|_, sent| now.duration_since(*sent) < Duration::from_secs(10));
        }
        recent.insert(key, now);
        false
    }

    fn broadcast_engine_consensus(&self, message: ConsensusMessage) -> Result<(), NetworkError> {
        #[cfg(debug_assertions)]
        let mut message = message;
        // Deliberately corrupts our own signatures so a qualification run can
        // observe how peers reject them. Vote and CommitVote go out once per
        // validator per block on the native path too, so an env var alone is
        // not a safe gate: a stray value in a unit file or container image
        // would silently stop this node from producing a valid vote in any
        // view. Compiled out of release builds entirely.
        #[cfg(debug_assertions)]
        if std::env::var("N42_QUALIFICATION_FORGE_CONSENSUS")
            .ok()
            .as_deref()
            == Some("1")
        {
            let forged = BlsSecretKey::key_gen(&[0xA5; 32])
                .expect("fixed qualification BLS key must be valid")
                .sign(b"n42-qualification-forged-consensus");
            match &mut message {
                ConsensusMessage::Proposal(value) => value.signature = forged.clone(),
                ConsensusMessage::Vote(value) => value.signature = forged.clone(),
                ConsensusMessage::CommitVote(value) => value.signature = forged.clone(),
                ConsensusMessage::Timeout(value) => value.signature = forged.clone(),
                ConsensusMessage::NewView(value) => value.signature = forged,
                ConsensusMessage::PrepareQC(_) | ConsensusMessage::Decide(_) => {}
            }
        }
        if let Some(identity) = self.h2_v4_identity {
            let envelope =
                n42_network::consensus_to_h2_v4(identity, &message).map_err(|error| {
                    NetworkError::Codec(format!("H2-v4 consensus conversion failed: {error}"))
                })?;
            let encoded = n42_network::h2_wire::encode_gov5_gossip_message(&envelope.message)
                .map_err(|error| NetworkError::Codec(format!("H2 encoding failed: {error}")))?;
            if self.h2_rebroadcast_suppressed(&encoded) {
                counter!("n42_h2_v4_rebroadcasts_suppressed_total", "kind" => envelope.message.kind().as_str())
                    .increment(1);
                debug!(target: "n42::interop::h2v4", kind = envelope.message.kind().as_str(), "suppressed identical H2 rebroadcast");
                return Ok(());
            }
            self.network.broadcast_h2_v4(envelope)
        } else {
            self.network.broadcast_consensus(message)
        }
    }

    fn vote_resend_delay() -> Duration {
        Duration::from_millis(
            std::env::var("N42_VOTE_RESEND_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(DEFAULT_VOTE_RESEND_MS)
                .max(100),
        )
    }

    fn resend_pending_vote(&mut self) {
        let Some(pending) = self.pending_vote_resend.clone() else {
            return;
        };

        let current_view = self.engine.current_view();
        if pending.view != current_view {
            self.pending_vote_resend = None;
            return;
        }
        // devlog-283: a re-send runs the committed-head verdict again. A
        // refusal drops it; a wait keeps it queued and asks again at the
        // next re-send time (second review, finding 5).
        let voted_block = match &pending.message {
            n42_primitives::ConsensusMessage::Vote(vote) => Some(vote.block_hash),
            n42_primitives::ConsensusMessage::CommitVote(vote) => Some(vote.block_hash),
            _ => None,
        };
        if let Some(block) = voted_block {
            let verdict = self.engine.committed_head_verdict(block);
            match verdict {
                n42_consensus::committed_head::Verdict::Allow => {}
                n42_consensus::committed_head::Verdict::Wait(_) => {
                    counter!("n42_committed_head_resend_waiting_total", "reason" => verdict.label())
                        .increment(1);
                    if let Some(next) = self.pending_vote_resend.as_mut() {
                        next.next_at = Instant::now() + Self::vote_resend_delay();
                    }
                    return;
                }
                n42_consensus::committed_head::Verdict::Refuse(_) => {
                    counter!("n42_committed_head_resend_dropped_total", "reason" => verdict.label())
                        .increment(1);
                    warn!(target: "n42::cl::committed_head", view = pending.view, %block,
                        reason = verdict.label(), "vote re-send dropped: the committed-head rule refuses it");
                    self.pending_vote_resend = None;
                    return;
                }
            }
        }

        let mut delivered_directly = false;
        if self.h2_v4_identity.is_none()
            && let Some(peer_id) = self.network.validator_peer(pending.target)
        {
            match self.network.send_direct(peer_id, pending.message.clone()) {
                Ok(()) => delivered_directly = true,
                Err(error) => warn!(
                    target: "n42::cl::orchestrator",
                    view = pending.view,
                    target = pending.target,
                    %error,
                    "direct vote resend failed; falling back to gossip"
                ),
            }
        }

        if !delivered_directly && let Err(error) = self.broadcast_engine_consensus(pending.message)
        {
            warn!(
                target: "n42::cl::orchestrator",
                view = pending.view,
                target = pending.target,
                %error,
                "fallback gossip vote resend failed"
            );
        }

        counter!("n42_consensus_vote_resends_total", "delivery" => if delivered_directly { "direct" } else { "gossip" })
            .increment(1);
        if let Some(next) = self.pending_vote_resend.as_mut() {
            next.next_at = Instant::now() + Self::vote_resend_delay();
        }
    }

    fn async_finalize_fcu_enabled() -> bool {
        std::env::var("N42_ASYNC_FINALIZE_FCU")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            // Unit tests keep the synchronous completion path unless they opt
            // in explicitly; production uses the asynchronous state machine.
            .unwrap_or(if cfg!(test) { 0 } else { 1 })
            > 0
    }

    fn mobile_packet_generation_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            !matches!(
                std::env::var("N42_DISABLE_MOBILE_PACKETS").ok().as_deref(),
                Some("1") | Some("true") | Some("yes")
            )
        })
    }

    fn cache_pending_block_data(
        &mut self,
        hash: B256,
        data: impl Into<SharedBlockData>,
        protected_hashes: &[B256],
    ) -> bool {
        self.cache_pending_block_data_inner(hash, data.into(), protected_hashes, None)
    }

    fn cache_pending_block_data_with_metadata(
        &mut self,
        hash: B256,
        data: impl Into<SharedBlockData>,
        protected_hashes: &[B256],
        view: u64,
        payload_len: usize,
    ) -> bool {
        self.cache_pending_block_data_inner(
            hash,
            data.into(),
            protected_hashes,
            Some((view, payload_len)),
        )
    }

    fn cache_pending_block_data_inner(
        &mut self,
        hash: B256,
        data: SharedBlockData,
        protected_hashes: &[B256],
        metadata: Option<(u64, usize)>,
    ) -> bool {
        // A Decide-before-BlockData race may have left the sidecar paused at
        // this committed view. Recover the owned StateDiff directly from the
        // late bytes even if the bounded raw-data cache cannot retain them.
        self.try_recover_missing_sidecar_diff(hash, &data);
        self.remember_recent_block_data(hash, Arc::clone(&data), metadata);
        if self.pending_block_data.contains_key(&hash) {
            return false;
        }

        if self.pending_block_data.len() >= execution_bridge::MAX_PENDING_BLOCK_DATA {
            // An unnamed block makes room for a named one, never the other
            // way round.
            let evictable = || {
                self.pending_block_data
                    .keys()
                    .filter(|candidate| !protected_hashes.contains(*candidate))
            };
            let evict_key = evictable()
                .find(|candidate| self.unnamed.started_unnamed(candidate))
                .or_else(|| {
                    evictable()
                        .next()
                        .filter(|_| !self.unnamed.started_unnamed(&hash))
                })
                .copied();

            let Some(evict_key) = evict_key else {
                counter!("n42_pending_block_data_full_protected_drop_total").increment(1);
                warn!(
                    target: "n42::cl::orchestrator",
                    %hash,
                    protected = protected_hashes.len(),
                    "pending block data cache full with no evictable entry, dropping block data"
                );
                return false;
            };
            self.pending_block_data.remove(&evict_key);
        }

        self.pending_block_data.insert(hash, data);
        true
    }

    /// Forgets cached block data that an eager import task rejected, so the
    /// next copy of the block is taken and a fetch for it is not held back:
    /// the rejected bytes may be a forgery under an honest block's hash.
    fn drop_rejected_block_data(&mut self) {
        let rejected = std::mem::take(
            &mut *self
                .rejected_block_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if rejected.is_empty() {
            return;
        }
        counter!("n42_block_data_rejected_dropped_total").increment(rejected.len() as u64);
        if let Some(journal) = self.block_journal.as_ref() {
            for hash in &rejected {
                journal.unstage(hash);
            }
        }
        self.pending_block_data
            .retain(|hash, _| !rejected.contains(hash));
        self.recent_block_data
            .retain(|entry| !rejected.contains(&entry.block_hash));
    }

    /// Drops cached proposal data up to and including `view`, keeping blocks
    /// of later views. A leader that builds ahead delivers the next block
    /// before this member finalizes the current one; wiping the whole cache
    /// then throws that block away and the member has to wait for a second
    /// full copy before it can vote.
    fn prune_pending_block_data_through(&mut self, view: u64) {
        if self.pending_block_data.is_empty() {
            return;
        }
        let later: HashSet<B256> = self
            .recent_block_data
            .iter()
            .filter(|entry| entry.view > view)
            .map(|entry| entry.block_hash)
            .collect();
        self.pending_block_data
            .retain(|hash, _| later.contains(hash));
    }

    fn remember_recent_block_data(
        &mut self,
        hash: B256,
        data: SharedBlockData,
        metadata: Option<(u64, usize)>,
    ) {
        if self
            .recent_block_data
            .iter()
            .any(|entry| entry.block_hash == hash)
        {
            return;
        }
        let (view, payload_len) = match metadata {
            Some(metadata) => metadata,
            None => {
                let Ok(broadcast) = bincode::deserialize::<BlockDataBroadcast>(data.as_slice())
                else {
                    return;
                };
                if broadcast.block_hash != hash {
                    return;
                }
                (broadcast.view, broadcast.payload_json.len())
            }
        };
        if self.recent_block_data.len() >= execution_bridge::MAX_PENDING_BLOCK_DATA {
            let unnamed = self
                .recent_block_data
                .iter()
                .position(|entry| self.unnamed.started_unnamed(&entry.block_hash));
            match unnamed {
                Some(index) => drop(self.recent_block_data.remove(index)),
                None if self.unnamed.started_unnamed(&hash) => return,
                None => drop(self.recent_block_data.pop_front()),
            }
        }
        counter!(
            "n42_block_data_copy_avoided_bytes_total",
            "site" => "recent_cache"
        )
        .increment(data.len() as u64);
        self.stage_journal_block_data(hash, view, &data);
        self.recent_block_data.push_back(RecentBlockData {
            view,
            block_hash: hash,
            block_data: data,
            payload_len,
            execution_parent_hash: None,
            execution_block_number: None,
            execution_has_staking_target: None,
            execution_state_diff: None,
        });
    }

    fn record_validated_execution_metadata(
        &mut self,
        hash: B256,
        parent_hash: B256,
        block_number: u64,
        has_staking_target: bool,
        state_diff: Option<n42_execution::state_diff::StateDiff>,
    ) {
        if let Some(entry) = self
            .recent_block_data
            .iter_mut()
            .find(|entry| entry.block_hash == hash)
        {
            entry.execution_parent_hash = Some(parent_hash);
            entry.execution_block_number = Some(block_number);
            entry.execution_has_staking_target = Some(has_staking_target);
            // Eager validity is intentionally reported before the auxiliary
            // state-diff worker completes. A metadata refresh carrying `None`
            // must not erase a diff that won the channel race and arrived first.
            if state_diff.is_some() {
                entry.execution_state_diff = state_diff;
            }
        }
    }

    /// The execution parent and number of the block a serialized broadcast
    /// carries. Finding them decodes the whole payload, tens of milliseconds
    /// for a full block, and the consensus loop asks several times per
    /// block: the answer is remembered per broadcast.
    fn execution_parent_and_number(data: &[u8]) -> Option<(B256, u64)> {
        /// Identifies a broadcast by its length and the hash of its bytes,
        /// so two broadcasts naming the same block cannot share an answer.
        type Key = (usize, [u8; 32]);
        const REMEMBERED: usize = 256;
        static KNOWN: std::sync::Mutex<VecDeque<(Key, (B256, u64))>> =
            std::sync::Mutex::new(VecDeque::new());
        let key: Key = (data.len(), *blake3::hash(data).as_bytes());
        if let Ok(known) = KNOWN.lock()
            && let Some((_, found)) = known.iter().rev().find(|(candidate, _)| *candidate == key)
        {
            return Some(*found);
        }
        let broadcast = bincode::deserialize::<BlockDataBroadcast>(data).ok()?;
        let payload = decompress_payload(&broadcast.payload_json).ok()?;
        let execution = decode_execution_payload_owned(payload).ok()?;
        let found = (execution.block_hash() == broadcast.block_hash)
            .then(|| (execution.parent_hash(), execution.block_number()))?;
        if let Ok(mut known) = KNOWN.lock() {
            if known.len() == REMEMBERED {
                known.pop_front();
            }
            known.push_back((key, found));
        }
        Some(found)
    }

    fn execution_parent_and_number_from_payload(payload_json: &[u8]) -> Option<(B256, u64)> {
        let payload = decompress_payload(payload_json).ok()?;
        let execution = decode_execution_payload_owned(payload).ok()?;
        Some((execution.parent_hash(), execution.block_number()))
    }

    /// Returns the raw execution chain from the current validated head through
    /// `block_hash`. An empty result means the bounded proposal cache cannot
    /// prove a complete parent-linked lineage and callers must stay conservative.
    fn recent_execution_lineage(&self, block_hash: B256) -> Vec<RecentBlockData> {
        let mut current = block_hash;
        let mut reversed = Vec::new();
        let mut seen = HashSet::new();

        while current != self.head_block_hash
            && reversed.len() < execution_bridge::MAX_PENDING_BLOCK_DATA
        {
            if !seen.insert(current) {
                return Vec::new();
            }
            let Some(mut entry) = self
                .recent_block_data
                .iter()
                .find(|entry| entry.block_hash == current)
                .cloned()
            else {
                return Vec::new();
            };
            let (parent, block_number) =
                match (entry.execution_parent_hash, entry.execution_block_number) {
                    (Some(parent), Some(block_number)) => (parent, block_number),
                    _ => {
                        let Some(metadata) = Self::execution_parent_and_number(&entry.block_data)
                        else {
                            return Vec::new();
                        };
                        metadata
                    }
                };
            entry.execution_parent_hash = Some(parent);
            entry.execution_block_number = Some(block_number);
            reversed.push(entry);
            current = parent;
        }

        if current != self.head_block_hash {
            return Vec::new();
        }
        reversed.reverse();
        reversed
    }

    fn try_recover_missing_sidecar_diff(&mut self, hash: B256, data: &[u8]) {
        if self.jmt.is_none() && self.twig.is_none() {
            return;
        }
        let Some(view) = self
            .missing_sidecar_diffs
            .iter()
            .find_map(|(view, missing_hash)| (*missing_hash == hash).then_some(*view))
        else {
            return;
        };
        let Some(diff) = Self::extract_state_diff_for_state_tree(hash, data) else {
            return;
        };

        self.missing_sidecar_diffs.remove(&view);
        self.pending_sidecar_diffs.insert(view, (hash, diff));
        counter!("n42_sidecar_diff_gap_recovered_total").increment(1);
        info!(
            target: "n42::twig",
            view,
            %hash,
            "recovered missing committed sidecar diff from late block data"
        );
        if view <= self.execution_validated_head_view {
            self.enqueue_confirmed_sidecar_state_diffs(self.execution_validated_head_view);
        }
    }

    /// Drop a staged diff whose corresponding payload failed execution
    /// validation. Keeping peer-supplied bytes after a non-`Valid` result could
    /// let a later honest payload with the same declared hash flush the forged
    /// diff into QMDB/Twig.
    fn discard_unvalidated_sidecar_diff(&mut self, view: u64, hash: B256) {
        let matches = self
            .pending_sidecar_diffs
            .get(&view)
            .is_some_and(|(staged_hash, _)| *staged_hash == hash);
        let removed = matches && self.pending_sidecar_diffs.remove(&view).is_some();
        if removed {
            self.missing_sidecar_diffs.insert(view, hash);
            counter!("n42_sidecar_unvalidated_diffs_discarded_total").increment(1);
            warn!(
                target: "n42::twig",
                view,
                %hash,
                "discarded sidecar diff after payload failed execution validation"
            );
        }
    }

    fn leader_propose_warmup_delay() -> Duration {
        std::env::var("N42_STARTUP_DELAY_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_millis(DEFAULT_LEADER_PROPOSE_WARMUP_MS))
    }

    fn leader_quorum_recheck_delay() -> Duration {
        Duration::from_millis(LEADER_QUORUM_RETRY_MS)
    }

    fn connected_validator_peer_count(&self) -> usize {
        // Profile 1 without PeerId bindings: no transport id maps to a
        // validator, so every connected peer counts towards the leader's
        // "do not build into the void" check. Votes are still counted by
        // BLS signature in the engine.
        if self.unbound_validator_peers {
            return self.connected_peers.len();
        }
        let connected_peers: HashSet<_> = self.connected_peers.iter().copied().collect();
        self.network
            .all_validator_peers()
            .into_iter()
            .map(|(_, peer_id)| peer_id)
            .filter(|peer_id| connected_peers.contains(peer_id))
            .count()
    }

    fn quorum_peers_needed(&self) -> usize {
        // The leader contributes its own vote, so it needs n-f-1 connected
        // validator peers before building. This also makes f=0 multi-validator
        // sets wait for every other validator.
        self.engine.quorum_size().saturating_sub(1)
    }

    fn has_quorum_peers(&self) -> bool {
        self.connected_validator_peer_count() >= self.quorum_peers_needed()
    }

    fn pending_leader_build_mode_for_current_view(&self) -> Option<LeaderBuildWaitMode> {
        let current_view = self.engine.current_view();
        self.leader_build_waiting_view
            .and_then(|(view, mode)| (view == current_view).then_some(mode))
    }

    fn begin_leader_build_wait(&mut self, mode: LeaderBuildWaitMode, slot_timestamp: Option<u64>) {
        self.leader_build_waiting_view = Some((self.engine.current_view(), mode));
        self.next_slot_timestamp = slot_timestamp;
    }

    fn clear_leader_build_wait(&mut self) {
        self.leader_build_waiting_view = None;
        self.leader_build_not_before = None;
    }

    fn schedule_leader_build_recheck(&mut self, delay: Duration) {
        self.next_build_at = Some(Instant::now() + delay);
    }

    fn arm_leader_build_timer_as_direct_wait(&mut self, slot_timestamp: Option<u64>) {
        if self.pending_leader_build_mode_for_current_view().is_none() {
            self.begin_leader_build_wait(LeaderBuildWaitMode::Direct, slot_timestamp);
        } else if let Some(slot_timestamp) = slot_timestamp {
            self.next_slot_timestamp = Some(slot_timestamp);
        }
    }

    async fn evaluate_leader_build_wait(&mut self, slot_timestamp: Option<u64>) {
        let Some(mode) = self.pending_leader_build_mode_for_current_view() else {
            return;
        };

        if !self.engine.is_current_leader() {
            self.clear_leader_build_wait();
            return;
        }

        let current_view = self.engine.current_view();
        if let Some((floor_view, not_before)) = self.leader_build_not_before {
            if floor_view != current_view {
                self.leader_build_not_before = None;
            } else if let Some(remaining) = not_before.checked_duration_since(Instant::now()) {
                debug!(
                    target: "n42::cl::orchestrator",
                    view = current_view,
                    remaining_ms = remaining.as_millis() as u64,
                    "leader build waiting for warmup floor"
                );
                self.schedule_leader_build_recheck(remaining);
                return;
            } else {
                self.leader_build_not_before = None;
            }
        }

        if let Some(slot_timestamp) = slot_timestamp {
            self.next_slot_timestamp = Some(slot_timestamp);
        }

        let connected_validator_peers = self.connected_validator_peer_count();
        let needed_quorum_peers = self.quorum_peers_needed();
        let has_quorum_peers = self.has_quorum_peers();
        debug_assert_eq!(
            has_quorum_peers,
            connected_validator_peers >= needed_quorum_peers
        );
        if !has_quorum_peers {
            debug!(
                target: "n42::cl::orchestrator",
                view = self.engine.current_view(),
                ?mode,
                connected_validator_peers,
                needed_quorum_peers,
                "leader build waiting for validator peer quorum"
            );
            self.schedule_leader_build_recheck(Self::leader_quorum_recheck_delay());
            return;
        }

        info!(
            target: "n42::cl::orchestrator",
            view = self.engine.current_view(),
            ?mode,
            connected_validator_peers,
            needed_quorum_peers,
            "validator peer quorum reached for leader build"
        );

        self.clear_leader_build_wait();
        match mode {
            LeaderBuildWaitMode::Direct => {
                let slot_timestamp = self.next_slot_timestamp.take();
                self.do_trigger_payload_build(slot_timestamp).await;
            }
            LeaderBuildWaitMode::Scheduled => {
                self.schedule_payload_build().await;
            }
        }
    }

    /// Accepts a resolved payload only under the LockedQC parent/view captured
    /// when its build began. A view change must never wrap an old child of B in
    /// a new Proposal justified by LockedQC(A).
    ///
    /// Returns whether the engine signed the Proposal for this block; the
    /// build task's publish permit carries the same answer. A payload held
    /// for a later view gets its answer when the view starts.
    fn handle_payload_build_ready(&mut self, ready: PayloadBuildReady) -> bool {
        let Some(accepted) = self.propose_built_payload(ready) else {
            return false;
        };
        self.publish_gate.decide(ready.block_hash, accepted);
        if !accepted {
            counter!("n42_leader_block_publish_refused_total").increment(1);
            warn!(target: "n42::cl::orchestrator", hash = %ready.block_hash,
                view = ready.context.view,
                "the engine did not sign a Proposal for this block; it is not published");
        }
        accepted
    }

    /// Seal permit: the build task of `ready` may seal its Profile-1 header
    /// only while it is the current view's build on the LockedQC parent, the
    /// view change is persisted, and the engine grants the seal: it may
    /// still propose in the view (the `BlockReady` rules), the view is
    /// reserved durably, and no other block was sealed in the view by this
    /// process ([`ConsensusEngine::grant_seal`]).
    fn handle_seal_check(&mut self, ready: PayloadBuildReady) -> bool {
        let view = ready.context.view;
        let refusal = if self.required_payload_build_context() != Some(ready.context) {
            Some("not the current view's build on the LockedQC parent".to_string())
        } else if self.refuse_unpersisted_production(view) {
            Some("the view change is not persisted (AM38/E15)".to_string())
        } else if let Err(refusal) = self.engine.grant_seal(view, ready.block_hash) {
            Some(refusal.to_string())
        } else {
            None
        };
        if let Some(reason) = refusal.as_ref() {
            counter!("n42_leader_seal_refused_total").increment(1);
            warn!(target: "n42::cl::orchestrator", view, original_hash = %ready.block_hash,
                %reason, "not sealing the built block");
        }
        let granted = refusal.is_none();
        if !self.publish_gate.decide(ready.block_hash, granted) && granted {
            // The task stopped waiting: nobody holds the permit.
            self.engine.abort_seal(view, ready.block_hash);
            return false;
        }
        granted
    }

    /// The seal permit holder's report: sealed (the view's mark is final)
    /// or ended without a seal (the mark is released, so a retry in the view
    /// once the parent is executed may seal). Only the holder sends it, once.
    fn handle_seal_report(&mut self, ready: PayloadBuildReady) {
        let view = ready.context.view;
        if ready.kind == ReadyKind::SealConfirmed {
            self.engine.confirm_seal(view, ready.block_hash);
        } else if self.engine.abort_seal(view, ready.block_hash) {
            counter!("n42_leader_seal_released_total").increment(1);
            debug!(target: "n42::cl::orchestrator", view, original_hash = %ready.block_hash,
                "seal permit released unused; the view may seal a retry");
        }
    }

    /// [`Self::handle_payload_build_ready`] without the permit: `None` when
    /// the payload is held for a later view, else whether it was proposed.
    fn propose_built_payload(&mut self, ready: PayloadBuildReady) -> Option<bool> {
        if let Some(build) = self.ahead.output_build_mut(ready.context) {
            build.produced = true;
        }
        let current_context = self.required_payload_build_context();
        let owns_guard = self.building_on_parent == Some(ready.context);
        if owns_guard {
            self.building_on_parent = None;
        }
        self.ahead.end_building(ready.context);
        self.ahead.end_emitting(ready.context);

        // Built ahead for a later view: consensus takes it when that view
        // starts, if the LockedQC then names the block it was built on.
        let current_view = self.engine.current_view();
        let depth = execution_bridge::build_ahead_depth();
        if execution_bridge::build_on_seal_enabled()
            && ready.context.view > current_view
            && ready.context.view <= current_view + depth
        {
            debug!(target: "n42::cl::orchestrator", built_view = ready.context.view,
                block_hash = %ready.block_hash, "holding a payload built ahead of its view");
            let replaced: Vec<B256> = self
                .ahead
                .ready
                .iter()
                .filter(|held| {
                    held.context.view == ready.context.view && held.block_hash != ready.block_hash
                })
                .map(|held| held.block_hash)
                .collect();
            self.refuse_held_payloads(replaced);
            self.ahead.hold_payload(ready);
            return None;
        }

        if current_context != Some(ready.context) {
            warn!(
                target: "n42::cl::orchestrator",
                built_view = ready.context.view,
                built_parent = %ready.context.parent_hash,
                current_view = self.engine.current_view(),
                required_parent = ?current_context.map(|context| context.parent_hash),
                block_hash = %ready.block_hash,
                "discarding payload resolved for stale view or non-LockedQC parent"
            );
            counter!("n42_stale_payload_builds_total").increment(1);
            // Two blocks ahead: what was built on this block is not
            // proposed either.
            if depth > 1 && ready.context.view == current_view {
                self.drop_ahead_block(ready.block_hash);
            }
            if owns_guard {
                self.build_triggered_at = None;
            }
            if self.building_on_parent.is_none() {
                self.schedule_build_retry();
            }
            return Some(false);
        }

        // AM38 item 9 / E15: the last gate before sealing the payload into a
        // signed Proposal. A view whose view change was not persisted gets
        // no proposal from this node; it is left by timeout.
        if self.refuse_unpersisted_production(ready.context.view) {
            if owns_guard {
                self.build_triggered_at = None;
            }
            return Some(false);
        }

        let now = Instant::now();
        let timing = PipelineTiming {
            created: self.build_triggered_at.take().unwrap_or(now),
            is_leader: true,
            build_complete: Some(now),
            import_complete: None,
            committed: None,
        };
        self.record_pipeline_timing(ready.block_hash, timing);

        info!(target: "n42::cl::orchestrator", hash = %ready.block_hash,
            view = ready.context.view, parent = %ready.context.parent_hash,
            "payload built on LockedQC parent, feeding BlockReady to consensus");
        if let Err(error) = self
            .engine
            .process_event(n42_consensus::ConsensusEvent::BlockReady(
                ready.block_hash,
                None,
            ))
        {
            // A Proposal may have been signed and emitted before the error
            // (e.g. in the prepare-QC step): the permit follows what the
            // engine signed, so that proposal does not go out bodiless.
            error!(target: "n42::cl::orchestrator", %error, "error processing BlockReady event");
        }
        Some(self.engine.proposed_block(ready.context.view) == Some(ready.block_hash))
    }

    /// Refuses the publish permit of held payloads that will not be
    /// proposed, so their build tasks stop waiting at once.
    pub(super) fn refuse_held_payloads(&self, blocks: impl IntoIterator<Item = B256>) {
        for block in blocks {
            self.publish_gate.decide(block, false);
        }
    }

    /// Starts the build of the next view's block on an own block the
    /// execution layer has just accepted, when this validator also leads the
    /// next view. Only the build starts early: the block is proposed in its
    /// own view, justified by the QC of its parent, like any other.
    async fn build_ahead_on(&mut self, ready: PayloadBuildReady) {
        if !execution_bridge::build_on_seal_enabled() {
            return;
        }
        let depth = execution_bridge::build_ahead_depth();
        let current_view = self.engine.current_view();
        let (emitting, tip) = own_block_guards(&ready, current_view);
        if let Some(emitting) = emitting {
            self.ahead.start_emitting(emitting);
        }
        if let Some((tip, parent)) = tip {
            self.ahead
                .record_tip(
                    tip,
                    parent,
                    ahead::tip_capacity(depth, execution_bridge::finalize_on_tip_chain()),
                );
        }
        let leads_next = self.engine.is_leader_for_view(ready.context.view.saturating_add(1));
        let child = PayloadBuildContext {
            view: ready.context.view.saturating_add(1),
            parent_hash: ready.block_hash,
        };
        let on_output = self.ahead.output_build(child).is_some();
        let covered = self.ahead.child_covered(child)
            || self.building_on_parent == Some(child)
            || self.engine.last_voted_view() >= child.view;
        let child_covered = if depth > 1 {
            covered
        } else {
            ready.kind == ReadyKind::OwnBlockValidated && on_output
        };
        let step = ahead_step(
            &ready,
            current_view,
            depth,
            leads_next,
            execution_bridge::build_on_output_enabled(),
            child_covered,
        );
        if depth == 1 && covered && matches!(step, AheadStep::Build(_)) {
            // One block ahead keeps its former rule; this records how often
            // it builds a child that already has a build.
            counter!("n42_build_ahead_covered_child_builds_total").increment(1);
            debug!(target: "n42::cl::orchestrator", view = child.view, parent = %child.parent_hash,
                "building a child that already has a build");
        }
        match step {
            AheadStep::Hold if ready.kind == ReadyKind::OwnBlockSealed => {
                self.ahead.sealed.push(ready);
            }
            AheadStep::Hold => self.ahead.validated.push(ready),
            AheadStep::Skip => {}
            AheadStep::BuildOnOutput(child) => {
                if child.view > current_view + 1 {
                    counter!("n42_build_ahead_two_views_total").increment(1);
                }
                self.build_on_output(child).await;
            }
            AheadStep::AnnounceHead => {
                if let Some(build) = self.ahead.output_build_mut(child) {
                    build.validated = Some(ready);
                }
                self.announce_own_head(ready.block_hash).await;
            }
            AheadStep::Build(child) => {
                counter!("n42_build_ahead_started_total").increment(1);
                self.do_trigger_payload_build_on(Some(child), None).await;
            }
        }
    }

    /// The parent's validation to build from when the build on its output
    /// that `completed` ends without a payload; ends that build's record.
    pub(super) fn take_failed_output_build(
        &mut self,
        completed: PayloadBuildContext,
    ) -> Option<PayloadBuildReady> {
        let build = self.ahead.take_output_build(completed)?;
        if build.produced {
            return None;
        }
        counter!("n42_build_on_output_fallback_total").increment(1);
        warn!(target: "n42::cl::orchestrator", view = completed.view,
            parent = %completed.parent_hash,
            "the build on the sealed block produced no payload; building on the validated block");
        build.validated
    }

    /// Forgets an own block that will not be proposed and every block
    /// built ahead on it.
    fn drop_ahead_block(&mut self, block: B256) {
        let held_before: Vec<B256> = self.ahead.ready.iter().map(|held| held.block_hash).collect();
        let dropped = self.ahead.drop_block(block);
        let gone: Vec<B256> = held_before
            .into_iter()
            .filter(|hash| !self.ahead.ready.iter().any(|held| held.block_hash == *hash))
            .collect();
        self.refuse_held_payloads(gone);
        if dropped > 0 {
            counter!("n42_build_ahead_discarded_total").increment(dropped as u64);
            debug!(target: "n42::cl::orchestrator", %block, dropped,
                "dropping what was built ahead on a block that is not proposed");
        }
    }

    /// On entering `new_view` as leader: hands consensus the payload built
    /// ahead for it, if it still fits, and starts the builds now within
    /// reach. Returns whether a proposal was released, so the caller starts
    /// no other build.
    pub(super) async fn take_ahead_build(&mut self, new_view: u64) -> bool {
        let depth = execution_bridge::build_ahead_depth();
        let release = self
            .ahead
            .take_release(new_view, self.required_payload_build_context());
        for ready in release.discarded {
            // Its build task waits for a publish permit: none comes.
            self.publish_gate.decide(ready.block_hash, false);
            counter!("n42_build_ahead_discarded_total").increment(1);
            debug!(target: "n42::cl::orchestrator", new_view, built_view = ready.context.view,
                block_hash = %ready.block_hash, "payload built ahead no longer fits the view");
            if depth > 1 {
                self.drop_ahead_block(ready.block_hash);
            }
        }
        let released = match release.released {
            Some(ready) => {
                counter!("n42_build_ahead_used_total").increment(1);
                self.handle_payload_build_ready(ready)
            }
            None => false,
        };
        for held in self.ahead.take_reachable(new_view, depth) {
            self.build_ahead_on(held).await;
        }
        released
    }

    /// The head to announce when `committed` is finalized: the newest
    /// uncommitted own block on `committed`'s chain that the execution layer
    /// has accepted, so it is not moved off the blocks under construction.
    pub(super) fn finalize_head_for(&self, committed: B256) -> B256 {
        self.ahead.head_for(committed)
    }

    /// Clears only the guard owned by the task that completed. An older
    /// resolve task may finish after a new-view build has already started.
    fn handle_payload_build_complete(&mut self, completed: PayloadBuildContext) -> bool {
        self.ahead.end_building(completed);
        self.ahead.end_emitting(completed);
        if self.building_on_parent != Some(completed) {
            debug!(target: "n42::cl::orchestrator", ?completed,
                active = ?self.building_on_parent,
                "ignoring stale payload-build completion");
            return false;
        }

        debug!(target: "n42::cl::orchestrator", ?completed,
            "build task completed, clearing its building_on_parent guard");
        self.building_on_parent = None;
        self.build_triggered_at = None;
        true
    }

    fn drain_leader_payload_rx(&mut self, protected_hashes: &[B256]) {
        while let Ok((hash, data)) = self.leader_payload_rx.try_recv() {
            let decoded = bincode::deserialize::<BlockDataBroadcast>(&data).ok();
            if let Some(broadcast) = decoded.as_ref() {
                self.cache_pending_block_data_with_metadata(
                    hash,
                    Arc::clone(&data),
                    protected_hashes,
                    broadcast.view,
                    broadcast.payload_json.len(),
                );
            } else {
                self.cache_pending_block_data(hash, Arc::clone(&data), protected_hashes);
            }
            let execution_lineage = self
                .recent_execution_lineage(hash)
                .into_iter()
                .map(|entry| SyncPayload {
                    view: entry.view,
                    block_hash: entry.block_hash,
                    block_data: entry.block_data.as_ref().clone(),
                })
                .collect::<Vec<_>>();
            if let Some(broadcast) = decoded {
                if broadcast.timestamp > 0 {
                    self.last_committed_timestamp =
                        self.last_committed_timestamp.max(broadcast.timestamp);
                }
                if let Some(block) = self
                    .committed_blocks
                    .iter_mut()
                    .rev()
                    .find(|block| block.block_hash == hash)
                {
                    if block.block_data.is_none() {
                        block.payload_len = broadcast.payload_json.len();
                        block.block_data = Some(Arc::clone(&data));
                        debug!(
                            target: "n42::cl::consensus_loop",
                            %hash,
                            "linked committed block to shared envelope while draining leader feedback"
                        );
                    }
                    if block.execution_lineage.is_empty() && execution_lineage.len() > 1 {
                        block.execution_lineage = execution_lineage;
                    }
                }
            }
        }
    }

    fn diag_leader_index_for_view(&self, view: u64) -> u32 {
        if view == self.engine.current_view() {
            return self.engine.current_leader_index();
        }
        let validator_count = self.engine.validator_count().max(1) as u64;
        n42_consensus::leader_index(
            view,
            validator_count,
            self.engine.leader_schedule().tenure,
        )
    }

    fn timeout_diag_entry(&mut self, view: u64) -> &mut TimeoutViewDiag {
        const MAX_TIMEOUT_DIAG_VIEWS: usize = 256;
        while self.timeout_view_diags.len() >= MAX_TIMEOUT_DIAG_VIEWS {
            let Some(oldest) = self.timeout_view_diags.keys().next().copied() else {
                break;
            };
            self.timeout_view_diags.remove(&oldest);
        }
        self.timeout_view_diags.entry(view).or_default()
    }

    fn record_timeout_diag_build_start(
        &mut self,
        view: u64,
        parent: B256,
        pool_pending: usize,
        pool_queued: usize,
        build_start: Instant,
    ) {
        let leader_idx = self.diag_leader_index_for_view(view);
        let my_index = self.engine.my_index();
        let prev_view = view.saturating_sub(1);
        let prev_timeout_to_build_start_ms = self
            .timeout_view_diags
            .get(&prev_view)
            .and_then(|diag| diag.timeout_at)
            .map(|timeout_at| {
                build_start
                    .saturating_duration_since(timeout_at)
                    .as_millis() as u64
            });
        let prev_view_had_timeout = prev_timeout_to_build_start_ms.is_some();

        let diag = self.timeout_diag_entry(view);
        diag.build_start = Some(build_start);
        diag.build_pool_pending = pool_pending;
        diag.build_pool_queued = pool_queued;

        info!(
            target: "n42::cl::timeout_diag",
            view,
            leader_idx,
            my_index,
            %parent,
            pool_pending,
            pool_queued,
            prev_view,
            prev_view_had_timeout,
            prev_timeout_to_build_start_ms = prev_timeout_to_build_start_ms.unwrap_or(0),
            "N42_TIMEOUT_VIEW: leader_build_start"
        );
    }

    fn record_timeout_diag_block_data_received(
        &mut self,
        view: u64,
        hash: B256,
        bytes: usize,
        leader_ready_unix_ms: u64,
        duplicate: bool,
    ) {
        let now = Instant::now();
        let current_view = self.engine.current_view();
        let leader_idx = self.diag_leader_index_for_view(view);
        let my_index = self.engine.my_index();
        let since_leader_ready_ms = elapsed_since_unix_ms(leader_ready_unix_ms).unwrap_or(0);

        let diag = self.timeout_diag_entry(view);
        diag.block_data_received_count = diag.block_data_received_count.saturating_add(1);
        if diag.first_block_data_received.is_none() {
            diag.first_block_data_received = Some(now);
        }
        let received_after_timeout_ms = diag
            .timeout_at
            .map(|timeout_at| now.saturating_duration_since(timeout_at).as_millis() as u64);
        let timeout_seen = received_after_timeout_ms.is_some();

        info!(
            target: "n42::cl::timeout_diag",
            view,
            current_view,
            leader_idx,
            my_index,
            %hash,
            bytes,
            duplicate,
            block_data_received_count = diag.block_data_received_count,
            has_leader_ready_ts = leader_ready_unix_ms > 0,
            since_leader_ready_ms,
            timeout_seen,
            received_after_timeout_ms = received_after_timeout_ms.unwrap_or(0),
            "N42_TIMEOUT_VIEW: block_data_received"
        );
    }

    fn record_timeout_diag_timeout_triggered(&mut self, view: u64) {
        let now = Instant::now();
        let pool_depth = self.pool_depth_snapshot();
        let leader_idx = self.engine.current_leader_index();
        let my_index = self.engine.my_index();
        let elapsed_since_last_commit_ms = self
            .last_commit_instant
            .map(|last_commit| now.saturating_duration_since(last_commit).as_millis() as u64);
        let view_elapsed_ms = self
            .view_started_at
            .map(|started| started.elapsed().as_millis() as u64);

        let building_on_parent = self.building_on_parent;
        let next_build_scheduled = self.next_build_at.is_some();
        let speculative_build_hash = self.speculative_build_hash;
        let bg_import_in_flight = self.bg_import_in_flight;
        let bg_import_queue_len = self.bg_import_queue.len();
        let pending_block_data_len = self.pending_block_data.len();
        let pending_executions_len = self.pending_executions.len();
        let phase = format!("{:?}", self.engine.current_phase());
        let is_leader = self.engine.is_current_leader();
        let last_commit_view = self.last_commit_view.unwrap_or_default();
        let last_commit_hash = self.last_commit_hash;

        let diag = self.timeout_diag_entry(view);
        let build_started = diag.build_start.is_some();
        let build_start_age_ms = diag
            .build_start
            .map(|build_start| now.saturating_duration_since(build_start).as_millis() as u64);
        let block_data_received_count = diag.block_data_received_count;
        let block_data_before_timeout = diag.first_block_data_received.is_some();
        diag.timeout_at.get_or_insert(now);
        diag.timeout_pool_pending = pool_depth.pending;
        diag.timeout_pool_queued = pool_depth.queued;

        info!(
            target: "n42::cl::timeout_diag",
            view,
            leader_idx,
            my_index,
            is_leader,
            phase = %phase,
            pool_pending = pool_depth.pending,
            pool_queued = pool_depth.queued,
            last_commit_view,
            last_commit_hash = ?last_commit_hash,
            elapsed_since_last_commit_ms = elapsed_since_last_commit_ms.unwrap_or(0),
            has_last_commit = elapsed_since_last_commit_ms.is_some(),
            view_elapsed_ms = view_elapsed_ms.unwrap_or(0),
            has_view_start = view_elapsed_ms.is_some(),
            build_started,
            build_start_age_ms = build_start_age_ms.unwrap_or(0),
            block_data_received_count,
            block_data_before_timeout,
            pending_block_data_len,
            pending_executions_len,
            building_on_parent = ?building_on_parent,
            next_build_scheduled,
            speculative_build_hash = ?speculative_build_hash,
            bg_import_in_flight,
            bg_import_queue_len,
            "N42_TIMEOUT_VIEW: timeout_triggered"
        );
    }

    fn record_timeout_diag_view_changed(&mut self, new_view: u64) {
        let now = Instant::now();
        // The timed-out view whose TC leads to `new_view`: the view before
        // it, or an earlier view of the window under rotate-on-timeout.
        let schedule = self.engine.leader_schedule();
        let epoch_length = self.engine.epoch_manager().epoch_length();
        let Some((&timed_out_view, diag)) = self
            .timeout_view_diags
            .range(..new_view)
            .rev()
            .find(|(view, _)| schedule.view_after_tc(**view, epoch_length) == new_view)
        else {
            return;
        };
        let Some(timeout_at) = diag.timeout_at else {
            return;
        };
        let pool_depth = self.pool_depth_snapshot();
        let timeout_to_view_change_ms =
            now.saturating_duration_since(timeout_at).as_millis() as u64;
        let prev_leader_idx = self.diag_leader_index_for_view(timed_out_view);
        let next_leader_idx = self.diag_leader_index_for_view(new_view);

        info!(
            target: "n42::cl::timeout_diag",
            timed_out_view,
            new_view,
            prev_leader_idx,
            next_leader_idx,
            my_index = self.engine.my_index(),
            timeout_to_view_change_ms,
            timeout_pool_pending = diag.timeout_pool_pending,
            timeout_pool_queued = diag.timeout_pool_queued,
            pool_pending = pool_depth.pending,
            pool_queued = pool_depth.queued,
            build_started = diag.build_start.is_some(),
            block_data_received_count = diag.block_data_received_count,
            "N42_TIMEOUT_VIEW: view_change_after_timeout"
        );
    }

    pub fn new(
        engine: ConsensusEngine,
        network: Arc<dyn ConsensusNetwork>,
        net_event_rx: mpsc::Receiver<NetworkEvent>,
        output_rx: mpsc::Receiver<EngineOutput>,
    ) -> Self {
        // AM42 item 1: an engine restored from a stored view announces itself.
        let am42 = rejoin::Am42Tracker {
            start_entry_pending: engine.proposal_floor() > 0,
            ..Default::default()
        };
        // Tests use this constructor; create a dummy consensus channel.
        let (block_ready_tx, block_ready_rx) = mpsc::channel(256);
        let (leader_payload_tx, leader_payload_rx) = mpsc::channel(64);
        let (import_done_tx, import_done_rx) = mpsc::channel(256);
        let (finalize_done_tx, finalize_done_rx) = mpsc::channel(256);
        let (eager_import_done_tx, eager_import_done_rx) = mpsc::channel(256);
        let (deferred_check_tx, deferred_check_rx) = mpsc::channel(256);
        let (commit_execution_timeout_tx, commit_execution_timeout_rx) = mpsc::channel(256);
        let (state_diff_ready_tx, state_diff_ready_rx) = mpsc::channel(256);
        let (build_complete_tx, build_complete_rx) = mpsc::channel(256);
        Self {
            engine,
            h2_v4_identity: None,
            profile1: None,
            fcu_tags: None,
            committed_head: None,
            halt: None,
            committed_heights: Default::default(),
            h2_v4_block_views: BTreeMap::new(),
            h2_v4_parent_view_limits: HashMap::new(),
            h2_v4_block_view_order: VecDeque::new(),
            h2_v4_block_numbers: BTreeMap::new(),
            h2_v4_unbound_blocks: unbound_bodies::UnboundBodies::default(),
            h2_v4_catchup_blocks: BTreeMap::new(),
            h2_v4_catchup_buffer_blocks: h2_v4_catchup_buffer_blocks(),
            h2_v4_last_pruned_head_block_number: None,
            h2_v4_catchup_active: false,
            persisted_canonical_suffix: HashMap::new(),
            replayed_side_blocks: HashMap::new(),
            am42,
            range_catchup: crate::range_catchup::RangeCatchup::new(
                crate::range_catchup::RangeCatchupConfig::default(),
                range_sync::range_anchor_mode(),
            ),
            range_decoded: range_sync::RangeDecodeLane::new(),
            cp1_anchor_qc: None,
            cp1_anchor_attempts: 0,
            cp1_next_block: None,
            cp1_next_block_cleanup: None,
            catchup_timings: Default::default(),
            range_pipeline_depth: range_import::range_pipeline_depth_from_env(),
            range_sender_ahead: range_import::range_sender_ahead_from_env(),
            h2_v4_fetch_failed_peers: BTreeMap::new(),
            h2_v4_wrong_body_at: HashMap::new(),
            h2_v4_fetch_warned_at: HashMap::new(),
            committed_head_gap: None,
            h2_v4_fetch_requested_at: HashMap::new(),
            h2_v4_fetch_backoff: crate::fetch_backoff::FetchBackoff::default(),
            gov5_execution_pull_rounds: 0,
            gov5_execution_pull_last_at: None,
            gov5_ancestry_stall_probe: None,
            gov5_standing_walk: None,
            start_head_asked: (0, None),
            h2_v4_fetch_fulfilled_at: HashMap::new(),
            h2_v4_unlifted_fetches: (HashSet::new(), None),
            network,
            consensus_event_rx: None,
            consensus_backlog: VecDeque::new(),
            engine_marks: Arc::default(),
            arrivals: Default::default(),
            held_commit_retry_at: None,
            committed_head_recheck_at: None,
            committed_head_checked_at: None,
            committed_head_held_seen: 0,
            late_commit_views: BTreeSet::new(),
            commit_asked: HashMap::new(),
            net_event_rx,
            output_rx,
            el: None,
            consensus_state: None,
            head_block_hash: B256::ZERO,
            head_block_number: 0,
            execution_validated_head_view: 0,
            eager_execution_validated: VecDeque::new(),
            pending_sidecar_diffs: BTreeMap::new(),
            execution_validated_sidecar_hashes: BTreeMap::new(),
            missing_sidecar_diffs: BTreeMap::new(),
            sidecar_apply_queue: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            sidecar_apply_worker_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_sidecar_applied_view: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_commit_qc: None,
            prev_randao_cache: B256::ZERO,
            block_ready_tx,
            block_ready_rx,
            publish_gate: Arc::default(),
            fee_recipient: Address::ZERO,
            slot_time: Duration::ZERO,
            next_build_at: None,
            next_slot_timestamp: None,
            consecutive_empty_skips: 0,
            pending_block_data: BTreeMap::new(),
            recent_block_data: VecDeque::new(),
            pending_executions: HashSet::new(),
            pending_finalization: None,
            async_commit_states: BTreeMap::new(),
            long_wait_told: None,
            h2_v4_catchup_finalized: HashSet::new(),
            h2_v4_catchup_finalized_order: VecDeque::new(),
            syncing_blocks: VecDeque::new(),
            bad_blocks: bad_block_cache::BadBlockCache::default(),
            tx_import_tx: None,
            tx_broadcast_rx: None,
            committed_blocks: VecDeque::new(),
            connected_peers: HashSet::new(),
            view_report: None,
            view_cert: None,
            consensus_msg: consensus_msg::ConsensusMsgNode::default(),
            held_qc_domains: Vec::new(),
            leader_build_waiting_view: None,
            leader_build_not_before: None,
            sync_in_flight: false,
            sync_started_at: None,
            sync_request_range: None,
            sync_requested_peers: HashSet::new(),
            state_file: None,
            persisted_view: std::sync::atomic::AtomicU64::new(0),
            unpersisted_view: std::sync::atomic::AtomicU64::new(0),
            validator_set_for_sync: None,
            epoch_sync_staged_view: None,
            mobile_packet_tx: None,
            leader_payload_rx,
            leader_payload_tx,
            import_done_rx,
            import_done_tx,
            finalize_done_rx,
            finalize_done_tx,
            finalized_view_mark: Default::default(),
            blob_store: None,
            exec_output_cache: None,
            bg_import_in_flight: false,
            bg_import_hashes: HashSet::new(),
            bg_import_queue: VecDeque::new(),
            eager_import_done_tx,
            eager_import_done_rx,
            deferred_check_tx,
            deferred_check_rx,
            deferred_check_retries: VecDeque::new(),
            deferred_check_inputs: VecDeque::new(),
            deferred_check_ledger: VecDeque::new(),
            commit_execution_timeout_tx,
            commit_execution_timeout_rx,
            state_diff_ready_tx,
            state_diff_ready_rx,
            speculative_build_hash: None,
            ahead: ahead::AheadState::default(),
            building_on_parent: None,
            build_triggered_at: None,
            build_complete_tx,
            build_complete_rx,
            staking_sink: None,
            pending_staking_scans: BTreeMap::new(),
            withdrawal_source: None,
            committed_block_count: 0,
            last_committed_timestamp: 0,
            view_started_at: None,
            epoch_schedule: None,
            tx_forward_buffer: Vec::new(),
            tx_forward_missing_leader_warned_view: None,
            pending_vote_resend: None,
            recent_h2_broadcasts: std::sync::Mutex::new(HashMap::new()),
            leader_disabled: false,
            follower: false,
            committee_pool: None,
            pipeline_timings: HashMap::new(),
            last_commit_instant: None,
            last_commit_view: None,
            last_commit_hash: None,
            timeout_view_diags: BTreeMap::new(),
            commit_to_build_recorded_parent: None,
            eager_import_block_guard: Arc::default(),
            eager_imports_in_flight: Arc::default(),
            unnamed: Default::default(),
            early: Default::default(),
            rejected_block_data: Arc::default(),
            block_journal: None,
            fast_propose: std::env::var("N42_FAST_PROPOSE")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
                > 0,
            async_finalize_fcu: Self::async_finalize_fcu_enabled(),
            defer_state_root: false,
            jmt: None,
            twig: None,
            zk_scheduler: None,
            allow_deterministic_validator_peers: true,
            unbound_validator_peers: false,
            admin_rx: None,
            evidence_store: None,
            view_jump_throttle: view_jump_throttle::ViewJumpThrottle::default(),
            epoch_stage_failure_warned: None,
        }
    }

    pub(super) async fn enqueue_mobile_packet(
        &self,
        block_hash: B256,
        view: u64,
        reason: &'static str,
    ) {
        if !Self::mobile_packet_generation_enabled() {
            return;
        }
        let Some(tx) = self.mobile_packet_tx.as_ref().cloned() else {
            return;
        };

        match tx.try_send((block_hash, view)) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                warn!(
                    target: "n42::cl::mobile",
                    %block_hash,
                    view,
                    reason,
                    "mobile packet channel closed"
                );
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(packet)) => {
                warn!(
                    target: "n42::cl::mobile",
                    %block_hash,
                    view,
                    reason,
                    "mobile packet channel full, waiting to enqueue"
                );
                if let Err(error) = tx.send(packet).await {
                    warn!(
                        target: "n42::cl::mobile",
                        %block_hash,
                        view,
                        reason,
                        error = %error,
                        "mobile packet enqueue failed after backpressure wait"
                    );
                }
            }
        }
    }

    pub(super) async fn enqueue_tx_import(&self, data: Vec<u8>, reason: &'static str) {
        self.enqueue_tx_import_batch(vec![data], reason).await;
    }

    pub(super) async fn enqueue_tx_import_batch(&self, batch: TxImportBatch, reason: &'static str) {
        let Some(tx) = self.tx_import_tx.as_ref().cloned() else {
            return;
        };

        if batch.is_empty() {
            return;
        }

        match tx.try_send(batch) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                warn!(target: "n42::cl::tx", reason, "tx import channel closed");
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_batch)) => {
                // Drop the batch instead of blocking the consensus loop.
                // Under high load, waiting for the TX import channel to drain
                // causes event starvation and invalid-ancestor cascades.
                warn!(
                    target: "n42::cl::tx",
                    reason,
                    "tx import channel full, dropping batch to avoid blocking consensus loop"
                );
                counter!("n42_tx_import_drops_total").increment(1);
            }
        }
    }

    pub(super) fn pool_depth_snapshot(&self) -> PoolDepthSnapshot {
        self.consensus_state
            .as_ref()
            .map(|state| state.load_pool_depth())
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_execution_layer(
        engine: ConsensusEngine,
        network: Arc<dyn ConsensusNetwork>,
        consensus_event_rx: mpsc::Receiver<NetworkEvent>,
        net_event_rx: mpsc::Receiver<NetworkEvent>,
        output_rx: mpsc::Receiver<EngineOutput>,
        el: Arc<dyn ExecutionLayer>,
        consensus_state: Arc<SharedConsensusState>,
        head_block_hash: B256,
        head_block_number: u64,
        fee_recipient: Address,
    ) -> Self {
        // AM42 item 1: an engine restored from a stored view announces itself.
        let am42 = rejoin::Am42Tracker {
            start_entry_pending: engine.proposal_floor() > 0,
            ..Default::default()
        };
        let (block_ready_tx, block_ready_rx) = mpsc::channel(256);
        let (leader_payload_tx, leader_payload_rx) = mpsc::channel(64);
        let (import_done_tx, import_done_rx) = mpsc::channel(256);
        let (finalize_done_tx, finalize_done_rx) = mpsc::channel(256);
        let (eager_import_done_tx, eager_import_done_rx) = mpsc::channel(256);
        let (deferred_check_tx, deferred_check_rx) = mpsc::channel(256);
        let (commit_execution_timeout_tx, commit_execution_timeout_rx) = mpsc::channel(256);
        let (state_diff_ready_tx, state_diff_ready_rx) = mpsc::channel(256);
        let (build_complete_tx, build_complete_rx) = mpsc::channel(256);

        // Profile 1 (A16/A17): the genesis owns the slot; the environment
        // variable is refused at startup.
        let slot_time_ms: u64 = match n42_chainspec::profile1::profile1_config() {
            Some(config) => config.block_interval_ms,
            None => std::env::var("N42_BLOCK_INTERVAL_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
        };
        let slot_time = Duration::from_millis(slot_time_ms);

        let fast_propose = std::env::var("N42_FAST_PROPOSE")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
            > 0;
        let async_finalize_fcu = Self::async_finalize_fcu_enabled();
        let h2_v4_catchup_buffer_blocks = h2_v4_catchup_buffer_blocks();

        if slot_time_ms > 0 {
            info!(target: "n42::cl::orchestrator", slot_time_ms, fast_propose, async_finalize_fcu, "slot timing configured");
        }
        if h2_v4_catchup_buffer_blocks != DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS {
            info!(
                target: "n42::interop::h2v4",
                h2_v4_catchup_buffer_blocks,
                max = MAX_H2_V4_CATCHUP_BUFFER_BLOCKS,
                "configured authenticated Gov5 catch-up buffer"
            );
        }

        Self {
            engine,
            h2_v4_identity: None,
            profile1: None,
            fcu_tags: None,
            committed_head: None,
            halt: None,
            committed_heights: Default::default(),
            h2_v4_block_views: BTreeMap::new(),
            h2_v4_parent_view_limits: HashMap::new(),
            h2_v4_block_view_order: VecDeque::new(),
            h2_v4_block_numbers: BTreeMap::new(),
            h2_v4_unbound_blocks: unbound_bodies::UnboundBodies::default(),
            h2_v4_catchup_blocks: BTreeMap::new(),
            h2_v4_catchup_buffer_blocks,
            h2_v4_last_pruned_head_block_number: None,
            h2_v4_catchup_active: false,
            persisted_canonical_suffix: HashMap::new(),
            replayed_side_blocks: HashMap::new(),
            am42,
            range_catchup: crate::range_catchup::RangeCatchup::new(
                crate::range_catchup::RangeCatchupConfig::default(),
                range_sync::range_anchor_mode(),
            ),
            range_decoded: range_sync::RangeDecodeLane::new(),
            cp1_anchor_qc: None,
            cp1_anchor_attempts: 0,
            cp1_next_block: None,
            cp1_next_block_cleanup: None,
            catchup_timings: Default::default(),
            range_pipeline_depth: range_import::range_pipeline_depth_from_env(),
            range_sender_ahead: range_import::range_sender_ahead_from_env(),
            h2_v4_fetch_failed_peers: BTreeMap::new(),
            h2_v4_wrong_body_at: HashMap::new(),
            h2_v4_fetch_warned_at: HashMap::new(),
            committed_head_gap: None,
            h2_v4_fetch_requested_at: HashMap::new(),
            h2_v4_fetch_backoff: crate::fetch_backoff::FetchBackoff::default(),
            gov5_execution_pull_rounds: 0,
            gov5_execution_pull_last_at: None,
            gov5_ancestry_stall_probe: None,
            gov5_standing_walk: None,
            start_head_asked: (0, None),
            h2_v4_fetch_fulfilled_at: HashMap::new(),
            h2_v4_unlifted_fetches: (HashSet::new(), None),
            network,
            consensus_event_rx: Some(consensus_event_rx),
            consensus_backlog: VecDeque::new(),
            engine_marks: Arc::default(),
            arrivals: Default::default(),
            held_commit_retry_at: None,
            committed_head_recheck_at: None,
            committed_head_checked_at: None,
            committed_head_held_seen: 0,
            late_commit_views: BTreeSet::new(),
            commit_asked: HashMap::new(),
            net_event_rx,
            output_rx,
            el: Some(el),
            consensus_state: Some(consensus_state),
            head_block_hash,
            head_block_number,
            execution_validated_head_view: 0,
            eager_execution_validated: VecDeque::new(),
            pending_sidecar_diffs: BTreeMap::new(),
            execution_validated_sidecar_hashes: BTreeMap::new(),
            missing_sidecar_diffs: BTreeMap::new(),
            sidecar_apply_queue: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            sidecar_apply_worker_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_sidecar_applied_view: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_commit_qc: None,
            prev_randao_cache: B256::ZERO,
            block_ready_tx,
            block_ready_rx,
            publish_gate: Arc::default(),
            fee_recipient,
            slot_time,
            next_build_at: None,
            next_slot_timestamp: None,
            consecutive_empty_skips: 0,
            pending_block_data: BTreeMap::new(),
            recent_block_data: VecDeque::new(),
            pending_executions: HashSet::new(),
            pending_finalization: None,
            async_commit_states: BTreeMap::new(),
            long_wait_told: None,
            h2_v4_catchup_finalized: HashSet::new(),
            h2_v4_catchup_finalized_order: VecDeque::new(),
            syncing_blocks: VecDeque::new(),
            bad_blocks: bad_block_cache::BadBlockCache::default(),
            tx_import_tx: None,
            tx_broadcast_rx: None,
            committed_blocks: VecDeque::new(),
            connected_peers: HashSet::new(),
            view_report: None,
            view_cert: None,
            consensus_msg: consensus_msg::ConsensusMsgNode::default(),
            held_qc_domains: Vec::new(),
            leader_build_waiting_view: None,
            leader_build_not_before: None,
            sync_in_flight: false,
            sync_started_at: None,
            sync_request_range: None,
            sync_requested_peers: HashSet::new(),
            state_file: None,
            persisted_view: std::sync::atomic::AtomicU64::new(0),
            unpersisted_view: std::sync::atomic::AtomicU64::new(0),
            validator_set_for_sync: None,
            epoch_sync_staged_view: None,
            mobile_packet_tx: None,
            leader_payload_rx,
            leader_payload_tx,
            import_done_rx,
            import_done_tx,
            finalize_done_rx,
            finalize_done_tx,
            finalized_view_mark: Default::default(),
            blob_store: None,
            exec_output_cache: None,
            bg_import_in_flight: false,
            bg_import_hashes: HashSet::new(),
            bg_import_queue: VecDeque::new(),
            eager_import_done_tx,
            eager_import_done_rx,
            deferred_check_tx,
            deferred_check_rx,
            deferred_check_retries: VecDeque::new(),
            deferred_check_inputs: VecDeque::new(),
            deferred_check_ledger: VecDeque::new(),
            commit_execution_timeout_tx,
            commit_execution_timeout_rx,
            state_diff_ready_tx,
            state_diff_ready_rx,
            speculative_build_hash: None,
            ahead: ahead::AheadState::default(),
            building_on_parent: None,
            build_triggered_at: None,
            build_complete_tx,
            build_complete_rx,
            staking_sink: None,
            pending_staking_scans: BTreeMap::new(),
            withdrawal_source: None,
            committed_block_count: 0,
            last_committed_timestamp: 0,
            view_started_at: None,
            epoch_schedule: None,
            tx_forward_buffer: Vec::new(),
            tx_forward_missing_leader_warned_view: None,
            pending_vote_resend: None,
            recent_h2_broadcasts: std::sync::Mutex::new(HashMap::new()),
            leader_disabled: false,
            follower: false,
            committee_pool: None,
            pipeline_timings: HashMap::new(),
            last_commit_instant: None,
            last_commit_view: None,
            last_commit_hash: None,
            timeout_view_diags: BTreeMap::new(),
            commit_to_build_recorded_parent: None,
            eager_import_block_guard: Arc::default(),
            eager_imports_in_flight: Arc::default(),
            unnamed: Default::default(),
            early: Default::default(),
            rejected_block_data: Arc::default(),
            block_journal: None,
            fast_propose,
            async_finalize_fcu,
            defer_state_root: false,
            jmt: None,
            twig: None,
            zk_scheduler: None,
            allow_deterministic_validator_peers: true,
            unbound_validator_peers: false,
            admin_rx: None,
            evidence_store: None,
            view_jump_throttle: view_jump_throttle::ViewJumpThrottle::default(),
            epoch_stage_failure_warned: None,
        }
    }

    /// Keeps `marks` at the engine's view and lock, from now on.
    pub fn with_engine_marks(
        mut self,
        marks: Arc<n42_network::message_checks::EngineMarks>,
    ) -> Self {
        self.engine_marks = marks;
        self.engine_marks.set_own_blocks(self.engine.own_blocks());
        self.set_engine_marks();
        self
    }

    fn set_engine_marks(&self) {
        self.engine_marks
            .set(self.engine.current_view(), self.engine.locked_qc().view);
        let abstaining = self.engine.is_abstaining();
        self.engine_marks
            .set_abstaining(abstaining.then(|| self.engine.my_index()));
        let watched = self.engine.watches_own_key();
        self.engine_marks.set_own(
            watched.then(|| self.engine.my_index()),
            self.engine.own_key_base(),
            self.engine.own_new_view_base(),
        );
    }

    pub fn with_exec_output_cache(mut self, cache: Arc<dyn ExecutionOutputCache>) -> Self {
        self.exec_output_cache = Some(cache);
        self
    }

    pub fn with_h2_v4_catchup_buffer_blocks(mut self, blocks: usize) -> Self {
        self.h2_v4_catchup_buffer_blocks = blocks.clamp(
            DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS,
            MAX_H2_V4_CATCHUP_BUFFER_BLOCKS,
        );
        self
    }

    /// Sets the start view (the CP1 anchor's jump when there is one, else
    /// the stored or genesis view) and arms the TC-gap R3(a) asks in it, on
    /// every start path.
    pub(super) fn enter_start_view(&mut self) {
        self.engine
            .committed_head_resolver()
            .note_execution_head(self.head_block_hash);
        self.adopt_cp1_anchor_qc();
        if let Err(error) = self.engine.enter_known_commit() {
            warn!(target: "n42::cl::committed_head", %error, "the entry on the start's commit failed");
        }
        // Before the journal's replay: the start goes on as after a snapshot that
        // names this commit.
        if !self.halted() {
            self.engine.commit_found_at_start();
        }
        self.view_cert_on_start_view();
    }

    /// Moves the re-check to now when a commit began to wait since the last look,
    /// so that its block is asked for at once; [`COMMITTED_HEAD_HURRY`] after the
    /// last one at the earliest, however many commits come.
    fn hurry_committed_head_recheck(&mut self) {
        let held = self.engine.commits_held();
        if held == self.committed_head_held_seen {
            return;
        }
        self.committed_head_held_seen = held;
        let now = Instant::now();
        let soonest = self
            .committed_head_checked_at
            .map_or(now, |at| now.max(at + COMMITTED_HEAD_HURRY));
        let at = self.committed_head_recheck_at.get_or_insert(soonest);
        *at = soonest.min(*at);
    }

    /// AM48 1.5b: moves the restored engine to its restart view, the max of
    /// the persisted view, the vote-log watermarks, the journalled entry and
    /// a re-verified lock or committed QC above the view (see
    /// [`n42_consensus::ConsensusEngine::restore_restart_view`]). The node
    /// calls it once, after every builder (the signing profile is set, which
    /// the re-verification uses) and before [`Self::run`]. `Err` refuses the
    /// start.
    pub fn restore_restart_view(
        &mut self,
    ) -> Result<n42_consensus::RestartView, n42_consensus::N42ConsensusError> {
        self.engine.restore_restart_view()
    }

    /// §5.1(b): see [`ConsensusEngine::hold_votes_through`]; called after
    /// [`Self::restore_restart_view`], before the orchestrator runs.
    pub fn hold_votes_through(
        &mut self,
        restart_view: u64,
    ) -> Result<u64, n42_consensus::N42ConsensusError> {
        self.engine.hold_votes_through(restart_view)
    }

    /// AM50 1b: whether the durable lock record read at start marks its
    /// lock unverified at restore (the Profile-1 start guard).
    pub fn restored_lock_record_marked(&self) -> bool {
        self.engine.restored_lock_record_marked()
    }

    /// Cross-client rule: the CP1 anchor Commit QC of a start whose restored
    /// lock is genesis. [`Self::run`] hands it to the engine, which verifies
    /// it, locks on it and, unless the restored view is already higher, jumps
    /// to `qc.view + 1` before anything else runs.
    pub fn with_cp1_anchor_qc(mut self, qc: QuorumCertificate) -> Self {
        self.cp1_anchor_qc = Some(qc);
        self
    }

    /// CP1 next-block amendment (rule 4): block P+1 from the bundle's
    /// `next-block.rlp`, stored by the init at `path` and checked again by
    /// the caller (its body bound to its header, its hash the header P+1
    /// the init certified under the anchor Commit QC, its parent the pivot).
    /// [`Self::run`] imports it before anything else uses the head.
    pub fn with_cp1_next_block(
        mut self,
        block: n42_network::Gov5GossipBlock,
        path: std::path::PathBuf,
    ) -> Self {
        self.cp1_next_block = Some((block, path));
        self
    }

    /// CP1 next-block amendment (rule 4, second placement): executes the
    /// stored block P+1 through the authorized catch-up import, as the block
    /// a peer would have served. It is commit-covered: the init accepted it
    /// only as the header P+1 that the anchor Commit QC certifies (the QC
    /// names P+1 or a descendant linked down to it), so it becomes the head,
    /// as a fetched P+1 does. Its execution result is checked later by
    /// header(P+2), as in any deferred import (rule 3).
    ///
    /// The stored copy:
    /// - imported: kept until reth holds P+1 persisted (reth persists
    ///   asynchronously; a crash before that restarts at P and imports the
    ///   copy again), then removed ([`Self::remove_persisted_cp1_next_block`]);
    ///   a start that finds the head already past P removes it;
    /// - not on the head (a restart past P, or a head that is not P):
    ///   removed;
    /// - refused by the execution layer: removed, the normal peer paths
    ///   supply P+1 (they skip a block already stored; reth holds none);
    /// - halted node: kept. A halted node changes nothing, its next start
    ///   that is not halted imports the copy.
    pub(super) async fn import_cp1_next_block(&mut self) {
        let Some((block, path)) = self.cp1_next_block.take() else {
            return;
        };
        let hash = block.block_hash;
        let number = block.header.number;
        if self.halted() {
            info!(target: "n42::cl::orchestrator", %hash, number, path = %path.display(),
                "CP1 next block not imported: the node is halted; the copy is kept for the next start");
            counter!("n42_cp1_next_block_total", "outcome" => "halted").increment(1);
            return;
        }
        let imported = if block.header.parent_hash != self.head_block_hash {
            info!(target: "n42::cl::orchestrator", %hash, number, head = %self.head_block_hash,
                head_number = self.head_block_number,
                "CP1 next block not imported: the execution head is not its parent");
            counter!("n42_cp1_next_block_total", "outcome" => "skipped").increment(1);
            false
        } else {
            match n42_network::gov5_header_view(&block.header) {
                Ok(view) => {
                    self.remember_h2_v4_block_view(hash, view);
                    self.unnamed.note_certified(hash);
                    self.remember_h2_v4_block_number(hash, number);
                    let source = PeerId::random();
                    if self
                        .import_h2_v4_catchup_block(source, block, view, true)
                        .await
                        && self.head_block_hash == hash
                    {
                        info!(target: "n42::cl::orchestrator", %hash, number, view,
                            "CP1 next block executed from the bundle; it is the head");
                        counter!("n42_cp1_next_block_total", "outcome" => "imported").increment(1);
                        true
                    } else {
                        warn!(target: "n42::cl::orchestrator", %hash, number, view,
                            "CP1 next block from the bundle did not become the head; peers supply it");
                        counter!("n42_cp1_next_block_total", "outcome" => "failed").increment(1);
                        false
                    }
                }
                Err(error) => {
                    warn!(target: "n42::cl::orchestrator", %hash, number, %error,
                        "CP1 next block has no header view; peers supply it");
                    counter!("n42_cp1_next_block_total", "outcome" => "failed").increment(1);
                    false
                }
            }
        };
        if imported {
            self.cp1_next_block_cleanup = Some((hash, number, path, None));
            self.remove_persisted_cp1_next_block();
        } else {
            remove_cp1_next_block_copy(&path);
        }
    }

    /// Removes the stored copy of an imported CP1 next block once reth holds
    /// it persisted as its canonical block (hash compared). Checked at most
    /// once a second from the loop. Without a persisted-chain view (no block
    /// journal) the copy stays; the next start finds the head past P and
    /// removes it.
    pub(super) fn remove_persisted_cp1_next_block(&mut self) {
        let Some((hash, number, path, last)) = self.cp1_next_block_cleanup.as_mut() else {
            return;
        };
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return;
        }
        *last = Some(Instant::now());
        let Some(journal) = self.block_journal.as_ref() else {
            info!(target: "n42::cl::orchestrator", %hash, number, path = %path.display(),
                "CP1 next block copy kept: persistence is not observable here; the next start removes it");
            self.cp1_next_block_cleanup = None;
            return;
        };
        if !journal.is_persisted(*hash, *number) {
            debug!(target: "n42::cl::orchestrator", %hash, number,
                "CP1 next block copy kept until reth persists the block");
            return;
        }
        remove_cp1_next_block_copy(path);
        info!(target: "n42::cl::orchestrator", %hash, number, "CP1 next block persisted; stored copy removed");
        self.cp1_next_block_cleanup = None;
    }

    /// Enables the complete H2-v4 participant profile: chain-bound POP BLS
    /// signatures in the engine plus bidirectional network conversion.
    /// devlog-283: installs the committed-head rule's resolver in the
    /// engine (Profile 1: seeded at start from the highest verified source).
    pub fn with_committed_head_resolver(
        mut self,
        resolver: Arc<dyn n42_consensus::committed_head::CommittedHeadResolver>,
    ) -> Self {
        self.engine.set_committed_head_resolver(resolver);
        self
    }

    pub fn with_h2_v4_participant(
        mut self,
        identity: n42_network::h2_v4::H2V4ChainIdentity,
    ) -> Self {
        self.engine.enable_h2_v4_signing(identity);
        self.h2_v4_identity = Some(identity);
        self
    }

    /// Profile 1: checks every imported header with [`validate_profile1_header`]
    /// against its admitted parent before its payload reaches execution, reads
    /// gov5 block bodies with the 24-element header, and holds the Round-1 vote
    /// for a header whose time is past `floor(now) + 2` (B4).
    ///
    /// [`validate_profile1_header`]: crate::profile1_header::validate_profile1_header
    pub fn with_profile1_gate(mut self, gate: crate::profile1_header::Profile1ImportGate) -> Self {
        self.profile1 = Some(gate);
        // The Round-1 vote waits for the deferred check's verdict when the
        // execution layer runs the check; without one (it reports
        // `Unsupported`) the import keeps releasing it.
        let check = self.el.as_ref().is_some_and(|el| el.runs_deferred_check());
        self.engine.set_round1_check_required(check);
        // §3: a pulled block executes only once a commit-domain CommitQC
        // names it or a descendant (N42_SYNC_ANCHOR is refused, AM10).
        self.range_catchup.enforce_anchors();
        self
    }

    /// E14: on a deferred-execution chain every forkchoice update names the
    /// committed head's parent as safe and a persisted ancestor as finalized.
    pub fn with_fcu_tags(mut self, tags: crate::fcu_tags::ForkchoiceTags) -> Self {
        self.fcu_tags = Some(tags);
        self
    }

    /// Publishes the committed head to `handle` (JSON-RPC's `latest`): the
    /// start-up head once the journal is replayed
    /// ([`Self::publish_startup_committed_head`]), then every head whose
    /// commit is finalized.
    pub fn with_committed_head(
        mut self,
        handle: crate::committed_head::CommittedHeadHandle,
    ) -> Self {
        self.committed_head = Some(handle);
        self
    }

    /// The head JSON-RPC's `latest` starts at. The start-up head is the
    /// execution layer's, which may be a persisted block that was never
    /// committed (a leader's build on its LockedQC block made it reth's
    /// head). It is taken only when it is the last CommitQC's block, or that
    /// block descends from it by known links (the check of
    /// [`Self::announce_startup_forkchoice_tags`]), or nothing is committed
    /// yet (a genesis or CP1 bundle start). Otherwise the CommitQC's block:
    /// the RPC layer serves it once the execution layer resolves it, and
    /// passes requests through until then.
    pub(super) fn startup_committed_head(&self) -> Option<B256> {
        let head = self.head_block_hash;
        let committed = self.engine.last_committed_qc().block_hash;
        if committed == B256::ZERO {
            return (head != B256::ZERO).then_some(head);
        }
        let head_is_committed = head == committed
            || (head != B256::ZERO
                && self
                    .fcu_tags
                    .as_ref()
                    .is_some_and(|tags| tags.descends_from(committed, head)));
        Some(if head_is_committed { head } else { committed })
    }

    /// Publishes [`Self::startup_committed_head`].
    pub(super) fn publish_startup_committed_head(&self) {
        let Some(handle) = &self.committed_head else {
            return;
        };
        let Some(hash) = self.startup_committed_head() else {
            info!(target: "n42::rpc", "JSON-RPC latest: no committed head at start; requests pass through until the first commit");
            handle.pass_through();
            return;
        };
        let committed_qc = self.engine.last_committed_qc();
        let view = if hash == self.head_block_hash {
            self.execution_validated_head_view
        } else {
            committed_qc.view
        };
        info!(target: "n42::rpc", %hash, execution_head = %self.head_block_hash,
            committed_qc_block = %committed_qc.block_hash,
            "JSON-RPC latest starts at the committed head");
        handle.publish(crate::committed_head::CommittedHead { hash, view });
    }

    /// E14 order: publishes the committed block `hash` (at `view`) to
    /// JSON-RPC's `latest` before the forkchoice update that makes it the
    /// head and moves `safe`/`finalized` to its ancestors. The resolver
    /// advances `latest` only once reth holds `hash` as canonical, which
    /// reth does before it moves the tags (`apply_chain_update`), so `safe`
    /// never reaches `latest` in between. Only after start-up has decided
    /// (journal replay keeps its own order), and never below the validated
    /// head.
    pub(super) fn publish_ahead_of_forkchoice(&self, hash: B256, view: u64) {
        publish_ahead_of_forkchoice(
            self.committed_head.as_ref(),
            hash,
            view,
            self.execution_validated_head_view,
        );
    }

    /// Publishes `head_block_hash`, the head whose commit was finalized.
    pub(super) fn publish_committed_head(&self) {
        if let Some(handle) = &self.committed_head
            && self.head_block_hash != B256::ZERO
        {
            handle.publish(crate::committed_head::CommittedHead {
                hash: self.head_block_hash,
                view: self.execution_validated_head_view,
            });
        }
    }

    /// E12: halts import, voting and producing on proof that the committed
    /// chain and this node's execution disagree (see [`crate::halt`]).
    /// AM35: stages block data in `journal` (the one the vote log makes R2
    /// blocks durable in) and replays it into the execution layer on start.
    pub fn with_block_journal(mut self, journal: Arc<crate::block_journal::BlockJournal>) -> Self {
        self.block_journal = Some(journal);
        self
    }

    /// AM35: hands `data` of `hash` to the block journal, and retries an R2
    /// vote the engine holds because that data was missing.
    fn stage_journal_block_data(&mut self, hash: B256, view: u64, data: &SharedBlockData) {
        let Some(journal) = self.block_journal.as_ref() else {
            return;
        };
        journal.stage_data(hash, view, Arc::clone(data));
        self.retry_held_commit_vote();
    }

    /// AM35: newly staged block data (the held block's own, or a missing
    /// ancestor's) may let a held R2 vote go now.
    pub(super) fn retry_held_commit_vote(&mut self) {
        if let Some(hash) = self.engine.held_commit_vote_block()
            && let Err(error) = self
                .engine
                .process_event(n42_consensus::ConsensusEvent::BlockDataStaged(hash))
        {
            error!(target: "n42::cl::block_journal", %hash, %error, "failed to retry the held commit vote");
        }
    }

    pub fn with_halt(mut self, halt: Arc<crate::halt::Halt>) -> Self {
        self.halt = Some(halt);
        self
    }

    /// Whether this node is halted (E12).
    pub(super) fn halted(&self) -> bool {
        self.halt.as_ref().is_some_and(|halt| halt.is_halted())
    }

    /// Whether two conflicting commits are proven here: the E12 halt for a
    /// conflicting commit, or the divergence flag of the committed head
    /// (devlog-283), with which nothing is signed. Both survive a restart. The chain
    /// has forked, so this node helps no other member back in: it sends no
    /// view report and no view certificate until an operator has decided.
    pub(super) fn safety_halted(&self) -> bool {
        self.engine.committed_head_diverged()
            || self.halt.as_ref().is_some_and(|halt| {
                matches!(
                    halt.evidence().map(|evidence| evidence.reason),
                    Some(
                        crate::halt::HaltReason::ConflictingCommit { .. }
                            // It may have been one.
                            | crate::halt::HaltReason::Unreadable { .. }
                    )
                )
            })
    }

    /// E12 check of a committed block on Profile 1: a conflicting commit, or
    /// carried fields that are not this node's result for the parent, trips
    /// the halt. Returns `true` if the node is halted.
    pub(super) fn profile1_check_committed(
        &mut self,
        view: u64,
        block_hash: B256,
        commit_qc: Option<&QuorumCertificate>,
    ) -> bool {
        let Some(halt) = self.halt.clone() else {
            return false;
        };
        if halt.is_halted() {
            return true;
        }
        let header = n42_consensus::remembered_profile1_header(&block_hash);
        let mut reason = None;
        if let Some(header) = &header
            && let Some((number, committed)) = self.committed_heights.commit(
                header.header.number,
                block_hash,
                header.header.parent_hash,
            )
        {
            reason = Some(crate::halt::HaltReason::ConflictingCommit {
                number,
                committed,
                conflicting: block_hash,
            });
        }
        if reason.is_none() {
            let parent = header.as_ref().map(|header| header.header.parent_hash);
            reason = crate::halt::committed_block_verdict(
                block_hash,
                parent.unwrap_or_default(),
                header
                    .as_ref()
                    .map(|header| n42_consensus::ExecutedFields::carried_by(&header.header)),
                parent.and_then(|parent| n42_consensus::executed_fields(&parent)),
                n42_consensus::carried_mismatch(&block_hash),
                self.bad_blocks.reason(&block_hash),
            );
        }
        let Some(reason) = reason else {
            return false;
        };
        halt.trip(crate::halt::HaltEvidence {
            reason,
            view,
            commit_qc: commit_qc.and_then(|qc| serde_json::to_value(qc).ok()),
            at_unix_ms: crate::now_unix_ms(),
        });
        true
    }

    /// Halts for a committed block that this node's execution has refused since, whichever
    /// road the refusal came by.
    pub(super) fn halt_for_a_refused_commit(&mut self) {
        for hash in self.bad_blocks.take_new() {
            if self.halt.is_none() || !self.committed_heights.holds(&hash) {
                continue;
            }
            let view = self
                .committed_blocks
                .iter()
                .find(|block| block.block_hash == hash)
                .map_or(0, |block| block.view);
            if self.profile1_check_committed(view, hash, None) {
                return;
            }
        }
    }

    /// Halts for what the engine heard of its own key. The engine signs nothing already.
    pub(super) fn halt_for_the_own_key(&mut self) {
        use crate::halt::HaltReason;
        use n42_consensus::{OwnKeyHalt, OwnKind};
        let (Some(halt), Some(heard)) = (&self.halt, self.engine.own_key_halt()) else {
            return;
        };
        let profile = self.engine.signing_profile();
        let (view, reason) = match heard {
            OwnKeyHalt::SecondSigner {
                view,
                count,
                written,
            } => (
                *view,
                HaltReason::SecondSigner {
                    view: *view,
                    count: *count,
                    written: *written,
                },
            ),
            OwnKeyHalt::DoubleSignature { own, heard } => {
                let (view, block) = (heard.view, heard.block);
                let message = match heard.kind {
                    OwnKind::Proposal => profile.proposal_message(view, block, &None),
                    OwnKind::Vote => profile.vote_message(view, block),
                    OwnKind::CommitVote => profile.commit_message(view, block, B256::ZERO),
                };
                (
                    view,
                    HaltReason::OwnDoubleSignature {
                        view,
                        signed: heard.kind.as_str().to_owned(),
                        own: *own,
                        heard: block,
                        heard_message: alloy_primitives::hex::encode(message),
                        heard_signature: alloy_primitives::hex::encode(heard.signature.to_bytes()),
                    },
                )
            }
        };
        halt.trip(crate::halt::HaltEvidence {
            reason,
            view,
            commit_qc: None,
            at_unix_ms: crate::now_unix_ms(),
        });
    }

    /// E12: puts this node's committed chain from before the start (the last
    /// committed QC's block and its ancestors, by hash-linked headers) into
    /// the height record, so that the first commit after a restart is checked
    /// like any other. Nothing to seed on a fresh start (the genesis QC names
    /// no block), and a header this node lacks ends the walk.
    fn seed_committed_heights(&mut self) {
        if self.halt.is_none() {
            return;
        }
        let mut hash = self.engine.last_committed_qc().block_hash;
        for _ in 0..COMMITTED_HEIGHTS_SEEDED {
            let Some(header) = n42_consensus::remembered_profile1_header(&hash) else {
                break;
            };
            self.committed_heights.seed(header.header.number, hash);
            hash = header.header.parent_hash;
        }
    }

    /// The halted node's loop: every consensus message, block and engine
    /// output is dropped unprocessed until the channels close (shutdown).
    async fn idle_halted(&mut self) {
        let mut reminder = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                output = self.output_rx.recv() => if output.is_none() { return },
                event = self.net_event_rx.recv() => if event.is_none() { return },
                _ = reminder.tick() => {
                    // A failed evidence write is tried again: without the
                    // file a restart would not be halted.
                    if let Some(halt) = &self.halt {
                        halt.ensure_written();
                        halt.log_reminder();
                    }
                }
            }
        }
    }

    /// Profile 1: a deferred check's report. A Retry (the check is not
    /// decidable yet: the parent's result is not filed or its post-state is
    /// not open) is kept and run again when the parent's import completes
    /// ([`Self::rerun_deferred_checks_after`]), or at once when that import
    /// already completed. The Round-1 vote waits for the definite verdict
    /// (see `round1_vote_evidence` in n42-consensus). A check that never
    /// becomes decidable (the parent never imports here, the re-runs run
    /// out, the entry is evicted) leaves the block without this node's
    /// Round-1 vote: nothing here blocks the round, the view timer still
    /// fires and the view times out as with any missing vote.
    ///
    /// Re-runs are counted per block ([`DeferredCheckLedger`]), whichever
    /// run reported: at most one re-run of a block runs at a time, a Retry
    /// that lands while one runs is left to that re-run, and a Retry after
    /// the block's definite verdict (a stale run) is not run again.
    pub(super) fn handle_deferred_check_report(&mut self, done: DeferredCheckDone) {
        use crate::deferred_check::DeferredCheck;
        let DeferredCheckDone {
            hash,
            parent,
            outcome,
            payload,
            reruns,
        } = done;
        if self.profile1.is_some() {
            let mut ledger = self.deferred_check_ledger(hash);
            // A report from a re-run ends the one running (one at a time).
            if reruns > 0 {
                ledger.rerun_in_flight = false;
            }
            ledger.reruns = ledger.reruns.max(reruns);
            match &outcome {
                DeferredCheck::Checked | DeferredCheck::Refused(_) => {
                    ledger.decided = true;
                    self.deferred_check_retries.retain(|kept| kept.hash != hash);
                }
                DeferredCheck::Retry(_) if ledger.decided => {
                    debug!(target: "n42::profile1", %hash, "stale Retry after the block's verdict; not run again");
                }
                DeferredCheck::Retry(_) if ledger.rerun_in_flight => {
                    debug!(target: "n42::profile1", %hash, "Retry while a re-run of the block runs; that re-run reports");
                }
                DeferredCheck::Retry(_) => {
                    if let Some(payload) = payload
                        && !self.halted()
                    {
                        let retry = RetriedDeferredCheck {
                            hash,
                            parent,
                            payload,
                        };
                        if ledger.reruns >= MAX_DEFERRED_CHECK_RERUNS {
                            warn!(target: "n42::profile1", %hash, %parent, reruns = ledger.reruns, "deferred check still not decidable; this node casts no Round-1 vote on the block");
                        } else if self.deferred_check_inputs.contains(&parent) {
                            // The parent's import completed before this
                            // Retry landed.
                            self.spawn_deferred_check_rerun(retry, &mut ledger);
                        } else {
                            self.deferred_check_retries.retain(|kept| kept.hash != hash);
                            if self.deferred_check_retries.len() >= MAX_RETRIED_DEFERRED_CHECKS
                                && let Some(dropped) = self.deferred_check_retries.pop_front()
                            {
                                warn!(target: "n42::profile1", hash = %dropped.hash, "retried deferred check dropped; this node casts no Round-1 vote on the block");
                            }
                            self.deferred_check_retries.push_back(retry);
                        }
                    }
                }
                DeferredCheck::Unsupported => {}
            }
            self.set_deferred_check_ledger(hash, ledger);
        }
        self.handle_deferred_check_done(hash, parent, outcome);
    }

    /// The deferred-check ledger of `hash` (empty for a block not seen).
    fn deferred_check_ledger(&self, hash: B256) -> DeferredCheckLedger {
        self.deferred_check_ledger
            .iter()
            .find(|(kept, _)| *kept == hash)
            .map(|(_, ledger)| *ledger)
            .unwrap_or_default()
    }

    /// Files `ledger` for `hash`, forgetting the oldest block when full.
    fn set_deferred_check_ledger(&mut self, hash: B256, ledger: DeferredCheckLedger) {
        if let Some((_, kept)) =
            self.deferred_check_ledger.iter_mut().find(|(kept, _)| *kept == hash)
        {
            *kept = ledger;
            return;
        }
        if self.deferred_check_ledger.len() >= MAX_DEFERRED_CHECK_LEDGER {
            self.deferred_check_ledger.pop_front();
        }
        self.deferred_check_ledger.push_back((hash, ledger));
    }

    /// Profile 1: the import of `imported` completed here, so its result is
    /// filed and its post-state open: every check that answered Retry
    /// waiting for it runs again.
    pub(super) fn rerun_deferred_checks_after(&mut self, imported: B256) {
        if self.profile1.is_none() {
            return;
        }
        if self.deferred_check_inputs.len() >= MAX_DEFERRED_CHECK_INPUTS {
            self.deferred_check_inputs.pop_front();
        }
        self.deferred_check_inputs.push_back(imported);
        if self.halted() {
            return;
        }
        let (waiting, kept): (VecDeque<_>, VecDeque<_>) =
            std::mem::take(&mut self.deferred_check_retries)
                .into_iter()
                .partition(|retry| retry.parent == imported);
        self.deferred_check_retries = kept;
        for retry in waiting {
            // The ledger may have moved on since the Retry was kept.
            let mut ledger = self.deferred_check_ledger(retry.hash);
            if ledger.decided
                || ledger.rerun_in_flight
                || ledger.reruns >= MAX_DEFERRED_CHECK_RERUNS
            {
                continue;
            }
            let hash = retry.hash;
            self.spawn_deferred_check_rerun(retry, &mut ledger);
            self.set_deferred_check_ledger(hash, ledger);
        }
    }

    /// Profile 1: the first deferred check of a block that reached execution
    /// through the catch-up importer rather than the follower import. Its
    /// report comes back through `deferred_check_rx` like a follower
    /// import's, so a Retry re-runs once the parent imports. Not run for a
    /// block whose verdict is already filed.
    pub(super) fn spawn_catchup_deferred_check(
        &self,
        hash: B256,
        view: u64,
        block_number: u64,
        payload: &ExecutionData,
    ) {
        if self.profile1.is_none() || self.halted() {
            return;
        }
        let Some(el) = self.el.clone() else {
            return;
        };
        if !el.runs_deferred_check() || self.deferred_check_ledger(hash).decided {
            return;
        }
        let parent = payload.parent_hash();
        let payload = payload.clone();
        let tx = self.deferred_check_tx.clone();
        metrics::counter!("n42_deferred_check_catchup_total").increment(1);
        tokio::spawn(async move {
            let outcome = el.deferred_check(&payload).await;
            info!(target: "n42::profile1", %hash, view, block_number, ?outcome, "deferred check finished (catch-up import)");
            let _ = tx
                .send(DeferredCheckDone {
                    hash,
                    parent,
                    outcome,
                    payload: Some(payload),
                    reruns: 0,
                })
                .await;
        });
    }

    /// Runs a retried deferred check again, counting the re-run in the
    /// block's `ledger`; its outcome comes back through `deferred_check_rx`
    /// like the first run's.
    fn spawn_deferred_check_rerun(
        &self,
        retry: RetriedDeferredCheck,
        ledger: &mut DeferredCheckLedger,
    ) {
        let Some(el) = self.el.clone() else {
            return;
        };
        ledger.reruns += 1;
        ledger.rerun_in_flight = true;
        let reruns = ledger.reruns;
        let tx = self.deferred_check_tx.clone();
        metrics::counter!("n42_deferred_check_reruns_total").increment(1);
        tokio::spawn(async move {
            let outcome = el.deferred_check(&retry.payload).await;
            debug!(target: "n42::profile1", hash = %retry.hash, reruns, ?outcome, "deferred check run again");
            let _ = tx
                .send(DeferredCheckDone {
                    hash: retry.hash,
                    parent: retry.parent,
                    outcome,
                    payload: Some(retry.payload),
                    reruns,
                })
                .await;
        });
    }

    /// Profile 1: a deferred check that ran beside the import. A pass is
    /// the verdict the Round-1 vote needs with the import; a refusal
    /// withholds the vote; anything else leaves the vote waiting (a Retry
    /// is run again by [`Self::handle_deferred_check_report`]).
    pub(super) fn handle_deferred_check_done(
        &mut self,
        hash: B256,
        parent: B256,
        outcome: crate::deferred_check::DeferredCheck,
    ) {
        use crate::deferred_check::DeferredCheck;
        let event = match outcome {
            DeferredCheck::Checked => n42_consensus::ConsensusEvent::BlockChecked {
                block_hash: hash,
                parent_hash: parent,
            },
            DeferredCheck::Refused(reason) => {
                warn!(target: "n42::profile1", %hash, %reason, "Round-1 vote withheld: the deferred check refused the proposal");
                n42_consensus::ConsensusEvent::BlockRefused(hash)
            }
            DeferredCheck::Retry(reason) => {
                debug!(target: "n42::profile1", %hash, %reason, "deferred check not decidable yet; it runs again once its parent imports");
                return;
            }
            DeferredCheck::Unsupported => return,
        };
        if let Err(error) = self.engine.process_event(event) {
            error!(target: "n42::profile1", %hash, %error, "failed to apply the deferred check");
        }
    }

    /// The forkchoice state that makes `head` reth's head with the E14 tags
    /// of the committed block `committed`.
    pub(super) fn fcu_state(&self, head: B256, committed: B256) -> ForkchoiceState {
        crate::fcu_tags::forkchoice_state(self.fcu_tags.as_ref(), head, committed)
    }

    /// E14 at startup (Profile 1): one forkchoice update naming the restored
    /// committed head with its tags, so a node that never commits after the
    /// start still answers `safe` and `finalized` from this run's knowledge.
    ///
    /// The head is the execution layer's own head at start (or the block the
    /// journal replay just made canonical), so no block becomes canonical
    /// here. It is used only when it is the committed block or an ancestor of
    /// it by known links (or no block is committed yet: a genesis or CP1
    /// bundle start); a head that may lie above the committed block is left
    /// alone. Tags below the high-water marks are sent as zero, and an update
    /// that would assert neither tag is not sent.
    pub(super) async fn announce_startup_forkchoice_tags(&mut self) {
        let (Some(el), Some(tags)) = (self.el.clone(), self.fcu_tags.as_ref()) else {
            return;
        };
        let head = self.head_block_hash;
        if head == B256::ZERO || self.engine.committed_head_diverged() {
            return;
        }
        let committed = self.engine.last_committed_qc().block_hash;
        if committed != B256::ZERO && !tags.descends_from(committed, head) {
            info!(target: "n42::profile1", %head, %committed, "startup forkchoice tags skipped: the head is not known to be committed");
            return;
        }
        let state = self.fcu_state(head, head);
        if state.safe_block_hash == B256::ZERO && state.finalized_block_hash == B256::ZERO {
            debug!(target: "n42::profile1", %head, floor = ?tags.floor(), "startup forkchoice tags: nothing above the stored tags");
            return;
        }
        match el
            .fork_choice_updated_for(ExecutionPath::HISTORICAL_SEQUENTIAL, state)
            .await
        {
            Ok(result) => info!(target: "n42::profile1", %head, safe = %state.safe_block_hash,
                finalized = %state.finalized_block_hash, status = ?result.payload_status.status,
                "startup forkchoice tags sent"),
            Err(error) => warn!(target: "n42::profile1", %head, %error,
                "startup forkchoice tags could not be sent"),
        }
    }

    /// Stamps gov5's committee-evidence root into every payload this node
    /// builds (`parentBeaconRoot = Blake3(parent evidence)`); the execution
    /// side verifies the same link on import.
    pub fn with_committee_pool(mut self, pool: Arc<n42_consensus::SimulatedCommitteePool>) -> Self {
        self.committee_pool = Some(pool);
        self
    }

    /// Keeps the H2 transport of [`Self::with_h2_v4_participant`] but signs
    /// and verifies with gov5's pre-interopV4 domains, for a fleet whose
    /// chainspec does not set `hotstuff.interopV4`.
    pub fn with_gov5_legacy_signing(mut self) -> Self {
        self.engine.enable_gov5_legacy_signing();
        self
    }

    /// Never build a payload as leader (a member without a local QMDB root
    /// cannot seal a gov5 block); its leader views time out like an absent
    /// validator's while it keeps importing and voting.
    pub fn with_leader_disabled(mut self) -> Self {
        self.leader_disabled = true;
        self
    }

    /// Profile-1 follower (AM6, a verifying non-validator): the node imports
    /// blocks through the same gate, deferred check, engine import, E14 tags
    /// and E12 halt as a validator, and follows commits by verified Decides
    /// and range catch-up, but publishes no consensus message and never builds.
    ///
    /// Three guards stand between the follower and the wire: its BLS key is
    /// not in the genesis set, so the engine signs nothing
    /// (`is_local_validator_active_for_view`); [`Self::handle_engine_output`]
    /// drops every outbound consensus message; and the network is wrapped in
    /// [`crate::net_port::FollowerNetwork`], which swallows every publication.
    pub fn with_follower(mut self) -> Self {
        self.follower = true;
        self.leader_disabled = true;
        self.network = Arc::new(crate::net_port::FollowerNetwork::new(Arc::clone(&self.network)));
        self
    }

    /// Whether this node is a Profile-1 follower ([`Self::with_follower`]).
    pub fn is_follower(&self) -> bool {
        self.follower
    }

    pub fn with_blob_store(mut self, blob_store: Arc<dyn BlobStorePort>) -> Self {
        self.blob_store = Some(blob_store);
        self
    }

    /// Caches the deferred-state-root mode (read from `N42_DEFER_STATE_ROOT` by the
    /// node) so the orchestrator does not call the reth EVM helper directly.
    pub fn with_defer_state_root(mut self, defer: bool) -> Self {
        self.defer_state_root = defer;
        self
    }

    pub fn with_state_persistence(mut self, path: PathBuf) -> Self {
        self.state_file = Some(path);
        self
    }

    pub fn with_validator_set(mut self, vs: ValidatorSet) -> Self {
        self.validator_set_for_sync = Some(vs);
        self
    }

    pub fn with_mobile_packet_tx(mut self, tx: mpsc::Sender<(B256, u64)>) -> Self {
        self.mobile_packet_tx = Some(tx);
        self
    }

    /// Attaches the reward+staking withdrawal source (build-path query). The
    /// node builds the concrete adapter (`NodeWithdrawalSource`) and passes the
    /// trait object so this crate stays free of the reward/staking concretes.
    pub fn with_withdrawal_source(mut self, source: Arc<dyn WithdrawalSource>) -> Self {
        self.withdrawal_source = Some(source);
        self
    }

    /// Attaches the staking scan/persist sink. The node builds the concrete
    /// adapter (`ManagerStakingSink`) and passes the trait object.
    pub fn with_staking_sink(mut self, sink: Arc<dyn StakingSink>) -> Self {
        self.staking_sink = Some(sink);
        self
    }

    /// Restores the committed block count from a persisted snapshot.
    /// Without this, the counter starts at 0 after restart, which can cause
    /// the `MobileRewardManager` to re-trigger epoch boundary rewards.
    pub fn with_committed_block_count(mut self, count: u64) -> Self {
        self.committed_block_count = count;
        self
    }

    /// Attaches an epoch schedule for dynamic validator set rotation.
    ///
    /// When set, the orchestrator consults the schedule at each `EpochTransition`
    /// event and automatically stages the next epoch's validator set.
    pub fn with_jmt(mut self, jmt: Arc<dyn StateSink>) -> Self {
        self.jmt = Some(jmt);
        self
    }

    pub fn with_twig(mut self, twig: Arc<dyn StateSink>) -> Self {
        self.twig = Some(twig);
        self
    }

    /// Attaches a ZK proof scheduler for asynchronous proof generation.
    ///
    /// When set, the orchestrator triggers ZK proof generation after each
    /// committed block (at the configured interval). Proofs are generated
    /// in `spawn_blocking` and never block the consensus path.
    pub fn with_zk_scheduler(mut self, sink: Arc<dyn ZkSink>) -> Self {
        self.zk_scheduler = Some(sink);
        self
    }

    pub fn with_epoch_schedule(mut self, schedule: EpochSchedule) -> Self {
        // The transition handler stages epoch N+1 after entering N, but a
        // freshly started/recovered service has not emitted such an event yet.
        // Pre-stage an exact next-epoch schedule entry here so the first
        // configured rotation is not skipped.
        let next_epoch = self.engine.epoch_manager().current_epoch() + 1;
        if !self.engine.epoch_manager().has_staged_next()
            && let Some((validators, fault_tolerance)) = schedule.get_for_epoch(next_epoch)
        {
            match self
                .engine
                .epoch_manager_mut()
                .stage_next_epoch(validators, fault_tolerance)
            {
                Ok(()) => info!(
                    target: "n42::cl::orchestrator",
                    next_epoch,
                    validator_count = validators.len(),
                    fault_tolerance,
                    "pre-staged next epoch validator set from schedule"
                ),
                Err(error) => warn!(
                    target: "n42::cl::orchestrator",
                    next_epoch,
                    %error,
                    "failed to pre-stage next epoch validator set from schedule"
                ),
            }
        }
        self.epoch_schedule = Some(schedule);
        self
    }

    pub fn with_allow_deterministic_validator_peers(mut self, allow: bool) -> Self {
        self.allow_deterministic_validator_peers = allow;
        self
    }

    /// Profile 1 without validator PeerId bindings: the network trusts
    /// BLS-signed H2-v4 messages, and an epoch transition keeps the (empty)
    /// binding table instead of deriving deterministic PeerIds.
    pub fn with_unbound_validator_peers(mut self, unbound: bool) -> Self {
        self.unbound_validator_peers = unbound;
        self
    }

    /// Restores `prev_randao` derivation state from a recovered CommitQC (crash recovery).
    /// Without this, the first payload after restart would use `B256::ZERO` as `prev_randao`.
    pub fn with_recovered_commit_qc(mut self, qc: QuorumCertificate) -> Self {
        self.prev_randao_cache = alloy_primitives::keccak256(qc.aggregate_signature.to_bytes());
        self.last_commit_qc = Some(qc);
        self
    }

    /// Seed the build timestamp floor from the authenticated execution head.
    /// A restarted fast local chain can be ahead of wall time; retrying from
    /// wall time alone then rejects every leader until the clock catches up.
    pub fn with_recovered_head_timestamp(mut self, timestamp: u64) -> Self {
        self.last_committed_timestamp = self.last_committed_timestamp.max(timestamp);
        self
    }

    /// Restores the execution-validity guard clock from a v4 snapshot (T1).
    ///
    /// The guard (`execution_validated_head_view`) is process-local while the
    /// consensus view stream and reth's canonical head are persistent. Left at
    /// 0 across restart it disables the stale/same-view refusals for the first
    /// confirmation and pins the post-restart catch-up floor at 0 (re-audit
    /// F1/F2). Startup proves the view belongs to the canonical hash before it
    /// calls this builder; `head_block_hash` itself already came directly from
    /// reth and is never replaced from the snapshot.
    pub fn with_recovered_execution_validated_head(mut self, view: u64) -> Self {
        self.execution_validated_head_view = view;
        self
    }

    /// Hands over the blocks reth holds as persisted canonical above the
    /// recovered consensus head (hash -> number). See
    /// `persisted_canonical_suffix`.
    pub fn with_persisted_canonical_suffix(mut self, suffix: HashMap<B256, u64>) -> Self {
        self.persisted_canonical_suffix = suffix;
        self
    }

    /// Installs the admin command receiver for RPC-originated validator reconfig requests.
    pub fn with_admin_rx(
        mut self,
        rx: mpsc::Receiver<crate::consensus_state::AdminCommand>,
    ) -> Self {
        self.admin_rx = Some(rx);
        self
    }

    /// Attaches the MDBX-backed evidence store for persisting per-block consensus evidence.
    pub fn with_evidence_store(mut self, store: Arc<n42_jmt::EvidenceStore>) -> Self {
        self.evidence_store = Some(store);
        self
    }

    pub fn with_tx_pool_bridge(
        mut self,
        tx_import_tx: mpsc::Sender<TxImportBatch>,
        tx_broadcast_rx: mpsc::Receiver<Vec<u8>>,
    ) -> Self {
        self.tx_import_tx = Some(tx_import_tx);
        self.tx_broadcast_rx = Some(tx_broadcast_rx);
        self
    }

    /// Runs the orchestrator event loop. Never returns under normal operation.
    pub async fn run(mut self) {
        // From here on messages wait in the channels and in the network.
        self.engine.wait_for_arrived_messages();
        self.enter_start_view();
        info!(
            target: "n42::cl::orchestrator",
            version = env!("CARGO_PKG_VERSION"),
            consensus = "HotStuff-2",
            validators = self.engine.validator_count(),
            view = self.engine.current_view(),
            head = %self.head_block_hash,
            "N42 consensus layer initialized"
        );
        // The execution layer's persisted head, before the replay moves on from
        // it: a later crash can come back to it.
        n42_consensus::note_applied_head(self.head_block_hash);

        // AM35: hand journalled blocks the execution layer lost back to it
        // before this node builds, votes or serves (the leader's first build
        // is scheduled just below).
        if !self.halted()
            && let Err(failure) = self.replay_block_journal().await
        {
            // Never serve, vote or build without the locked/committed block:
            // the orchestrator is a critical task, so this stops the node.
            panic!("{failure}; restore the execution layer or the journal before restarting");
        }
        // CP1 next-block amendment: block P+1 from the bundle, before the
        // start-up head is published and announced.
        self.import_cp1_next_block().await;

        // JSON-RPC refuses `latest` until this decision: a published
        // committed head, or an explicit pass-through (a halted node, which
        // replays no journal, decides on its start-up state too).
        self.publish_startup_committed_head();
        if !self.halted() {
            self.announce_startup_forkchoice_tags().await;
            self.initialize_startup_schedule().await;
        }

        // Set validator context for Rotor relay forwarding in network layer
        self.network
            .set_validator_context(self.engine.my_index(), self.engine.validator_count())
            .await;

        self.seed_committed_heights();

        // V14-1: an abstaining start collects its vote floor from signed
        // view reports, then waits for a commit above it (ruling 52 (h)).
        self.init_view_report_requester();

        loop {
            self.halt_for_the_own_key();
            self.halt_for_a_refused_commit();
            if self.halted() {
                self.idle_halted().await;
                break;
            }
            // AM50 item 3: a lock or CommitQC kept unverified at restore
            // failed its check once its set became known: corruption. The
            // engine refuses every event from then on; the node stops (a
            // critical-task panic shuts it down).
            if let Some(error) = self.engine.restore_corruption() {
                error!(target: "n42::cl::orchestrator", %error,
                    "AM50: a restored certificate failed its check (corruption); stopping the node");
                panic!("AM50: a restored certificate failed its check (corruption): {error}");
            }
            // An anchor adoption the engine refused for a full output channel
            // is retried once the loop has drained it (bounded).
            if self.cp1_anchor_qc.is_some() {
                self.adopt_cp1_anchor_qc();
            }
            if self.cp1_next_block_cleanup.is_some() {
                self.remove_persisted_cp1_next_block();
            }
            // AM42: catch-up suspends votes; leaving it (or starting with a
            // stored view) runs the item-1 entry.
            self.track_am42().await;
            // Bind this Sleep to the view/deadline from which it was created. The
            // event loop recreates and drops the timer after every selected branch;
            // the checks in the timeout branch are defense-in-depth against a stale
            // timer if that structure changes in the future.
            self.drive_abstention_end();
            self.set_engine_marks();
            let timeout_view = self.engine.current_view();
            let timeout = self.engine.pacemaker().timeout_sleep();
            tokio::pin!(timeout);

            let next_build_deadline = self.next_build_at;
            let build_timer = async {
                match next_build_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(build_timer);

            // TX forward flush timer: flush partial batches every 50ms.
            let tx_buf_has_data = !self.tx_forward_buffer.is_empty();
            let tx_flush_timer = async {
                if tx_buf_has_data {
                    tokio::time::sleep(Duration::from_millis(50)).await
                } else {
                    std::future::pending::<()>().await
                }
            };
            tokio::pin!(tx_flush_timer);

            let vote_resend_deadline = self
                .pending_vote_resend
                .as_ref()
                .map(|pending| pending.next_at);
            let vote_resend_timer = async {
                match vote_resend_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(vote_resend_timer);

            // AM35: a held R2 vote is retried on a tick, not only when new
            // block data is staged (an ancestor may have arrived on a path
            // that does not stage, or the import may have finished since).
            let held_commit_retry_at = arm(
                &mut self.held_commit_retry_at,
                self.engine.held_commit_vote_block().is_some(),
                HELD_COMMIT_VOTE_RETRY,
            );
            let held_commit_retry_timer = async {
                match held_commit_retry_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(held_commit_retry_timer);

            self.hurry_committed_head_recheck();
            let committed_head_recheck_at = arm(
                &mut self.committed_head_recheck_at,
                self.h2_v4_identity.is_some() || self.engine.committed_head_holding(),
                COMMITTED_HEAD_RECHECK,
            );
            let committed_head_timer = async {
                match committed_head_recheck_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(committed_head_timer);

            self.ask_for_start_head();
            let abstention_check_at = arm(
                &mut self.arrivals.check_at,
                self.engine.is_abstaining() && self.engine.collected_floor().is_some(),
                abstention::END_RETRY,
            );
            let abstention_timer = async {
                match abstention_check_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(abstention_timer);

            let sync_request_deadline = self
                .sync_started_at
                .map(|started| started + state_mgmt::sync_request_timeout());
            let sync_request_timer = async {
                match sync_request_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(sync_request_timer);

            let h2_v4_fetch_deadline = self
                .h2_v4_fetch_requested_at
                .values()
                .map(|(requested_at, _)| *requested_at + H2_V4_FETCH_RETRY_TIMEOUT)
                .chain(self.h2_v4_fetch_backoff.next_due())
                .chain(self.h2_v4_unlifted_fetches.1)
                .min();
            let h2_v4_fetch_timer = async {
                match h2_v4_fetch_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(h2_v4_fetch_timer);

            let early_block_deadline = self.early_block_deadline();
            let early_block_timer = async {
                match early_block_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(early_block_timer);

            // Range catch-up: no timer at all unless the client is active.
            let range_catchup_deadline = if self.range_catchup.is_active() {
                self.range_catchup
                    .next_deadline(std::time::Instant::now())
                    .map(Instant::from_std)
            } else {
                None
            };
            let range_catchup_timer = async {
                match range_catchup_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(range_catchup_timer);

            // V14-1: the next view-report round, only while collecting.
            let view_report_deadline = self.view_report_round_deadline();
            let view_report_timer = async {
                match view_report_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(view_report_timer);

            // TC gap R3(b): the next ask after this node's own Timeout.
            self.view_cert_sync_view();
            // AM42 transport: the receiver's window follows the live base.
            self.consensus_msg_sync();
            let view_cert_deadline = self.view_cert_deadline();
            let view_cert_timer = async {
                match view_cert_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(view_cert_timer);

            // Biased select: consensus-critical channels are checked FIRST.
            // Without biased, tokio randomly permutes branch order on each poll,
            // causing consensus votes to compete with high-frequency TX events.
            // Under 20K+ TPS, this random scheduling delays R1_collect by 500-1000ms.
            tokio::select! {
                biased;

                // === Priority 1: Safety-critical ===
                _ = &mut timeout => {
                    let view = self.engine.current_view();
                    if view != timeout_view || !self.engine.pacemaker().is_timed_out() {
                        debug!(target: "n42::cl::orchestrator", timeout_view, current_view = view,
                            "ignoring stale pacemaker timer");
                        continue;
                    }
                    counter!("n42_view_timeouts_total").increment(1);
                    self.record_timeout_diag_timeout_triggered(view);
                    warn!(target: "n42::cl::orchestrator", view, "pacemaker timeout, initiating view change");
                    if let Err(e) = self.engine.on_timeout() {
                        error!(target: "n42::cl::orchestrator", view, error = %e, "error handling timeout");
                    }
                    // Recovery: if we're still the leader after a repeat timeout and
                    // no build is in progress, schedule a build retry.
                    // This handles the case where FCU returned SYNCING earlier and
                    // the leader couldn't propose, causing a permanent stall.
                    if self.engine.is_current_leader()
                        && !self.leader_disabled
                        && self.next_build_at.is_none()
                        && self.speculative_build_hash.is_none()
                    {
                        info!(target: "n42::cl::orchestrator", view, "leader timeout recovery: scheduling build retry");
                        self.schedule_build_retry();
                    }
                }

                // === Priority 2: Consensus engine outputs (Vote broadcast, ViewChanged, Decide) ===
                output = self.output_rx.recv() => {
                    match output {
                        Some(engine_output) => self.handle_engine_output(engine_output).await,
                        None => {
                            info!(target: "n42::cl::orchestrator", "engine output channel closed, shutting down orchestrator");
                            break;
                        }
                    }
                }

                // Keep the current view's locally signed R1/R2 vote alive when
                // a collector's direct or gossip receive path was transiently lost.
                _ = &mut vote_resend_timer => {
                    self.resend_pending_vote();
                }

                _ = &mut held_commit_retry_timer => {
                    self.held_commit_retry_at = None;
                    self.retry_held_commit_vote();
                }

                _ = &mut committed_head_timer => {
                    self.committed_head_recheck_at = None;
                    self.committed_head_checked_at = Some(Instant::now());
                    if let Err(error) = self.engine.enter_known_commit() {
                        warn!(target: "n42::cl::committed_head", %error,
                            "the entry on a verified commit failed");
                    }
                    self.ask_for_commit();
                    if let Err(error) = self.engine.recheck_committed_head() {
                        warn!(target: "n42::cl::committed_head", %error,
                            "re-check of the vote held by the committed-head rule failed");
                    }
                    self.fetch_committed_head_gap();
                    self.drive_async_commits().await;
                    self.follow_committed_head().await;
                }

                // A block becomes durable without an event.
                _ = &mut abstention_timer => {
                    self.arrivals.check_at = None;
                    self.engine.recheck_abstention_end();
                }

                // Recovery deadlines are independent of new consensus/network
                // traffic. A quiet stall must still clear and re-drive all
                // request state at its configured deadline.
                _ = &mut sync_request_timer => {
                    self.retry_expired_sync_request();
                }

                _ = &mut h2_v4_fetch_timer => {
                    self.retry_expired_h2_v4_fetches();
                }

                _ = &mut early_block_timer => {
                    self.look_at_early_block().await;
                }

                _ = &mut range_catchup_timer => {
                    self.drive_range_catchup().await;
                }

                _ = &mut view_report_timer => {
                    self.start_view_report_round();
                }

                _ = &mut view_cert_timer => {
                    self.fire_view_cert_ask();
                }

                decoded = self.range_decoded.rx.recv(), if self.range_catchup.is_active() => {
                    if let Some((source, start, reply)) = decoded {
                        self.on_range_reply_decoded(source, start, reply).await;
                    }
                }

                // === Priority 3: Async finalize-FCU completion ===
                finalize_done = async {
                    if self.finalize_done_rx.is_closed() && self.finalize_done_rx.is_empty() {
                        std::future::pending::<Option<FinalizeDone>>().await
                    } else {
                        self.finalize_done_rx.recv().await
                    }
                } => {
                    if let Some((view, block_hash, commit_qc, finalized)) = finalize_done {
                        self.handle_finalize_done(view, block_hash, commit_qc, finalized).await;
                        self.drive_async_commits().await;
                        self.save_consensus_state();
                    }
                }

                commit_execution_timeout = async {
                    if self.commit_execution_timeout_rx.is_closed()
                        && self.commit_execution_timeout_rx.is_empty()
                    {
                        std::future::pending::<Option<CommitExecutionTimeout>>().await
                    } else {
                        self.commit_execution_timeout_rx.recv().await
                    }
                } => {
                    if let Some((view, block_hash)) = commit_execution_timeout {
                        self.handle_commit_execution_timeout(view, block_hash);
                    }
                }

                // === Priority 4: This node's own events: builds, imports, slot timer ===
                // Above the network's messages: a queue that others can keep full must
                // not hold back what this node's own votes and blocks wait for.
                payload_ready = async {
                    if self.block_ready_rx.is_closed() && self.block_ready_rx.is_empty() {
                        std::future::pending::<Option<PayloadBuildReady>>().await
                    } else {
                        self.block_ready_rx.recv().await
                    }
                } => {
                    if let Some(ready) = payload_ready {
                        if ready.kind == ReadyKind::Payload {
                            self.handle_payload_build_ready(ready);
                        } else if ready.kind == ReadyKind::SealCheck {
                            self.handle_seal_check(ready);
                        } else if matches!(
                            ready.kind,
                            ReadyKind::SealConfirmed | ReadyKind::SealAborted
                        ) {
                            self.handle_seal_report(ready);
                        } else {
                            self.build_ahead_on(ready).await;
                        }
                    }
                }

                import_result = async {
                    if self.import_done_rx.is_closed() && self.import_done_rx.is_empty() {
                        std::future::pending::<Option<ImportDone>>().await
                    } else {
                        self.import_done_rx.recv().await
                    }
                } => {
                    if let Some((hash, view, outcome, block_ts)) = import_result {
                        self.handle_import_done(hash, view, outcome, block_ts).await;
                        self.drive_async_commits().await;
                        // Background import completion can advance the
                        // execution-validity guard after the commit-time
                        // snapshot was written. Persist the exact new pair now.
                        self.save_consensus_state();
                    }
                }

                eager_done = async {
                    if self.eager_import_done_rx.is_closed() && self.eager_import_done_rx.is_empty() {
                        std::future::pending::<Option<EagerImportDone>>().await
                    } else {
                        self.eager_import_done_rx.recv().await
                    }
                } => {
                    if let Some((hash, block_ts, parent_hash, block_number, has_staking_target, state_diff)) = eager_done {
                        // Pipeline: import complete — record timing.
                        if let Some(timing) = self.pipeline_timings.get_mut(&hash) {
                            timing.import_complete = Some(Instant::now());
                        }
                        self.handle_eager_import_done(hash, block_ts, parent_hash, block_number, has_staking_target, state_diff).await;
                        // A late eager completion may close a committed Case C
                        // and advance the guard outside handle_block_committed.
                        self.save_consensus_state();
                    }
                }

                ended = self.unnamed.ended_rx.recv() => {
                    if let Some(ended) = ended {
                        self.handle_run_ended(ended);
                    }
                }

                checked = self.deferred_check_rx.recv() => {
                    if let Some(done) = checked {
                        self.handle_deferred_check_report(done);
                    }
                }

                state_diff_ready = async {
                    if self.state_diff_ready_rx.is_closed() && self.state_diff_ready_rx.is_empty() {
                        std::future::pending::<Option<StateDiffReady>>().await
                    } else {
                        self.state_diff_ready_rx.recv().await
                    }
                } => {
                    if let Some((hash, state_diff)) = state_diff_ready {
                        self.handle_state_diff_ready(hash, state_diff);
                    }
                }

                payload_data = async {
                    if self.leader_payload_rx.is_closed() && self.leader_payload_rx.is_empty() {
                        std::future::pending::<Option<(B256, SharedBlockData)>>().await
                    } else {
                        self.leader_payload_rx.recv().await
                    }
                } => {
                    if let Some((hash, data)) = payload_data {
                        self.handle_leader_payload_feedback(hash, data).await;
                    }
                }

                completed_build = async {
                    if self.build_complete_rx.is_closed() && self.build_complete_rx.is_empty() {
                        std::future::pending::<Option<PayloadBuildContext>>().await
                    } else {
                        self.build_complete_rx.recv().await
                    }
                } => {
                    // Payload resolve task finished (success or failure).
                    // A stale task must never clear a newer view's build guard.
                    if let Some(completed) = completed_build {
                        let fallback = self.take_failed_output_build(completed);
                        self.handle_payload_build_complete(completed);
                        if let Some(validated) = fallback {
                            self.build_ahead_on(validated).await;
                        }
                    }
                }

                _ = &mut build_timer => {
                    let slot_ts = self.next_slot_timestamp.take();
                    self.next_build_at = None;

                    if slot_ts.is_none() {
                        // Retry or startup delay: verify we're still the leader before building.
                        if !self.engine.is_current_leader() {
                            debug!(target: "n42::cl::orchestrator", "build timer fired but no longer leader, skipping");
                            continue;
                        }
                        let view = self.engine.current_view();
                        if self.speculative_build_hash.is_some() {
                            debug!(target: "n42::cl::orchestrator", view, "build timer fired but speculative build in progress, skipping");
                            continue;
                        }
                        self.arm_leader_build_timer_as_direct_wait(None);
                        // Check if this is a startup recheck or a regular re-check:
                        // on initial view, we still gate strictly on quorum peers before
                        // attempting first proposal. Profile 1 keeps view 1's anchored
                        // timer (AM46 ruling M1); the other lines restart it.
                        if view <= 1 {
                            self.engine.rearm_startup_recheck_timer(view);
                        }
                        if view <= 1 {
                            info!(
                                target: "n42::cl::orchestrator",
                                "leader build timer reached; checking validator peer quorum"
                            );
                        } else {
                            info!(
                                target: "n42::cl::orchestrator",
                                view,
                                "leader build timer reached; re-checking validator peer quorum"
                            );
                        }
                    } else {
                        info!(target: "n42::cl::orchestrator", slot_timestamp = ?slot_ts, "slot boundary reached, triggering payload build");
                        self.arm_leader_build_timer_as_direct_wait(slot_ts);
                    }

                    self.evaluate_leader_build_wait(slot_ts).await;
                }

                // What had arrived on the data channel, once that of the consensus
                // channel is handled: newer consensus messages must not hold it up.
                () = std::future::ready(()), if self.arrivals.waits_for_data()
                    && !self.net_event_rx.is_empty() =>
                {
                    tokio::task::yield_now().await;
                    if let Ok(event) = self.net_event_rx.try_recv() {
                        self.handle_network_event(event).await;
                    }
                }

                // === Priority 5: Consensus network events (high-priority, dedicated channel) ===
                // Consensus messages (votes, proposals, QCs) are routed to a separate channel
                // so they are never queued behind high-volume TX/BlockData events.
                () = std::future::ready(()), if !self.consensus_backlog.is_empty() => {
                    // This branch is always ready: without a yield other tasks of the
                    // thread would wait for the whole backlog.
                    tokio::task::yield_now().await;
                    let backlog = std::mem::take(&mut self.consensus_backlog);
                    self.handle_consensus_events(backlog).await;
                }

                event = async {
                    match self.consensus_event_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match event {
                        Some(ev) => {
                            let mut events = Vec::with_capacity(CONSENSUS_VOTE_BATCH_MAX);
                            events.push(ev);
                            if let Some(rx) = self.consensus_event_rx.as_mut() {
                                while events.len() < CONSENSUS_VOTE_BATCH_MAX {
                                    match rx.try_recv() {
                                        Ok(event) => events.push(event),
                                        Err(_) => break,
                                    }
                                }
                            }
                            self.handle_consensus_event_batch(events).await;
                        }
                        None => {
                            // Consensus channel closed is not fatal — may be observer mode.
                            self.consensus_event_rx = None;
                            debug!(target: "n42::cl::orchestrator", "consensus event channel closed");
                        }
                    }
                }

                // === Priority 6: Data network events (TX forward, block data, sync, peers) ===
                // Lower priority than consensus — under high TPS these fire thousands of
                // times per second but should never delay vote/proposal processing.
                event = self.net_event_rx.recv() => {
                    match event {
                        Some(ev) => {
                            self.handle_network_event(ev).await;
                        }
                        None => {
                            info!(target: "n42::cl::orchestrator", "network event channel closed, shutting down orchestrator");
                            break;
                        }
                    }
                }

                // === Priority 7: TX forwarding (lowest priority) ===
                // Under high load, TX events fire thousands of times per second.
                // Deferring them ensures consensus votes are never delayed by TX buffering.
                tx_data = async {
                    match self.tx_broadcast_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // TX Forward to Leader: instead of GossipSub broadcast, buffer txs
                    // and forward to the current leader in batches.
                    if let Some(data) = tx_data {
                        self.tx_forward_buffer.push(data);
                    }
                    // Batch-drain up to the configured target before forwarding/importing.
                    if let Some(rx) = self.tx_broadcast_rx.as_mut() {
                        for _ in 1..TX_FORWARD_BATCH_TARGET {
                            match rx.try_recv() {
                                Ok(data) => { self.tx_forward_buffer.push(data); }
                                Err(_) => break,
                            }
                        }
                    }
                    // Flush if buffer is large enough.
                    if self.tx_forward_buffer.len() >= TX_FORWARD_BATCH_TARGET {
                        self.flush_tx_forward_buffer().await;
                    }
                }

                _ = &mut tx_flush_timer => {
                    self.flush_tx_forward_buffer().await;
                }

                // === Priority 8: Admin commands (validator reconfig from RPC) ===
                msg = async {
                    match self.admin_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(cmd) = msg {
                        self.handle_admin_command(cmd);
                    }
                }

            }

            // Eagerly drain all pending consensus engine outputs after each iteration.
            // The consensus engine can emit multiple outputs per event (e.g., Vote +
            // ViewChanged). Processing them immediately avoids waiting for the next
            // select! iteration, which may be delayed by lower-priority branches.
            while !self.halted()
                && let Ok(engine_output) = self.output_rx.try_recv()
            {
                self.handle_engine_output(engine_output).await;
            }
            if self.halted() {
                continue;
            }
            self.release_waiting_bodies().await;
        }

        info!(target: "n42::cl::orchestrator", view = self.engine.current_view(), "orchestrator shutting down, persisting final state");
        self.save_shutdown_state();
    }

    async fn initialize_startup_schedule(&mut self) {
        if !self.engine.is_current_leader() || self.el.is_none() {
            return;
        }

        let warmup_delay = Self::leader_propose_warmup_delay();
        let warmup_delay = if self.quorum_peers_needed() == 0 {
            Duration::ZERO
        } else {
            warmup_delay
        };
        self.begin_leader_build_wait(LeaderBuildWaitMode::Direct, None);
        if warmup_delay.is_zero() {
            info!(
                target: "n42::cl::orchestrator",
                validators = self.engine.validator_count(),
                "leader for view 1, attempting immediate proposal after quorum check"
            );
            self.evaluate_leader_build_wait(None).await;
            return;
        }

        info!(
            target: "n42::cl::orchestrator",
            delay_ms = warmup_delay.as_millis() as u64,
            validators = self.engine.validator_count(),
            needed_quorum_peers = self.quorum_peers_needed(),
            "leader for view 1, waiting for validator quorum (warmup floor)"
        );
        self.leader_build_not_before =
            Some((self.engine.current_view(), Instant::now() + warmup_delay));
        self.schedule_leader_build_recheck(warmup_delay);
        // Profile 1: the start view (view 1, or a restart's view) keeps its
        // anchored deadline (AM46 ruling M1).
        self.engine.extend_startup_warmup(warmup_delay);
    }

    /// Records a pipeline timing entry for a block, with bounded map size.
    fn record_pipeline_timing(&mut self, hash: B256, timing: PipelineTiming) {
        const MAX_PIPELINE_ENTRIES: usize = 32;
        if self.pipeline_timings.len() >= MAX_PIPELINE_ENTRIES {
            // Evict oldest entry (smallest `created` timestamp).
            if let Some(oldest) = self
                .pipeline_timings
                .iter()
                .min_by_key(|(_, t)| t.created)
                .map(|(k, _)| *k)
            {
                self.pipeline_timings.remove(&oldest);
            }
        }
        self.pipeline_timings.insert(hash, timing);
    }

    fn handle_admin_command(&mut self, cmd: crate::consensus_state::AdminCommand) {
        use crate::consensus_state::AdminCommand;
        match cmd {
            AdminCommand::AddValidator { info, reply } => {
                let result = self
                    .engine
                    .propose_add_validator(info)
                    .map_err(|e| e.to_string());
                let _ = reply.send(result);
            }
            AdminCommand::RemoveValidator { address, reply } => {
                let result = self
                    .engine
                    .propose_remove_validator(address)
                    .map_err(|e| e.to_string());
                let _ = reply.send(result);
            }
        }
        // Refresh epoch status so RPC immediately reflects pending changes.
        self.refresh_epoch_status();
    }

    /// Publishes the current epoch/pending/staged state to `SharedConsensusState`
    /// so that `n42_validatorSet` RPC returns up-to-date transition info.
    fn refresh_epoch_status(&self) {
        if let Some(ref state) = self.consensus_state {
            let em = self.engine.epoch_manager();
            let next_count = em.peek_next_set().map_or(0, |s| s.len() as usize);
            state.update_epoch_status(crate::consensus_state::EpochStatus {
                current_epoch: em.current_epoch(),
                pending_changes: em.pending_change_count(),
                staged_next_epoch: em.has_staged_next(),
                next_epoch_validator_count: next_count,
            });
        }
    }

    fn trim_tx_forward_buffer(&mut self, leader_idx: u32, reason: &'static str) {
        if self.tx_forward_buffer.len() > 4096 {
            let excess = self.tx_forward_buffer.len() - 2048;
            self.tx_forward_buffer.drain(..excess);
            counter!("n42_tx_forward_dropped").increment(excess as u64);
            warn!(
                target: "n42::cl::orchestrator",
                leader_idx,
                dropped = excess,
                buffer_len = self.tx_forward_buffer.len(),
                reason,
                "dropped oldest txs from forward buffer"
            );
        }
    }

    /// Broadcasts a consensus message using Rotor relay: send directly to relay nodes,
    /// then always broadcast via GossipSub as safety net.
    fn broadcast_via_rotor(&mut self, msg: n42_primitives::ConsensusMessage) {
        if self.h2_v4_identity.is_some() {
            if let Err(error) = self.broadcast_engine_consensus(msg) {
                error!(target: "n42::interop::h2v4", %error, "H2-v4 proposal broadcast failed");
            }
            return;
        }
        use n42_consensus::rotor::cached_relay_assignment;

        let view = self.engine.current_view();
        let validator_count = self.engine.epoch_manager().current_validator_set().len();
        let leader = self.engine.current_leader_index();
        let assignment = cached_relay_assignment(view, validator_count, leader, 3);

        let mut direct_ok = 0u32;
        let mut direct_fail = 0u32;
        for (relay_idx, _targets) in &assignment.relays {
            if let Some(peer_id) = self.network.validator_peer(*relay_idx) {
                // Fire-and-forget: do NOT await relay sends. Blocking the consensus
                // loop on network I/O causes event starvation under 48K+ load.
                match self.network.send_direct(peer_id, msg.clone()) {
                    Ok(()) => direct_ok += 1,
                    Err(e) => {
                        warn!(
                            target: "n42::cl::rotor",
                            relay = relay_idx,
                            error = %e,
                            "rotor: relay direct send failed"
                        );
                        direct_fail += 1;
                    }
                }
            } else {
                direct_fail += 1;
            }
        }

        // Always broadcast via GossipSub as safety net (non-blocking)
        if let Err(e) = self.network.broadcast_consensus(msg) {
            error!(target: "n42::cl::rotor", error = %e, "rotor: gossipsub fallback failed");
        }

        if direct_ok > 0 {
            counter!("n42_rotor_direct_sends").increment(direct_ok as u64);
        }
        if direct_fail > 0 {
            counter!("n42_rotor_fallback_used").increment(direct_fail as u64);
        }
    }

    fn restore_failed_tx_forward_batch(&mut self, txs: Vec<Vec<u8>>, leader_idx: u32) {
        self.tx_forward_buffer = txs;
        self.trim_tx_forward_buffer(leader_idx, "forward send failure");
    }

    fn should_warn_missing_tx_forward_leader(&mut self, view: u64) -> bool {
        if self.tx_forward_missing_leader_warned_view == Some(view) {
            return false;
        }
        self.tx_forward_missing_leader_warned_view = Some(view);
        true
    }

    /// Flush buffered txs to the current leader via the tx_forward protocol.
    async fn flush_tx_forward_buffer(&mut self) {
        if self.tx_forward_buffer.is_empty() {
            return;
        }

        // N42_DISABLE_TX_FORWARD=1: keep txs in local pool only (for sync ingest benchmarks).
        // Txs are still accepted into the local pool but never forwarded to leader.
        static DISABLE_TX_FORWARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let disabled = *DISABLE_TX_FORWARD.get_or_init(|| {
            std::env::var("N42_DISABLE_TX_FORWARD")
                .map(|v| v == "1")
                .unwrap_or(false)
        });
        // An H2-v4 participant shares its fleet's transaction topic: every
        // buffered transaction came from the local pool's pending listener,
        // so it is already pooled here (and sealed when this node leads); the
        // topic carries it to every other member, gov5 leaders included, who
        // do not speak tx_forward. This replaces forwarding, so nothing goes
        // out twice; it also covers Profile 1 without PeerId bindings.
        if !disabled && self.h2_v4_identity.is_some() {
            self.tx_forward_missing_leader_warned_view = None;
            let txs = std::mem::take(&mut self.tx_forward_buffer);
            let count = txs.len();
            match self.network.publish_gov5_transactions(txs) {
                Ok(()) => {
                    counter!("n42_gov5_tx_gossip_batches").increment(1);
                    counter!("n42_gov5_tx_gossip_txs").increment(count as u64);
                }
                Err(error) => {
                    warn!(target: "n42::cl::orchestrator", count, error = %error, "failed to hand transactions to the gov5 topic");
                }
            }
            return;
        }

        // Profile 1 without PeerId bindings: no transport id is known to be
        // the leader's, so transactions stay in the local pool and this node
        // includes them when it leads.
        if disabled || self.unbound_validator_peers {
            self.tx_forward_missing_leader_warned_view = None;
            // Feed all buffered txs into local pool and return (no forwarding).
            let txs = std::mem::take(&mut self.tx_forward_buffer);
            if self.tx_import_tx.is_some() {
                self.enqueue_tx_import_batch(txs, "tx forward disabled")
                    .await;
            }
            return;
        }

        let leader_idx = self.engine.current_leader_index();
        let validator_peers = self.network.all_validator_peers();

        // If we are the leader, feed txs directly into the local pool.
        if self.engine.is_current_leader() {
            self.tx_forward_missing_leader_warned_view = None;
            let txs = std::mem::take(&mut self.tx_forward_buffer);
            let count = txs.len();
            if self.tx_import_tx.is_some() {
                self.enqueue_tx_import_batch(txs, "leader local tx import")
                    .await;
            }
            counter!("n42_tx_forward_local").increment(count as u64);
            return;
        }

        // Find the leader's PeerId.
        let leader_peer = validator_peers
            .iter()
            .find(|(idx, _)| *idx == leader_idx)
            .map(|(_, pid)| *pid);

        match leader_peer {
            Some(peer) => {
                self.tx_forward_missing_leader_warned_view = None;
                let txs = std::mem::take(&mut self.tx_forward_buffer);
                let count = txs.len();
                debug!(target: "n42::cl::orchestrator", count, leader_idx, %peer, "flushing tx forward buffer to leader");
                match self.network.forward_tx_batch(peer, txs.clone()) {
                    Ok(()) => {
                        counter!("n42_tx_forward_batches").increment(1);
                        counter!("n42_tx_forward_txs").increment(count as u64);
                    }
                    Err(error) => {
                        self.restore_failed_tx_forward_batch(txs, leader_idx);
                        warn!(
                            target: "n42::cl::orchestrator",
                            leader_idx,
                            %peer,
                            count,
                            error = %error,
                            "failed to forward tx batch to leader"
                        );
                    }
                }
            }
            None => {
                // Leader not connected yet — fall back to keeping in buffer.
                // If buffer grows too large, drop oldest to prevent memory bloat.
                let buf_len = self.tx_forward_buffer.len();
                let view = self.engine.current_view();
                if self.should_warn_missing_tx_forward_leader(view) {
                    warn!(target: "n42::cl::orchestrator", view, leader_idx, buf_len, peers = validator_peers.len(), "leader peer not found for tx forward");
                }
                self.trim_tx_forward_buffer(leader_idx, "leader peer not found");
            }
        }
    }

    async fn handle_consensus_event_batch(&mut self, events: Vec<NetworkEvent>) {
        let events = events
            .into_iter()
            .filter_map(|event| match event {
                NetworkEvent::Gov5H2Message { source, message } => {
                    let Some(identity) = self.h2_v4_identity else {
                        return Some(NetworkEvent::Gov5H2Message { source, message });
                    };
                    let envelope = n42_network::h2_v4::H2V4Envelope {
                        identity,
                        changes_hash: B256::ZERO,
                        message: *message,
                    };
                    match n42_network::consensus_from_h2_v4(envelope) {
                        Ok(message) => {
                            counter!(
                                "n42_h2_v4_participant_received_total",
                                "transport" => "gov5"
                            )
                            .increment(1);
                            Some(NetworkEvent::ConsensusMessage {
                                source,
                                message: Box::new(message),
                            })
                        }
                        Err(error) => {
                            counter!(
                                "n42_h2_v4_participant_rejected_total",
                                "reason" => "gov5_conversion"
                            )
                            .increment(1);
                            if let Some(suppressed) = rejected_message_log_due("gov5_conversion") {
                                warn!(target: "n42::interop::h2v4", %source, %error, suppressed,
                                    "rejected canonical Gov5 participant message (at most one line per 10 s; suppressed = lines skipped since the last)");
                            }
                            None
                        }
                    }
                }
                NetworkEvent::H2V4Message { source, envelope } => {
                    let Some(identity) = self.h2_v4_identity else {
                        return Some(NetworkEvent::H2V4Message { source, envelope });
                    };
                    if envelope.identity != identity {
                        counter!("n42_h2_v4_participant_rejected_total", "reason" => "identity")
                            .increment(1);
                        return None;
                    }
                    match n42_network::consensus_from_h2_v4(*envelope) {
                        Ok(message) => {
                            counter!("n42_h2_v4_participant_received_total").increment(1);
                            Some(NetworkEvent::ConsensusMessage {
                                source,
                                message: Box::new(message),
                            })
                        }
                        Err(error) => {
                            counter!("n42_h2_v4_participant_rejected_total", "reason" => "conversion")
                                .increment(1);
                            if let Some(suppressed) = rejected_message_log_due("conversion") {
                                warn!(target: "n42::interop::h2v4", %source, %error, suppressed,
                                    "rejected H2-v4 participant message (at most one line per 10 s; suppressed = lines skipped since the last)");
                            }
                            None
                        }
                    }
                }
                other => Some(other),
            })
            .collect::<Vec<_>>();
        if events.is_empty() {
            return;
        }
        let current_view = self.engine.current_view();
        let mut positions = Vec::new();
        let mut messages = Vec::new();
        for (position, event) in events.iter().enumerate() {
            let NetworkEvent::ConsensusMessage { message, .. } = event else {
                continue;
            };
            let eligible = matches!(
                message.as_ref(),
                n42_primitives::ConsensusMessage::Vote(vote) if vote.view == current_view
            ) || matches!(
                message.as_ref(),
                n42_primitives::ConsensusMessage::CommitVote(vote) if vote.view == current_view
            );
            if eligible {
                positions.push(position);
                messages.push(message.as_ref().clone());
            }
        }

        if messages.len() < 2 {
            let events = events.into_iter().map(|event| (event, None)).collect();
            self.handle_consensus_events(events).await;
            return;
        }

        let verify_started = std::time::Instant::now();
        let authenticated = self.engine.authenticate_vote_batch(messages);
        histogram!("n42_consensus_vote_batch_size").record(authenticated.len() as f64);
        histogram!("n42_consensus_vote_batch_verify_ms")
            .record(verify_started.elapsed().as_secs_f64() * 1000.0);

        let mut hints: Vec<Option<Option<AuthenticatedConsensusMessage>>> =
            (0..events.len()).map(|_| None).collect();
        for (position, authenticated) in positions.into_iter().zip(authenticated) {
            hints[position] = Some(authenticated);
        }

        self.handle_consensus_events(events.into_iter().zip(hints).collect())
            .await;
    }

    /// Handles `events` in order for at most [`CONSENSUS_STEP`]; the rest
    /// waits in the backlog, ahead of newer messages, while the event loop
    /// looks at the timers, the engine's outputs and this node's own
    /// completions.
    async fn handle_consensus_events(&mut self, mut events: ConsensusBacklog) {
        let started = Instant::now();
        while let Some((event, hint)) = events.pop_front() {
            self.handle_network_event_with_auth(event, hint).await;
            if started.elapsed() >= CONSENSUS_STEP {
                break;
            }
        }
        if !events.is_empty() {
            counter!("n42_consensus_step_cut_total").increment(1);
        }
        self.consensus_backlog = events;
        self.drain_h2_v4_bound_blocks().await;
    }

    /// A consensus message from gossip or a direct stream, through the
    /// orchestrator's checks (view-jump throttle, batch authentication,
    /// validator-peer promotion) into the engine, then
    /// [`Self::finish_consensus_input`]. Returns the engine's result, or
    /// `None` when the message was dropped before the engine. The TC-gap
    /// client hands the QCs of `/rpc/view_cert/1` replies to this path.
    pub(super) async fn process_consensus_message(
        &mut self,
        source: PeerId,
        message: Box<n42_primitives::ConsensusMessage>,
        preauthenticated: Option<Option<AuthenticatedConsensusMessage>>,
    ) -> Option<Result<(), n42_consensus::N42ConsensusError>> {
        counter!("n42_consensus_messages_received").increment(1);
        use n42_primitives::ConsensusMessage as CM;
        let msg_type = match message.as_ref() {
            CM::Proposal(_) => "Proposal",
            CM::Vote(_) => "Vote",
            CM::CommitVote(_) => "CommitVote",
            CM::Timeout(_) => "Timeout",
            CM::NewView(_) => "NewView",
            CM::Decide(_) => "Decide",
            _ => "Other",
        };

        // Rate-limit messages that would force the engine into the BLS-heavy
        // QC view-jump path. We bypass Decide / NewView (they own their view
        // logic and are cheaper to verify) and Timeout within the buffer
        // window. Anything else more than FUTURE_VIEW_WINDOW ahead must
        // consume a token from this peer's bucket or be dropped.
        let needs_view_jump = !matches!(message.as_ref(), CM::Decide(_) | CM::NewView(_))
            && message.view()
                > self
                    .engine
                    .current_view()
                    .saturating_add(FUTURE_VIEW_WINDOW);
        // An abstaining engine must see all that has arrived.
        let throttled = needs_view_jump && !self.engine.is_abstaining();
        if throttled && !self.view_jump_throttle.try_consume(source) {
            counter!("n42_view_jump_throttled_total").increment(1);
            debug!(
                target: "n42::cl::orchestrator",
                %source,
                msg_type,
                msg_view = message.view(),
                current_view = self.engine.current_view(),
                "view-jump message rate-limited"
            );
            return None;
        }

        let authenticated = match preauthenticated {
            Some(Some(authenticated)) => Some(authenticated),
            // CommitVote's signature domain includes proposal-derived
            // validator_changes_hash. Batch verification happens before
            // earlier events in this drain are dispatched, so a failed
            // precheck can become valid after an earlier Proposal fills
            // the cache. Re-run the canonical individual check in that
            // case; Vote has no mutable domain and can be dropped here.
            Some(None) if matches!(message.as_ref(), CM::CommitVote(_)) => {
                counter!("n42_consensus_commit_vote_batch_domain_fallback_total").increment(1);
                None
            }
            Some(None) => {
                counter!("n42_consensus_vote_batch_invalid_total").increment(1);
                debug!(
                    target: "n42::cl::orchestrator",
                    %source,
                    msg_type,
                    "dropping vote rejected by batch signature verification"
                );
                return None;
            }
            None => None,
        };
        let validator_index = authenticated
            .as_ref()
            .map(AuthenticatedConsensusMessage::signer)
            .or_else(|| self.engine.authenticated_signer(message.as_ref()));
        if let Some(validator_index) = validator_index
            && let Err(error) = self
                .network
                .authenticate_validator_peer_reliable(source, validator_index)
                .await
        {
            debug!(
                target: "n42::cl::orchestrator",
                %source,
                validator_index,
                error = %error,
                "failed to promote authenticated validator peer"
            );
        }
        // Save the message view before process_event consumes it via *message.
        let msg_view = message.view();
        // A body hash becomes eligible for execution only after the H2
        // state machine has authenticated and accepted the corresponding
        // message. Merely decoding a chain-bound envelope is not
        // authentication: any connected peer can publish one.
        //
        // N1: bind only what the engine itself verified while processing
        // this message (a proposer signature, or a QC whose aggregate
        // signature verified), never every hash the message names. A
        // stale message is dropped by the engine without verification,
        // so a QC it carries must not reach the block pull. A recovering
        // node that receives only a far-future Timeout/NewView/PrepareQC
        // first still gets that message's QC: the QC jump verifies it.
        // Bindings verified during other events (a buffered message
        // replayed on a timer-driven view change) are taken here too.
        debug!(target: "n42::cl::orchestrator", msg_type, view = self.engine.current_view(), "processing consensus message");
        let result = match authenticated {
            Some(authenticated) => self.engine.process_authenticated_message(authenticated),
            None => self
                .engine
                .process_event(n42_consensus::ConsensusEvent::Message(*message)),
        };
        self.finish_consensus_input(source, msg_view, &result).await;
        Some(result)
    }

    /// After the engine processed a consensus input from `source`: binds
    /// and fetches the blocks the engine verified, releases bound bodies,
    /// and logs a refusal (a bitmap mismatch triggers a sync). Shared by
    /// gossiped messages and by `/rpc/view_cert/1` certificates.
    pub(super) async fn finish_consensus_input(
        &mut self,
        source: PeerId,
        msg_view: u64,
        result: &Result<(), n42_consensus::N42ConsensusError>,
    ) {
        // Every entry is authenticated by the engine's own check, so
        // it is bound even when the message as a whole was refused
        // later (a verified QC in a proposal refused for safety).
        self.take_blocks_named_by_the_engine(Some(source));
        match result {
            Ok(()) => {
                // Release a body as soon as its authenticating message is
                // accepted, before later Proposal/QC/Decide events in the
                // same drained batch can commit descendants ahead of it.
                self.drain_h2_v4_bound_blocks().await;
            }
            Err(e) => {
                if matches!(e, n42_consensus::N42ConsensusError::SafetyViolation { .. }) {
                    debug!(target: "n42::cl::orchestrator", error = %e, "benign safety check (QC ordering race)");
                } else {
                    warn!(target: "n42::cl::orchestrator", error = %e, "error processing consensus message");
                    // Bitmap length mismatch means the peer used a different epoch's
                    // validator set to sign the QC/TC — our epoch state has diverged.
                    // Trigger sync so we can recover the missing epoch transition.
                    let is_bitmap_mismatch = matches!(
                        &e,
                        n42_consensus::N42ConsensusError::InvalidQC { reason, .. }
                            if reason.contains("bitmap length mismatch")
                    ) || matches!(
                        &e,
                        n42_consensus::N42ConsensusError::InvalidTC { reason, .. }
                            if reason.contains("bitmap length mismatch")
                    );
                    if is_bitmap_mismatch {
                        let local_view = self.engine.current_view();
                        warn!(
                            target: "n42::cl::orchestrator",
                            current_view = local_view,
                            msg_view,
                            "epoch state divergence detected (bitmap mismatch) — triggering sync"
                        );
                        // Sync from two epochs back up to the message's view so we
                        // capture the validator-change block that caused the mismatch.
                        // Using msg_view (not local_view) as the target is critical:
                        // when local_view=0 and msg_view=45, initiate_sync(0,0) would
                        // produce an invalid from_view=1 > to_view=0 request that the
                        // peer rejects silently, leaving the node permanently stuck.
                        let epoch_len = self.engine.epoch_manager().epoch_length().max(1);
                        let from = local_view.saturating_sub(epoch_len * 2);
                        let target = msg_view.max(local_view);
                        self.initiate_sync(from, target);
                    }
                }
            }
        }
    }

    async fn handle_network_event(&mut self, event: NetworkEvent) {
        self.handle_network_event_with_auth(event, None).await;
    }

    async fn handle_network_event_with_auth(
        &mut self,
        event: NetworkEvent,
        preauthenticated: Option<Option<AuthenticatedConsensusMessage>>,
    ) {
        match event {
            NetworkEvent::ConsensusMessage { source, message } => {
                // AM42: checked against the delivered set when this event is
                // handled (not when the batch is prefiltered), so an earlier
                // copy in the same batch, from either gossip topic or rpc,
                // holds this one back; a Timeout the engine keeps fills it.
                let timeout_key = self.consensus_msg_timeout_key(&message);
                if self.consensus_msg_gossip_redelivery(timeout_key) {
                    return;
                }
                let result = self
                    .process_consensus_message(source, message, preauthenticated)
                    .await;
                self.consensus_msg_note_kept(timeout_key, &result);
            }
            event @ NetworkEvent::ConsensusMsgTimeout { .. } => {
                self.handle_consensus_msg_timeout(event).await;
            }
            NetworkEvent::PeerConnected(peer_id) => {
                info!(target: "n42::cl::orchestrator", %peer_id, "consensus peer connected");
                self.connected_peers.insert(peer_id);
                gauge!("n42_connected_peers").set(self.connected_peers.len() as f64);
                // TC gap R3(a): a member's connection is up in the start view.
                self.view_cert_on_peer_connected(peer_id);

                // A restart can recover a far-newer locked/commit QC while its
                // execution head is intentionally still behind. No fresh
                // Proposal/Decide is guaranteed to arrive immediately (the
                // recovering validator may itself be the current leader), so
                // seed authenticated ancestry fetches directly from the
                // persisted certificates as soon as a Gov5 peer is available.
                if self.h2_v4_identity.is_some() {
                    let recovery_anchors = [
                        self.engine.locked_qc().clone(),
                        self.engine.last_committed_qc().clone(),
                    ];
                    for qc in recovery_anchors {
                        // AM50 (PR #170 second review, LOW-C): a QC
                        // unverified at restore seeds no ancestry fetch.
                        if qc.view == 0
                            || self.engine.unverified_at_restore(&qc)
                            || qc.block_hash == B256::ZERO
                            || qc.block_hash == self.head_block_hash
                        {
                            continue;
                        }
                        self.remember_h2_v4_block_view(qc.block_hash, qc.view);
                        self.unnamed.note_certified(qc.block_hash);
                        self.request_h2_v4_gov5_block(peer_id, qc.block_hash);
                    }
                    self.fetch_withheld_block();
                    self.fetch_committed_head_gap();
                    self.ask_for_commit();
                }

                if self.pending_leader_build_mode_for_current_view().is_some() {
                    let slot_timestamp = self.next_slot_timestamp;
                    self.evaluate_leader_build_wait(slot_timestamp).await;
                }
            }
            NetworkEvent::PeerDisconnected(peer_id) => {
                warn!(target: "n42::cl::orchestrator", %peer_id, "consensus peer disconnected");
                self.connected_peers.remove(&peer_id);
                self.view_jump_throttle.forget(&peer_id);
                self.range_catchup.peer_disconnected(&peer_id);
                gauge!("n42_connected_peers").set(self.connected_peers.len() as f64);

                if self.pending_leader_build_mode_for_current_view().is_some() {
                    self.schedule_leader_build_recheck(Self::leader_quorum_recheck_delay());
                }
            }
            NetworkEvent::BlockAnnouncement { source, data } => {
                tracing::debug!(target: "n42::cl::orchestrator", %source, bytes = data.len(), "received block data broadcast");
                self.handle_pushed_block_data(data.into_vec()).await;
            }
            NetworkEvent::Gov5Block { source, rlp } if self.h2_v4_identity.is_some() => {
                self.handle_h2_v4_gov5_block(source, rlp.into_vec(), None)
                    .await;
            }
            NetworkEvent::Gov5BlockFetched {
                source,
                requested_hash,
                rlp,
            } if self.h2_v4_identity.is_some() => {
                self.handle_h2_v4_gov5_block(source, rlp.into_vec(), Some(requested_hash))
                    .await;
            }
            NetworkEvent::Gov5BlockFetchFailed {
                source,
                block_hash,
                error,
                permanent,
                wrong_body,
            } if self.h2_v4_identity.is_some() => {
                self.h2_v4_fetch_requested_at.remove(&block_hash);
                if permanent {
                    // A verdict about content the hash commits to: every peer
                    // would serve bytes that decode the same way, so rotating
                    // the fan-out only repeats it.
                    warn!(
                        target: "n42::interop::h2v4",
                        %source,
                        %block_hash,
                        %error,
                        "gov5 block rejected on content; retiring the fetch"
                    );
                    counter!("n42_gov5_block_rejected_permanent_total").increment(1);
                    self.h2_v4_fetch_failed_peers.remove(&block_hash);
                    self.remember_h2_v4_fetch_fulfilled(block_hash, Instant::now());
                    return;
                }
                let now = Instant::now();
                if wrong_body {
                    self.h2_v4_wrong_body_at
                        .retain(|_, at| now.saturating_duration_since(*at) <= FAULT_WINDOW);
                    if self.h2_v4_wrong_body_at.len() < MAX_WRONG_BODY_PEERS {
                        self.h2_v4_wrong_body_at.insert(source, now);
                    }
                }
                // In every round the next peer is asked at once, each once. When
                // none is left the hash backs off as below, and a new round
                // begins.
                let asked = self.h2_v4_fetch_failed_peers.get(&block_hash);
                let at_once = self.connected_peers.iter().any(|peer| {
                    *peer != source && asked.is_none_or(|(_, asked)| !asked.contains(peer))
                });
                // Back off this hash: the retry below is parked until the
                // delay (250 ms doubling to 30 s) ends, and only the first
                // failure and every power of two warn.
                let (retry_in, failures) = if at_once {
                    (
                        Duration::ZERO,
                        self.h2_v4_fetch_backoff.failures(&block_hash),
                    )
                } else {
                    counter!("n42_h2_v4_block_fetch_backoffs_total").increment(1);
                    self.h2_v4_fetch_backoff.record_failure(block_hash, now)
                };
                if at_once {
                    if wrong_body {
                        counter!("n42_h2_v4_block_fetch_wrong_body_total").increment(1);
                    }
                    debug!(target: "n42::interop::h2v4", %source, %block_hash, %error, wrong_body, "a peer did not serve the block; asking the next one");
                } else if crate::fetch_backoff::FetchBackoff::<B256, (PeerId, bool)>::should_warn(
                    failures,
                ) {
                    warn!(
                        target: "n42::interop::h2v4",
                        %source,
                        %block_hash,
                        %error,
                        failures,
                        retry_in_ms = retry_in.as_millis() as u64,
                        "H2-authenticated gov5 block fetch failed"
                    );
                } else {
                    debug!(
                        target: "n42::interop::h2v4",
                        %source,
                        %block_hash,
                        %error,
                        failures,
                        retry_in_ms = retry_in.as_millis() as u64,
                        "H2-authenticated gov5 block fetch failed"
                    );
                }
                let attempted = {
                    let entry = self
                        .h2_v4_fetch_failed_peers
                        .entry(block_hash)
                        .or_insert_with(|| (now, HashSet::new()));
                    if now.duration_since(entry.0) >= H2_V4_FETCH_RETRY_ROUND {
                        entry.0 = now;
                        entry.1.clear();
                    }
                    entry.1.insert(source);
                    entry.1.clone()
                };
                while self.h2_v4_fetch_failed_peers.len() > 2048 {
                    self.h2_v4_fetch_failed_peers.pop_first();
                }
                let mut retry_peer = self.next_fetch_peer(Some(&attempted), now);
                if retry_peer.is_none() {
                    if let Some(entry) = self.h2_v4_fetch_failed_peers.get_mut(&block_hash) {
                        entry.0 = now;
                        entry.1.clear();
                    }
                    retry_peer = self.next_fetch_peer(None, now);
                }
                if let Some(retry_peer) = retry_peer {
                    counter!("n42_h2_v4_block_fetch_retries_total").increment(1);
                    debug!(
                        target: "n42::interop::h2v4",
                        failed_peer = %source,
                        %retry_peer,
                        %block_hash,
                        attempted = attempted.len(),
                        "retrying authenticated Gov5 block fetch with another peer"
                    );
                    self.request_h2_v4_gov5_block(retry_peer, block_hash);
                } else {
                    warn!(
                        target: "n42::interop::h2v4",
                        %block_hash,
                        attempted = attempted.len(),
                        "authenticated Gov5 block fetch exhausted connected peers for this retry round"
                    );
                }
            }
            NetworkEvent::TransactionReceived { source: _, data } => {
                self.enqueue_tx_import(data, "p2p transaction received")
                    .await;
            }
            NetworkEvent::Gov5TransactionsReceived { source: _, txs } => {
                // Into the local pool like eth_sendRawTransaction; the pool
                // rejects what is invalid. The bridge marks these hashes as
                // imported, so they are never published back to the topic.
                let count = txs.len();
                self.enqueue_tx_import_batch(txs, "gov5 transaction gossip received")
                    .await;
                counter!("n42_gov5_tx_gossip_imported").increment(count as u64);
            }
            NetworkEvent::TxForwardReceived { source: _, txs } => {
                // Leader receives forwarded txs from validators — feed into local pool.
                let count = txs.len();
                self.enqueue_tx_import_batch(txs, "validator tx forward received")
                    .await;
                counter!("n42_tx_forward_imported").increment(count as u64);
            }
            NetworkEvent::TxForwardCreditUpdate { .. } => {
                // Reserved for future credit-based flow control.
            }
            NetworkEvent::SyncRequest {
                peer,
                request_id,
                request,
            } => {
                self.handle_sync_request(peer, request_id, request).await;
            }
            NetworkEvent::SyncResponse { peer, response } => {
                self.handle_sync_response(peer, response).await;
            }
            NetworkEvent::SyncRequestFailed {
                peer,
                error,
                unsupported_protocol,
            } => {
                if unsupported_protocol {
                    warn!(target: "n42::cl::orchestrator", %peer, %error, "peer does not speak N42 state-sync");
                } else {
                    warn!(target: "n42::cl::orchestrator", %peer, %error, "sync request failed");
                }
                if self.sync_requested_peers.remove(&peer) && self.sync_requested_peers.is_empty() {
                    self.sync_in_flight = false;
                    self.sync_started_at = None;
                    self.sync_request_range = None;
                }
            }
            NetworkEvent::OwnOtherBlock(heard) => {
                self.engine.note_own_other_block(*heard);
            }
            NetworkEvent::OwnSignedView { view, new_view } => {
                self.engine.note_own_signed_view(view);
                self.engine.note_own_new_view(new_view);
            }
            NetworkEvent::ArrivalsHandedUp {
                ticket,
                data,
                all_checked,
                own_checked,
            } => self.note_arrivals_handed_up(ticket, data, all_checked, own_checked),
            NetworkEvent::BlobSidecarReceived { source: _, data } => {
                self.handle_blob_sidecar(data);
            }
            NetworkEvent::Gov5PeerStatus { peer, height } => {
                self.note_range_peer_status(peer, height);
            }
            NetworkEvent::Gov5RangeResponse {
                source,
                start,
                outcome,
                ..
            } => {
                self.handle_range_reply(source, start, outcome).await;
            }
            NetworkEvent::Gov5CommitQcResponse {
                source,
                request,
                outcome,
            } => {
                self.handle_commit_qc_reply(source, request, outcome);
            }
            NetworkEvent::ViewReportRequest {
                peer,
                request_id,
                nonce,
            } => {
                self.handle_view_report_request(peer, request_id, nonce);
            }
            NetworkEvent::ViewReportResponse {
                peer,
                nonce,
                outcome,
            } => {
                self.handle_view_report_response(peer, nonce, outcome);
            }
            NetworkEvent::ViewCertRequest {
                peer,
                request_id,
                view,
            } => {
                self.handle_view_cert_request(peer, request_id, view);
            }
            NetworkEvent::ViewCertResponse {
                peer,
                view,
                outcome,
            } => {
                self.handle_view_cert_response(peer, view, outcome).await;
            }
            _ => {
                // Verification receipts are handled by dedicated subsystems.
            }
        }
    }
}

/// [`ConsensusOrchestrator::publish_ahead_of_forkchoice`] for a task that
/// holds only the handle.
pub(super) fn publish_ahead_of_forkchoice(
    handle: Option<&crate::committed_head::CommittedHeadHandle>,
    hash: B256,
    view: u64,
    validated_view: u64,
) {
    if let Some(handle) = handle
        && handle.is_decided()
        && hash != B256::ZERO
        && view >= validated_view
        // A background import holds the validated view of its start; a later
        // block may have been published since.
        && handle.current().is_none_or(|head| view >= head.view)
    {
        handle.publish(crate::committed_head::CommittedHead { hash, view });
    }
}

/// Removes the stored copy of a CP1 next block (absent is fine).
fn remove_cp1_next_block_copy(path: &std::path::Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            warn!(target: "n42::cl::orchestrator", path = %path.display(), %error,
                "could not remove the stored CP1 next block");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{
        Block, BlockBody, Header, TxEnvelope, proofs::calculate_transaction_root,
    };
    use alloy_primitives::{Address, B256, Bloom, Bytes, U256};
    use alloy_rpc_types_engine::{
        ExecutionData, ExecutionPayload, ExecutionPayloadSidecar, ExecutionPayloadV1,
        ForkchoiceState, ForkchoiceUpdated, PayloadAttributes, PayloadId, PayloadStatus,
        PayloadStatusEnum,
    };
    use libp2p::identity::Keypair;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use n42_chainspec::ValidatorInfo;
    use n42_consensus::{ConsensusEngine, EpochManager, ValidatorSet};
    use n42_network::{NetworkCommand, NetworkHandle};
    use n42_primitives::consensus::ValidatorChange;
    use n42_primitives::{
        BlsSecretKey, ConsensusMessage, Proposal, QuorumCertificate, TimeoutMessage, Vote,
    };
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::Duration;

    #[test]
    fn direct_block_header_requires_canonical_matching_hash() {
        let (hash, block_rlp) = test_gov5_block_rlp(B256::ZERO, 1, 1);
        let decoded = n42_network::decode_gov5_block_rlp(&block_rlp).unwrap();
        assert_eq!(decoded.block_hash, hash);
        let raw = n42_consensus::gov5_native_header_rlp(&hash).unwrap();
        assert!(remember_direct_native_header(hash, &raw));
        assert!(!remember_direct_native_header(
            B256::repeat_byte(0x42),
            &raw
        ));
        assert!(!remember_direct_native_header(hash, &[0xc0]));
    }

    fn test_gov5_block_rlp(parent_hash: B256, number: u64, view: u64) -> (B256, Vec<u8>) {
        let mut extra_data = Vec::with_capacity(12);
        extra_data.extend_from_slice(b"N42H");
        extra_data.extend_from_slice(&view.to_le_bytes());
        let block = Block::<TxEnvelope> {
            header: Header {
                parent_hash,
                ommers_hash: B256::ZERO,
                transactions_root: calculate_transaction_root::<TxEnvelope>(&[]),
                number,
                base_fee_per_gas: Some(0),
                extra_data: extra_data.into(),
                ..Default::default()
            },
            body: BlockBody::default(),
        };
        let block_hash = block.header.hash_slow();
        let execution = ExecutionData::from_block_unchecked(block_hash, &block);
        let rlp =
            n42_network::encode_gov5_block_rlp(&execution).expect("test Gov5 block must encode");
        (block_hash, rlp)
    }

    type MockTxForward = (n42_network::PeerId, Vec<Vec<u8>>);

    #[derive(Clone, Default)]
    struct MockConsensusNetwork {
        peers: Arc<RwLock<HashMap<u32, n42_network::PeerId>>>,
        broadcasts: Arc<Mutex<Vec<n42_primitives::ConsensusMessage>>>,
        h2_v4_broadcasts: Arc<Mutex<Vec<n42_network::h2_v4::H2V4Envelope>>>,
        direct_messages: Arc<Mutex<Vec<(n42_network::PeerId, n42_primitives::ConsensusMessage)>>>,
        /// Every block hash asked of a peer.
        gov5_fetches: Arc<Mutex<Vec<B256>>>,
        /// As the network's own note: a delivered hash is not asked for.
        gov5_delivered: Arc<Mutex<std::collections::HashSet<B256>>>,
        /// The lane of the fetch commands takes nothing.
        gov5_lane_full: Arc<Mutex<bool>>,
        cancelled_gov5_fetches: Arc<Mutex<Vec<B256>>>,
        range_requests: Arc<Mutex<Vec<(n42_network::PeerId, u64, u64)>>>,
        forwarded_tx_batches: Arc<Mutex<Vec<MockTxForward>>>,
        gov5_tx_publishes: Arc<Mutex<Vec<Vec<Vec<u8>>>>>,
        /// Every copy of a block body that left the node, by path.
        block_publishes: Arc<Mutex<Vec<&'static str>>>,
        /// TC gap: `(peer, view)` of each view-cert request sent.
        view_cert_requests: Arc<Mutex<Vec<(n42_network::PeerId, u64)>>>,
        /// TC gap: each view-cert answer, by request id.
        view_cert_responses:
            Arc<Mutex<Vec<(u64, n42_network::view_cert::ViewCertResponse)>>>,
        /// TC gap: each view-cert penalty.
        view_cert_penalties: Arc<Mutex<Vec<(n42_network::PeerId, &'static str)>>>,
        /// TC gap: the committee size last given for the global limit.
        view_cert_committee: Arc<Mutex<usize>>,
        /// AM42 transport: envelopes sent, the base and key count last set.
        consensus_msgs: Arc<Mutex<Vec<n42_network::h2_v4::H2V4Envelope>>>,
        consensus_msg_base_eff: Arc<Mutex<Option<Duration>>>,
        consensus_msg_keys: Arc<Mutex<usize>>,
        consensus_msg_key_list: Arc<Mutex<Vec<n42_primitives::BlsPublicKey>>>,
    }

    impl MockConsensusNetwork {
        fn with_peers(peers: Vec<(u32, n42_network::PeerId)>) -> Self {
            let peer_map = peers.into_iter().collect::<HashMap<_, _>>();
            Self {
                peers: Arc::new(RwLock::new(peer_map)),
                ..Self::default()
            }
        }

        fn broadcasts(&self) -> Vec<n42_primitives::ConsensusMessage> {
            self.broadcasts
                .lock()
                .expect("mock broadcasts lock")
                .clone()
        }

        fn direct_messages(&self) -> Vec<(n42_network::PeerId, n42_primitives::ConsensusMessage)> {
            self.direct_messages
                .lock()
                .expect("mock direct messages lock")
                .clone()
        }

        fn h2_v4_broadcasts(&self) -> Vec<n42_network::h2_v4::H2V4Envelope> {
            self.h2_v4_broadcasts
                .lock()
                .expect("mock H2-v4 broadcasts lock")
                .clone()
        }

        fn take_view_cert_requests(&self) -> Vec<(n42_network::PeerId, u64)> {
            std::mem::take(&mut *self.view_cert_requests.lock().expect("lock"))
        }

        fn take_view_cert_responses(&self) -> Vec<(u64, n42_network::view_cert::ViewCertResponse)> {
            std::mem::take(&mut *self.view_cert_responses.lock().expect("lock"))
        }

        fn take_view_cert_penalties(&self) -> Vec<(n42_network::PeerId, &'static str)> {
            std::mem::take(&mut *self.view_cert_penalties.lock().expect("lock"))
        }
    }

    #[derive(Clone)]
    struct MockExecutionLayer {
        new_payload_statuses: Arc<Mutex<VecDeque<PayloadStatusEnum>>>,
        fcu_statuses: Arc<Mutex<VecDeque<PayloadStatusEnum>>>,
        build_parents: Arc<Mutex<Vec<B256>>>,
        /// The timestamp of every build's payload attributes.
        build_timestamps: Arc<Mutex<Vec<u64>>>,
        build_forkchoices: Arc<Mutex<Vec<(B256, B256, B256)>>>,
        /// Every attribute-less forkchoiceUpdated head - the canonical-writer
        /// audit trail (import paths must NEVER appear here).
        fcu_heads: Arc<Mutex<Vec<B256>>>,
        /// Every attribute-less forkchoiceUpdated as (head, safe, finalized).
        fcu_states: Arc<Mutex<Vec<(B256, B256, B256)>>>,
        /// Every new_payload block hash.
        new_payload_hashes: Arc<Mutex<Vec<B256>>>,
        /// new_payload and build requests in call order.
        calls: Arc<Mutex<Vec<(&'static str, B256)>>>,
        /// JSON-RPC's committed head, read as each attribute-less
        /// forkchoiceUpdated arrives (E14 order).
        rpc_head: Arc<Mutex<Option<crate::committed_head::CommittedHeadHandle>>>,
        rpc_heads_at_fcu: Arc<Mutex<Vec<Option<B256>>>>,
        /// Blocks below the finalized one: a forkchoiceUpdated to them is refused.
        below_finalized: Arc<Mutex<HashSet<B256>>>,
    }

    impl MockExecutionLayer {
        fn new(new_payload_status: PayloadStatusEnum, fcu_status: PayloadStatusEnum) -> Self {
            Self {
                new_payload_statuses: Arc::new(Mutex::new(VecDeque::from([new_payload_status]))),
                fcu_statuses: Arc::new(Mutex::new(VecDeque::from([fcu_status]))),
                build_parents: Arc::new(Mutex::new(Vec::new())),
                build_timestamps: Arc::new(Mutex::new(Vec::new())),
                build_forkchoices: Arc::new(Mutex::new(Vec::new())),
                fcu_heads: Arc::new(Mutex::new(Vec::new())),
                fcu_states: Arc::new(Mutex::new(Vec::new())),
                new_payload_hashes: Arc::new(Mutex::new(Vec::new())),
                calls: Arc::new(Mutex::new(Vec::new())),
                rpc_head: Arc::new(Mutex::new(None)),
                rpc_heads_at_fcu: Arc::new(Mutex::new(Vec::new())),
                below_finalized: Arc::default(),
            }
        }

        fn with_fcu_statuses(
            new_payload_status: PayloadStatusEnum,
            fcu_statuses: impl IntoIterator<Item = PayloadStatusEnum>,
        ) -> Self {
            let fcu_statuses = fcu_statuses.into_iter().collect::<VecDeque<_>>();
            assert!(
                !fcu_statuses.is_empty(),
                "at least one FCU status is required"
            );
            Self {
                new_payload_statuses: Arc::new(Mutex::new(VecDeque::from([new_payload_status]))),
                fcu_statuses: Arc::new(Mutex::new(fcu_statuses)),
                build_parents: Arc::new(Mutex::new(Vec::new())),
                build_timestamps: Arc::new(Mutex::new(Vec::new())),
                build_forkchoices: Arc::new(Mutex::new(Vec::new())),
                fcu_heads: Arc::new(Mutex::new(Vec::new())),
                fcu_states: Arc::new(Mutex::new(Vec::new())),
                new_payload_hashes: Arc::new(Mutex::new(Vec::new())),
                calls: Arc::new(Mutex::new(Vec::new())),
                rpc_head: Arc::new(Mutex::new(None)),
                rpc_heads_at_fcu: Arc::new(Mutex::new(Vec::new())),
                below_finalized: Arc::default(),
            }
        }

        fn with_new_payload_statuses(
            new_payload_statuses: impl IntoIterator<Item = PayloadStatusEnum>,
            fcu_status: PayloadStatusEnum,
        ) -> Self {
            let new_payload_statuses = new_payload_statuses.into_iter().collect::<VecDeque<_>>();
            assert!(
                !new_payload_statuses.is_empty(),
                "at least one new-payload status is required"
            );
            Self {
                new_payload_statuses: Arc::new(Mutex::new(new_payload_statuses)),
                fcu_statuses: Arc::new(Mutex::new(VecDeque::from([fcu_status]))),
                build_parents: Arc::new(Mutex::new(Vec::new())),
                build_timestamps: Arc::new(Mutex::new(Vec::new())),
                build_forkchoices: Arc::new(Mutex::new(Vec::new())),
                fcu_heads: Arc::new(Mutex::new(Vec::new())),
                fcu_states: Arc::new(Mutex::new(Vec::new())),
                new_payload_hashes: Arc::new(Mutex::new(Vec::new())),
                calls: Arc::new(Mutex::new(Vec::new())),
                rpc_head: Arc::new(Mutex::new(None)),
                rpc_heads_at_fcu: Arc::new(Mutex::new(Vec::new())),
                below_finalized: Arc::default(),
            }
        }

        fn fcu_states(&self) -> Vec<(B256, B256, B256)> {
            self.fcu_states
                .lock()
                .expect("mock execution-layer lock")
                .clone()
        }

        fn fcu_heads(&self) -> Vec<B256> {
            self.fcu_heads
                .lock()
                .expect("mock execution-layer lock")
                .clone()
        }

        fn new_payload_hashes(&self) -> Vec<B256> {
            self.new_payload_hashes
                .lock()
                .expect("mock execution-layer lock")
                .clone()
        }

        fn build_timestamps(&self) -> Vec<u64> {
            self.build_timestamps
                .lock()
                .expect("mock execution-layer lock")
                .clone()
        }

        fn calls(&self) -> Vec<(&'static str, B256)> {
            self.calls.lock().expect("mock execution-layer lock").clone()
        }

        fn build_parents(&self) -> Vec<B256> {
            self.build_parents
                .lock()
                .expect("mock execution-layer lock")
                .clone()
        }

        fn build_forkchoices(&self) -> Vec<(B256, B256, B256)> {
            self.build_forkchoices
                .lock()
                .expect("mock execution-layer lock")
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl ExecutionLayer for MockExecutionLayer {
        async fn new_payload(
            &self,
            payload: ExecutionData,
        ) -> Result<PayloadStatus, crate::el::ElError> {
            self.new_payload_hashes
                .lock()
                .expect("mock execution-layer lock")
                .push(payload.payload.block_hash());
            self.calls
                .lock()
                .expect("mock execution-layer lock")
                .push(("new_payload", payload.payload.block_hash()));
            let mut statuses = self
                .new_payload_statuses
                .lock()
                .expect("mock execution-layer lock");
            let status = if statuses.len() > 1 {
                statuses.pop_front().expect("non-empty status queue")
            } else {
                statuses.front().expect("non-empty status queue").clone()
            };
            Ok(PayloadStatus::from_status(status))
        }

        async fn fork_choice_updated(
            &self,
            state: ForkchoiceState,
        ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
            self.fcu_heads
                .lock()
                .expect("mock execution-layer lock")
                .push(state.head_block_hash);
            self.fcu_states
                .lock()
                .expect("mock execution-layer lock")
                .push((state.head_block_hash, state.safe_block_hash, state.finalized_block_hash));
            if let Some(handle) = self
                .rpc_head
                .lock()
                .expect("mock execution-layer lock")
                .as_ref()
            {
                let published = handle.current().map(|head| head.hash);
                self.rpc_heads_at_fcu
                    .lock()
                    .expect("mock execution-layer lock")
                    .push(published);
            }
            let below = self.below_finalized.lock().expect("mock execution-layer lock");
            if below.contains(&state.head_block_hash) {
                return Err(crate::el::ElError(
                    "forkchoice update error: too deep reorg".to_owned(),
                ));
            }
            drop(below);
            let mut statuses = self.fcu_statuses.lock().expect("mock execution-layer lock");
            let status = if statuses.len() > 1 {
                statuses.pop_front().expect("non-empty FCU status queue")
            } else {
                statuses
                    .front()
                    .expect("non-empty FCU status queue")
                    .clone()
            };
            Ok(ForkchoiceUpdated::from_status(status))
        }

        async fn fork_choice_updated_with_attrs(
            &self,
            state: ForkchoiceState,
            attrs: PayloadAttributes,
        ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
            self.build_timestamps
                .lock()
                .expect("mock execution-layer lock")
                .push(attrs.timestamp);
            self.build_forkchoices
                .lock()
                .expect("mock execution-layer lock")
                .push((
                    state.head_block_hash,
                    state.safe_block_hash,
                    state.finalized_block_hash,
                ));
            self.build_parents
                .lock()
                .expect("mock execution-layer lock")
                .push(state.head_block_hash);
            self.calls
                .lock()
                .expect("mock execution-layer lock")
                .push(("build", state.head_block_hash));
            Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
        }

        async fn resolve_payload(
            &self,
            _id: PayloadId,
            _kind: crate::el::ResolveKind,
        ) -> Option<Result<crate::el::BuiltBlock, crate::el::ElError>> {
            None
        }
    }

    #[derive(Default)]
    struct MockExecutionOutputCache {
        active: Mutex<HashSet<B256>>,
        injected: Mutex<Vec<B256>>,
        evicted: Mutex<Vec<B256>>,
    }

    impl MockExecutionOutputCache {
        fn contains(&self, hash: B256) -> bool {
            self.active.lock().expect("mock cache lock").contains(&hash)
        }

        fn evicted(&self) -> Vec<B256> {
            self.evicted.lock().expect("mock cache lock").clone()
        }
    }

    impl crate::exec_cache::ExecutionOutputCache for MockExecutionOutputCache {
        fn take_serialized(&self, _hash: B256) -> Option<Vec<u8>> {
            None
        }

        fn inject(&self, hash: B256, _compressed: &[u8], _source: &'static str) -> bool {
            self.active.lock().expect("mock cache lock").insert(hash);
            self.injected.lock().expect("mock cache lock").push(hash);
            true
        }

        fn evict(&self, hash: B256) {
            self.active.lock().expect("mock cache lock").remove(&hash);
            self.evicted.lock().expect("mock cache lock").push(hash);
        }
    }

    fn test_execution_data_at_number(
        parent_hash: B256,
        block_hash: B256,
        block_number: u64,
    ) -> ExecutionData {
        ExecutionData::new(
            ExecutionPayload::V1(ExecutionPayloadV1 {
                parent_hash,
                fee_recipient: Address::ZERO,
                state_root: B256::ZERO,
                receipts_root: B256::ZERO,
                logs_bloom: Bloom::ZERO,
                prev_randao: B256::ZERO,
                block_number,
                gas_limit: 30_000_000,
                gas_used: 0,
                timestamp: 1,
                extra_data: Bytes::new(),
                base_fee_per_gas: U256::from(1),
                block_hash,
                transactions: Vec::new(),
            }),
            ExecutionPayloadSidecar::none(),
        )
    }

    fn test_execution_data(parent_hash: B256, block_hash: B256) -> ExecutionData {
        test_execution_data_at_number(parent_hash, block_hash, 1)
    }

    #[test]
    fn binary_execution_payload_round_trips_raw_transactions() {
        let mut execution = test_execution_data(B256::repeat_byte(0x11), B256::repeat_byte(0x22));
        execution
            .payload
            .transactions_mut()
            .extend([Bytes::from(vec![0xab; 119]), Bytes::from(vec![0xcd; 257])]);
        let legacy_json = serde_json::to_vec(&execution).expect("serialize legacy JSON payload");

        let encoded = encode_execution_payload(&mut execution).expect("encode binary payload");
        assert_eq!(encoded.format, "binary-v1");
        assert!(encoded.bytes.len() < legacy_json.len());
        assert_eq!(execution.payload.transactions().len(), 2);
        assert_eq!(encoded.transaction_bytes, 376);

        let decoded = decode_execution_payload(&encoded.bytes).expect("decode binary payload");
        assert_eq!(
            serde_json::to_vec(&decoded).expect("serialize decoded payload"),
            legacy_json
        );
    }

    #[test]
    fn owned_binary_decoder_slices_the_received_allocation() {
        let mut execution = test_execution_data(B256::repeat_byte(0x23), B256::repeat_byte(0x45));
        execution
            .payload
            .transactions_mut()
            .extend([Bytes::from(vec![0xab; 119]), Bytes::from(vec![0xcd; 257])]);
        let encoded = encode_execution_payload(&mut execution).expect("encode binary payload");
        let allocation_start = encoded.bytes.as_ptr() as usize;
        let allocation_end = allocation_start + encoded.bytes.len();

        let decoded =
            decode_execution_payload_owned(encoded.bytes).expect("decode owned binary payload");
        assert_eq!(
            decoded.payload.transactions(),
            execution.payload.transactions()
        );
        for transaction in decoded.payload.transactions() {
            let transaction_start = transaction.as_ptr() as usize;
            let transaction_end = transaction_start + transaction.len();
            assert!(transaction_start >= allocation_start);
            assert!(transaction_end <= allocation_end);
        }
    }

    #[test]
    fn execution_payload_decoder_accepts_legacy_json() {
        let execution = test_execution_data(B256::repeat_byte(0x33), B256::repeat_byte(0x44));
        let legacy_json = serde_json::to_vec(&execution).expect("serialize legacy JSON payload");

        let decoded = decode_execution_payload(&legacy_json).expect("decode legacy JSON payload");
        assert_eq!(decoded.block_hash(), execution.block_hash());
        assert_eq!(decoded.parent_hash(), execution.parent_hash());
    }

    /// Both forms of a payload take as many transactions as a block body, and
    /// the count is refused before the entries are looked at.
    #[test]
    fn the_transactions_of_a_payload_are_counted_first() {
        let max = n42_network::max_body_transactions();
        let mut execution = test_execution_data(B256::repeat_byte(0x33), B256::repeat_byte(0x44));
        let json = serde_json::to_string(&execution).unwrap();
        let empty = "\"transactions\":[]";
        assert_eq!(json.matches(empty).count(), 1);
        let with = |count: usize| {
            let entries = vec!["\"0x\""; count].join(",");
            json.replace(empty, &format!("\"transactions\":[{entries}]"))
        };
        let read = decode_execution_payload(with(max).as_bytes()).unwrap();
        assert_eq!(read.payload.transactions().len(), max);
        assert!(decode_execution_payload(with(max + 1).as_bytes()).is_err());
        let error = decode_execution_payload(&vec![b','; max + JSON_PAYLOAD_OTHER_COMMAS + 1])
            .unwrap_err()
            .to_string();
        assert!(error.contains("too many entries"), "{error}");

        *execution.payload.transactions_mut() = vec![Bytes::new(); max];
        let mut binary = encode_execution_payload(&mut execution).unwrap().bytes;
        assert!(decode_execution_payload(&binary).is_ok());
        let more = u32::try_from(max + 1).unwrap();
        binary[12..16].copy_from_slice(&more.to_le_bytes());
        binary.extend([0; 4]);
        let error = decode_execution_payload(&binary).unwrap_err().to_string();
        assert!(error.contains("transaction count is too large"), "{error}");
    }

    #[test]
    fn binary_execution_payload_rejects_truncation_and_trailing_bytes() {
        let mut execution = test_execution_data(B256::repeat_byte(0x55), B256::repeat_byte(0x66));
        execution
            .payload
            .transactions_mut()
            .push(Bytes::from(vec![0xef; 32]));
        let encoded = encode_execution_payload(&mut execution).expect("encode binary payload");

        assert!(decode_execution_payload(&encoded.bytes[..encoded.bytes.len() - 1]).is_err());
        let mut trailing = encoded.bytes;
        trailing.push(0);
        assert!(decode_execution_payload(&trailing).is_err());
    }

    #[test]
    fn staking_target_prefilter_scans_raw_transaction_bytes() {
        let mut execution = test_execution_data(B256::repeat_byte(0x77), B256::repeat_byte(0x88));
        execution
            .payload
            .transactions_mut()
            .push(Bytes::from(vec![0; 64]));
        assert!(!execution_might_contain_staking_target(&execution));

        let mut staking_transaction = vec![0xaa; 7];
        staking_transaction.extend_from_slice(&STAKING_TARGET_RLP);
        staking_transaction.extend_from_slice(&[0xbb; 9]);
        execution.payload.transactions_mut()[0] = Bytes::from(staking_transaction);
        assert!(execution_might_contain_staking_target(&execution));
    }

    fn test_block_data(parent_hash: B256, block_hash: B256, view: u64) -> Vec<u8> {
        let payload_json = serde_json::to_vec(&test_execution_data(parent_hash, block_hash))
            .expect("serialize test execution data");
        bincode::serialize(&BlockDataBroadcast {
            block_hash,
            view,
            payload_json,
            timestamp: 1,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        })
        .expect("serialize test block broadcast")
    }

    fn test_block_data_at_number(
        parent_hash: B256,
        block_hash: B256,
        view: u64,
        block_number: u64,
    ) -> Vec<u8> {
        let payload_json = serde_json::to_vec(&test_execution_data_at_number(
            parent_hash,
            block_hash,
            block_number,
        ))
        .expect("serialize test execution data");
        bincode::serialize(&BlockDataBroadcast {
            block_hash,
            view,
            payload_json,
            timestamp: 1,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        })
        .expect("serialize test block broadcast")
    }

    fn test_commit_qc(view: u64, block_hash: B256) -> QuorumCertificate {
        let key = test_key(0x11);
        let message =
            n42_consensus::protocol::quorum::commit_signing_message(view, &block_hash, &B256::ZERO);
        let signature = key.sign(&message);
        let aggregate_signature = n42_primitives::bls::AggregateSignature::aggregate(&[&signature])
            .expect("single test signature aggregates");
        let mut signers = QuorumCertificate::genesis().signers;
        signers.push(true);
        QuorumCertificate {
            view,
            block_hash,
            aggregate_signature,
            signers,
        }
    }

    fn test_block_data_with_empty_execution(
        parent_hash: B256,
        block_hash: B256,
        view: u64,
    ) -> Vec<u8> {
        test_block_data_with_empty_execution_at_number(parent_hash, block_hash, view, 1)
    }

    fn test_block_data_with_empty_execution_at_number(
        parent_hash: B256,
        block_hash: B256,
        view: u64,
        block_number: u64,
    ) -> Vec<u8> {
        let payload_json = serde_json::to_vec(&test_execution_data_at_number(
            parent_hash,
            block_hash,
            block_number,
        ))
        .expect("serialize test execution data");
        let compact = CompactBlockExecution {
            bundle_state: Default::default(),
            receipts: Vec::new(),
            requests: Default::default(),
            gas_used: 0,
            blob_gas_used: 0,
            senders: Vec::new(),
            transactions_root: None,
            restored_slots: None,
        };
        let execution_json = serde_json::to_vec(&compact).expect("serialize compact execution");
        let execution_output =
            zstd::bulk::compress(&execution_json, 3).expect("compress compact execution");
        bincode::serialize(&BlockDataBroadcast {
            block_hash,
            view,
            payload_json,
            timestamp: 1,
            execution_output: Some(execution_output),
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        })
        .expect("serialize test block broadcast")
    }

    #[async_trait::async_trait]
    impl ConsensusNetwork for MockConsensusNetwork {
        fn request_view_cert(
            &self,
            peer: n42_network::PeerId,
            view: u64,
        ) -> Result<(), n42_network::NetworkError> {
            self.view_cert_requests
                .lock()
                .expect("lock")
                .push((peer, view));
            Ok(())
        }

        fn respond_view_cert(
            &self,
            request_id: u64,
            response: n42_network::view_cert::ViewCertResponse,
        ) {
            self.view_cert_responses
                .lock()
                .expect("lock")
                .push((request_id, response));
        }

        fn penalize_view_cert_peer(&self, peer: n42_network::PeerId, reason: &'static str) {
            self.view_cert_penalties
                .lock()
                .expect("lock")
                .push((peer, reason));
        }

        fn broadcast_consensus(
            &self,
            msg: n42_primitives::ConsensusMessage,
        ) -> Result<(), n42_network::NetworkError> {
            self.broadcasts
                .lock()
                .expect("mock broadcasts lock")
                .push(msg);
            Ok(())
        }

        fn broadcast_h2_v4(
            &self,
            envelope: n42_network::h2_v4::H2V4Envelope,
        ) -> Result<(), n42_network::NetworkError> {
            self.h2_v4_broadcasts
                .lock()
                .expect("mock H2-v4 broadcasts lock")
                .push(envelope);
            Ok(())
        }

        fn validator_peer(&self, index: u32) -> Option<n42_network::PeerId> {
            self.peers
                .read()
                .expect("mock peers lock")
                .get(&index)
                .copied()
        }

        fn send_direct(
            &self,
            peer: n42_network::PeerId,
            msg: n42_primitives::ConsensusMessage,
        ) -> Result<(), n42_network::NetworkError> {
            self.direct_messages
                .lock()
                .expect("mock direct messages lock")
                .push((peer, msg));
            Ok(())
        }

        fn set_view_cert_committee_size(&self, n: usize) {
            *self.view_cert_committee.lock().expect("mock committee lock") = n;
        }

        fn set_consensus_msg_base_eff(&self, base_eff: Duration) {
            *self.consensus_msg_base_eff.lock().unwrap() = Some(base_eff);
        }

        fn set_consensus_msg_keys(&self, keys: Vec<n42_primitives::BlsPublicKey>) {
            *self.consensus_msg_keys.lock().unwrap() = keys.len();
            *self.consensus_msg_key_list.lock().unwrap() = keys;
        }

        fn send_consensus_msg(
            &self,
            envelope: n42_network::h2_v4::H2V4Envelope,
        ) -> Result<(), n42_network::NetworkError> {
            self.consensus_msgs.lock().unwrap().push(envelope);
            Ok(())
        }

        fn all_validator_peers(&self) -> Vec<(u32, n42_network::PeerId)> {
            self.peers
                .read()
                .expect("mock peers lock")
                .iter()
                .map(|(index, peer_id)| (*index, *peer_id))
                .collect()
        }

        fn forward_tx_batch(
            &self,
            peer: n42_network::PeerId,
            txs: Vec<Vec<u8>>,
        ) -> Result<(), n42_network::NetworkError> {
            self.forwarded_tx_batches
                .lock()
                .expect("mock forwarded tx lock")
                .push((peer, txs));
            Ok(())
        }

        fn publish_gov5_transactions(
            &self,
            txs: Vec<Vec<u8>>,
        ) -> Result<(), n42_network::NetworkError> {
            self.gov5_tx_publishes
                .lock()
                .expect("mock gov5 tx publish lock")
                .push(txs);
            Ok(())
        }


        fn request_sync(
            &self,
            _peer: n42_network::PeerId,
            _request: n42_network::BlockSyncRequest,
        ) -> Result<(), n42_network::NetworkError> {
            Ok(())
        }

        fn request_gov5_block_by_hash(
            &self,
            _peer: n42_network::PeerId,
            block_hash: B256,
        ) -> Result<(), n42_network::NetworkError> {
            if *self.gov5_lane_full.lock().unwrap() {
                return Err(n42_network::NetworkError::ChannelFull);
            }
            if !self.gov5_delivered.lock().unwrap().contains(&block_hash) {
                self.gov5_fetches.lock().unwrap().push(block_hash);
            }
            Ok(())
        }

        fn rearm_gov5_block_fetch(&self, block_hash: B256) -> Result<(), n42_network::NetworkError> {
            if *self.gov5_lane_full.lock().unwrap() {
                return Err(n42_network::NetworkError::ChannelFull);
            }
            self.gov5_delivered.lock().unwrap().remove(&block_hash);
            Ok(())
        }

        fn request_gov5_range(
            &self,
            peer: n42_network::PeerId,
            start: u64,
            count: u64,
        ) -> Result<(), n42_network::NetworkError> {
            self.range_requests
                .lock()
                .expect("mock range requests lock")
                .push((peer, start, count));
            Ok(())
        }

        async fn cancel_gov5_block_fetch_reliable(
            &self,
            block_hash: B256,
        ) -> Result<(), n42_network::NetworkError> {
            self.gov5_delivered.lock().unwrap().insert(block_hash);
            self.cancelled_gov5_fetches
                .lock()
                .expect("mock cancelled Gov5 fetches lock")
                .push(block_hash);
            Ok(())
        }

        fn broadcast_blob_sidecar(&self, _data: Vec<u8>) -> Result<(), n42_network::NetworkError> {
            self.block_publishes.lock().expect("mock publishes lock").push("blob_sidecar");
            Ok(())
        }

        async fn announce_block_reliable(
            &self,
            _data: Vec<u8>,
        ) -> Result<(), n42_network::NetworkError> {
            self.block_publishes.lock().expect("mock publishes lock").push("block_data");
            Ok(())
        }

        async fn broadcast_gov5_block_reliable(
            &self,
            _rlp: Vec<u8>,
        ) -> Result<(), n42_network::NetworkError> {
            self.block_publishes.lock().expect("mock publishes lock").push("gov5_block");
            Ok(())
        }

        async fn send_block_direct_reliable(
            &self,
            _peer: n42_network::PeerId,
            _data: Arc<Vec<u8>>,
        ) -> Result<(), n42_network::NetworkError> {
            self.block_publishes.lock().expect("mock publishes lock").push("block_direct");
            Ok(())
        }

        async fn send_sync_response_reliable(
            &self,
            _request_id: u64,
            _response: n42_network::BlockSyncResponse,
        ) -> Result<(), n42_network::NetworkError> {
            Ok(())
        }

        async fn authenticate_validator_peer_reliable(
            &self,
            _peer_id: n42_network::PeerId,
            _validator_index: u32,
        ) -> Result<(), n42_network::NetworkError> {
            Ok(())
        }

        async fn replace_expected_validator_peers_reliable(
            &self,
            peers: HashMap<u32, n42_network::PeerId>,
        ) -> Result<(), n42_network::NetworkError> {
            *self.peers.write().expect("mock peers lock") = peers;
            Ok(())
        }

        async fn set_validator_context(&self, _my_index: u32, _validator_count: u32) {}
    }

    fn test_key(seed: u8) -> BlsSecretKey {
        BlsSecretKey::key_gen(&[seed; 32]).expect("deterministic test key should be valid")
    }

    fn make_test_engine_with_validator_count(
        count: u8,
        my_index: u8,
    ) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let fault_tolerance = u32::from(count.saturating_sub(1)) / 3;
        make_test_engine_with_fault_tolerance(count, my_index, fault_tolerance)
    }

    fn make_test_engine_with_fault_tolerance(
        count: u8,
        my_index: u8,
        fault_tolerance: u32,
    ) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        assert!(my_index < count);
        let keys: Vec<_> = (0..count).map(test_key).collect();
        let validators = keys
            .iter()
            .enumerate()
            .map(|(idx, key)| ValidatorInfo {
                address: Address::with_last_byte(idx as u8),
                bls_public_key: key.public_key(),
                p2p_peer_id: None,
            })
            .collect::<Vec<_>>();
        let (output_tx, output_rx) = mpsc::channel(1024);

        let engine = ConsensusEngine::new(
            my_index as u32,
            keys[my_index as usize].clone(),
            ValidatorSet::new(&validators, fault_tolerance),
            60000,
            120000,
            output_tx,
        );
        (engine, output_rx)
    }

    fn make_test_engine() -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let sk = test_key(0x11);
        let pk = sk.public_key();

        let validator_info = ValidatorInfo {
            address: Address::with_last_byte(1),
            bls_public_key: pk,
            p2p_peer_id: None,
        };

        let vs = ValidatorSet::new(&[validator_info], 0);
        let (output_tx, output_rx) = mpsc::channel(1024);

        let engine = ConsensusEngine::new(0, sk, vs, 60000, 120000, output_tx);
        (engine, output_rx)
    }

    fn make_test_engine_locked_on(
        locked_hash: B256,
    ) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let sk = test_key(0x21);
        let validator_info = ValidatorInfo {
            address: Address::with_last_byte(1),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        };
        let validator_set = ValidatorSet::new(&[validator_info], 0);
        let (output_tx, output_rx) = mpsc::channel(1024);
        let mut locked_qc = QuorumCertificate::genesis();
        locked_qc.view = 1;
        locked_qc.block_hash = locked_hash;
        let engine = ConsensusEngine::with_recovered_state(
            0,
            sk,
            EpochManager::new(validator_set),
            60_000,
            120_000,
            output_tx,
            2,
            locked_qc,
            QuorumCertificate::genesis(),
            0,
            0,
        );
        (engine, output_rx)
    }

    /// Returns (handle, normal_cmd_rx, priority_cmd_rx).
    fn make_test_network() -> (
        NetworkHandle,
        mpsc::Receiver<NetworkCommand>,
        mpsc::Receiver<NetworkCommand>,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (ptx, prx) = mpsc::channel(8);
        (NetworkHandle::new(cmd_tx, ptx), cmd_rx, prx)
    }

    #[test]
    fn test_orchestrator_construction() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let _ = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    }

    #[test]
    fn test_engine_initial_state() {
        let (engine, _output_rx) = make_test_engine();
        assert_eq!(engine.current_view(), 1, "initial view should be 1");
        assert!(
            engine.is_current_leader(),
            "single validator should be leader"
        );
    }

    #[tokio::test]
    async fn test_handle_engine_output_broadcast() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut cmd_rx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        let sk = test_key(0x12);
        let sig = sk.sign(b"test");
        let vote = Vote {
            view: 1,
            block_hash: B256::repeat_byte(0xAA),
            voter: 0,
            signature: sig,
        };

        orch.handle_engine_output(EngineOutput::BroadcastMessage(ConsensusMessage::Vote(vote)))
            .await;

        let cmd = cmd_rx.try_recv().expect("should receive a command");
        assert!(
            matches!(cmd, NetworkCommand::BroadcastConsensus(_)),
            "should be a BroadcastConsensus command"
        );
    }

    /// The leader's Decide meets a full priority channel: it is not dropped
    /// but sent once the channel has room.
    #[tokio::test]
    async fn a_decide_on_a_full_priority_channel_is_sent_once_there_is_room() {
        let (engine, output_rx) = make_test_engine();
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (ptx, mut prx) = mpsc::channel(2);
        let network = NetworkHandle::new(cmd_tx, ptx.clone());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let filler = || {
            NetworkCommand::BroadcastConsensus(ConsensusMessage::Vote(Vote {
                view: 1,
                block_hash: B256::repeat_byte(0xAA),
                voter: 0,
                signature: test_key(0x12).sign(b"test"),
            }))
        };
        ptx.try_send(filler()).unwrap();
        ptx.try_send(filler()).unwrap();

        let block_hash = B256::repeat_byte(0xDE);
        let decide = n42_primitives::consensus::Decide {
            view: 1,
            block_hash,
            commit_qc: test_commit_qc(1, block_hash),
            validator_changes_hash: B256::ZERO,
        };
        orch.handle_engine_output(EngineOutput::BroadcastMessage(ConsensusMessage::Decide(
            decide,
        )))
        .await;

        // Drain the fillers; the Decide follows.
        for _ in 0..2 {
            assert!(matches!(
                prx.recv().await,
                Some(NetworkCommand::BroadcastConsensus(ConsensusMessage::Vote(_)))
            ));
        }
        let sent = tokio::time::timeout(Duration::from_secs(2), prx.recv())
            .await
            .expect("the Decide was dropped");
        assert!(
            matches!(
                sent,
                Some(NetworkCommand::BroadcastConsensus(ConsensusMessage::Decide(ref d)))
                    if d.block_hash == block_hash
            ),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn h2_v4_participant_routes_engine_output_only_to_h2_topic() {
        let (engine, output_rx) = make_test_engine();
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let identity = n42_network::h2_v4::H2V4ChainIdentity {
            chain_id: 42,
            genesis_hash: B256::repeat_byte(0x42),
        };
        let mut orch = ConsensusService::new(engine, network.clone(), net_event_rx, output_rx)
            .with_h2_v4_participant(identity);
        let vote = Vote {
            view: 1,
            block_hash: B256::repeat_byte(0xAA),
            voter: 0,
            signature: test_key(0x11).sign_h2_v4(b"test"),
        };

        orch.handle_engine_output(EngineOutput::BroadcastMessage(ConsensusMessage::Vote(vote)))
            .await;

        assert!(network.broadcasts().is_empty());
        let envelopes = network.h2_v4_broadcasts();
        assert_eq!(envelopes.len(), 1);
        assert_eq!(envelopes[0].identity, identity);
        assert_eq!(envelopes[0].changes_hash, B256::ZERO);
        assert!(matches!(
            envelopes[0].message,
            n42_network::h2_wire::H2Message::Vote(_)
        ));
    }

    #[tokio::test]
    async fn h2_v4_rejects_body_binding_before_proposal_authentication() {
        let (engine, output_rx) = make_test_engine();
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let identity = n42_network::h2_v4::H2V4ChainIdentity {
            chain_id: 42,
            genesis_hash: B256::repeat_byte(0x42),
        };
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx)
            .with_h2_v4_participant(identity);
        let block_hash = B256::repeat_byte(0xA5);
        let proposal = ConsensusMessage::Proposal(Proposal {
            view: 1,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 0,
            signature: test_key(0x77).sign_h2_v4(b"forged proposal"),
            prepare_qc: None,
            tx_root_hash: Some(B256::ZERO),
            validator_changes: None,
        });
        let envelope = n42_network::consensus_to_h2_v4(identity, &proposal).unwrap();
        let source = Keypair::generate_ed25519().public().to_peer_id();

        orch.handle_consensus_event_batch(vec![NetworkEvent::H2V4Message {
            source,
            envelope: Box::new(envelope),
        }])
        .await;

        assert!(!orch.h2_v4_block_views.contains_key(&block_hash));
    }

    /// N1: a stale message is dropped by the engine without verification.
    /// The QC it carries named a block the node then fetched, executed and
    /// could make its head; now only an engine-verified QC binds a body.
    #[tokio::test]
    async fn n1_a_stale_message_with_a_forged_qc_binds_no_block() {
        let (engine, output_rx) = make_test_engine();
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let identity = n42_network::h2_v4::H2V4ChainIdentity {
            chain_id: 42,
            genesis_hash: B256::repeat_byte(0x42),
        };
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx)
            .with_h2_v4_participant(identity);
        // The single validator times view 1 out and moves to view 2.
        orch.engine.on_timeout().unwrap();
        assert!(orch.engine.current_view() >= 2);
        let abandoned = B256::repeat_byte(0xAB);
        // A native-domain signature does not verify under H2-v4: forged.
        let forged_qc = test_commit_qc(1, abandoned);
        let stale = ConsensusMessage::Timeout(TimeoutMessage {
            view: 1,
            high_qc: forged_qc,
            sender: 0,
            signature: test_key(0x77).sign_h2_v4(b"forged timeout"),
        });
        let envelope = n42_network::consensus_to_h2_v4(identity, &stale).unwrap();
        let source = Keypair::generate_ed25519().public().to_peer_id();

        orch.handle_consensus_event_batch(vec![NetworkEvent::H2V4Message {
            source,
            envelope: Box::new(envelope),
        }])
        .await;

        assert!(
            !orch.h2_v4_block_views.contains_key(&abandoned),
            "an unverified QC in a stale message binds nothing"
        );
        assert_eq!(orch.engine.locked_qc().block_hash, B256::ZERO);
    }

    /// N1(b): a catch-up block without a verified CommitQC is executed but
    /// moves neither reth's head nor the execution-validated floor; its
    /// commit later finds it execution-ready and makes it the head.
    #[tokio::test(flavor = "current_thread")]
    async fn n1b_catchup_without_a_commit_qc_moves_neither_head_nor_floor() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_number = 100;
        orch.head_block_hash = B256::repeat_byte(0x70);
        orch.execution_validated_head_view = 200;
        let (hash, rlp) = test_gov5_block_rlp(orch.head_block_hash, 101, 201);
        assert!(
            orch.import_h2_v4_catchup_block(
                n42_network::PeerId::random(),
                n42_network::decode_gov5_block_rlp(&rlp).unwrap(),
                201,
                false,
            )
            .await
        );
        assert_eq!(mock.new_payload_hashes(), vec![hash], "executed");
        assert!(mock.fcu_heads().is_empty(), "no head or safe move");
        assert_eq!(orch.head_block_hash, B256::repeat_byte(0x70));
        assert_eq!(orch.head_block_number, 100);
        assert_eq!(orch.execution_validated_head_view, 200, "the floor stays");
        assert!(orch.replayed_side_blocks.contains_key(&hash));

        // Its child is not missing a parent.
        let (_, child_rlp) = test_gov5_block_rlp(hash, 102, 202);
        let child = n42_network::decode_gov5_block_rlp(&child_rlp).unwrap();
        assert!(orch.parent_is_replayed_side_block(&child));

        // The CommitQC arrives: the block is execution-ready and becomes head.
        orch.handle_block_committed(201, hash, test_commit_qc(201, hash), None)
            .await;
        assert_eq!(mock.fcu_heads(), vec![hash]);
    }

    /// N1(b): in a released segment only the blocks at or below the highest
    /// block a verified CommitQC names move the head; the certified block
    /// above it is executed and kept as a side block.
    #[tokio::test(flavor = "current_thread")]
    async fn n1b_a_released_segment_moves_the_head_only_through_its_committed_block() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_number = 100;
        orch.head_block_hash = B256::repeat_byte(0x70);
        orch.execution_validated_head_view = 200;
        let source = n42_network::PeerId::random();
        let (committed, committed_rlp) = test_gov5_block_rlp(orch.head_block_hash, 101, 201);
        let (certified, certified_rlp) = test_gov5_block_rlp(committed, 102, 202);
        note_test_commit(&mut orch, 201, committed);
        for (height, view, rlp) in [(101, 201, committed_rlp), (102, 202, certified_rlp)] {
            assert!(orch.stage_h2_v4_catchup_block(source, rlp, height, view, true));
        }
        assert!(orch.release_ready_h2_v4_catchup_blocks().await);
        assert_eq!(mock.new_payload_hashes(), vec![committed, certified]);
        assert_eq!(mock.fcu_heads(), vec![committed]);
        assert_eq!(orch.head_block_hash, committed);
        assert_eq!(orch.head_block_number, 101);
        assert_eq!(orch.execution_validated_head_view, 201);
        assert!(orch.replayed_side_blocks.contains_key(&certified));
    }

    /// N5: a NewView leaves only after the view it announces is persisted.
    #[tokio::test]
    async fn n5_a_new_view_is_withheld_until_its_view_is_persisted() {
        let locked_parent = B256::repeat_byte(0xA1);
        let (engine, output_rx) = make_test_engine_locked_on(locked_parent);
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let mut orch = ConsensusService::new(engine, network.clone(), net_event_rx, output_rx)
            .with_state_persistence(blocker.join("consensus_state.json"));
        let view = orch.engine.current_view();
        let new_view = |view: u64| {
            EngineOutput::BroadcastMessage(ConsensusMessage::NewView(
                n42_primitives::consensus::NewView {
                    view,
                    timeout_cert: n42_primitives::consensus::TimeoutCertificate {
                        view: view - 1,
                        high_qc: QuorumCertificate::genesis(),
                        aggregate_signature: test_key(0x21).sign(b"tc"),
                        signers: QuorumCertificate::genesis().signers,
                    },
                    leader: 0,
                    signature: test_key(0x21).sign(b"new view"),
                },
            ))
        };
        orch.handle_engine_output(new_view(view)).await;
        assert!(
            network.broadcasts().is_empty(),
            "the persist failed: withheld"
        );

        std::fs::remove_file(&blocker).unwrap();
        orch.handle_engine_output(new_view(view)).await;
        assert_eq!(network.broadcasts().len(), 1, "persisted on retry: sent");
    }

    #[tokio::test]
    async fn test_timeout_rebroadcast_directly_reaches_reconnected_validators() {
        let (engine, output_rx) = make_test_engine_with_validator_count(3, 0);
        let peers = (0..3u32)
            .map(|idx| {
                let keypair = Keypair::generate_ed25519();
                (idx, keypair.public().to_peer_id())
            })
            .collect::<Vec<_>>();
        let network = Arc::new(MockConsensusNetwork::with_peers(peers.clone()));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network.clone(), net_event_rx, output_rx);

        let view = 1;
        let timeout = TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: 0,
            signature: test_key(0).sign(&n42_consensus::protocol::quorum::timeout_signing_message(
                view,
            )),
        };

        orch.handle_engine_output(EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(
            timeout,
        )))
        .await;

        let direct = network.direct_messages();
        assert_eq!(
            direct.len(),
            2,
            "timeout must use direct delivery to every peer except self"
        );
        assert!(
            direct
                .iter()
                .all(|(_, msg)| matches!(msg, ConsensusMessage::Timeout(_)))
        );
        assert!(direct.iter().all(|(peer, _)| *peer != peers[0].1));
        assert_eq!(
            network.broadcasts().len(),
            1,
            "GossipSub remains the fanout fallback"
        );
    }

    #[tokio::test]
    async fn test_consensus_event_batch_forms_qc_and_drops_bad_vote() {
        let (mut engine, output_rx) = make_test_engine_with_validator_count(4, 1);
        let block_hash = B256::repeat_byte(0xB7);
        engine
            .process_event(n42_consensus::ConsensusEvent::BlockReady(block_hash, None))
            .expect("leader should initialize the vote collector");

        let peers = (0..4u32)
            .map(|idx| {
                let keypair = Keypair::generate_ed25519();
                (idx, keypair.public().to_peer_id())
            })
            .collect::<Vec<_>>();
        let network = Arc::new(MockConsensusNetwork::with_peers(peers.clone()));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);
        let signing_message = n42_consensus::protocol::quorum::signing_message(1, &block_hash);

        let events = [(0u32, 0u8), (2, 2), (3, 0)]
            .into_iter()
            .map(|(voter, signing_key)| NetworkEvent::ConsensusMessage {
                source: peers[voter as usize].1,
                message: Box::new(ConsensusMessage::Vote(Vote {
                    view: 1,
                    block_hash,
                    voter,
                    signature: test_key(signing_key).sign(&signing_message),
                })),
            })
            .collect();

        orch.handle_consensus_event_batch(events).await;

        assert!(
            std::iter::from_fn(|| orch.output_rx.try_recv().ok()).any(|output| matches!(
                output,
                EngineOutput::BroadcastMessage(ConsensusMessage::PrepareQC(_))
            ))
        );
    }

    #[tokio::test]
    async fn test_handle_engine_output_send_to_validator() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut cmd_rx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        let sk = test_key(0x13);
        let sig = sk.sign(b"test");
        let vote = Vote {
            view: 1,
            block_hash: B256::repeat_byte(0xBB),
            voter: 0,
            signature: sig,
        };

        orch.handle_engine_output(EngineOutput::SendToValidator(
            0,
            ConsensusMessage::Vote(vote),
        ))
        .await;

        let cmd = cmd_rx.try_recv().expect("should receive a command");
        assert!(
            matches!(cmd, NetworkCommand::BroadcastConsensus(_)),
            "SendToValidator should fallback to BroadcastConsensus"
        );
    }

    #[tokio::test]
    async fn test_current_view_vote_is_resent_directly_until_view_changes() {
        let (engine, output_rx) = make_test_engine_with_validator_count(3, 0);
        let collector = n42_network::PeerId::random();
        let network = MockConsensusNetwork::with_peers(vec![(1, collector)]);
        let network_probe = network.clone();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        let vote = Vote {
            view: 1,
            block_hash: B256::repeat_byte(0xBC),
            voter: 0,
            signature: test_key(0).sign(b"vote-resend"),
        };
        orch.handle_engine_output(EngineOutput::SendToValidator(
            1,
            ConsensusMessage::Vote(vote),
        ))
        .await;

        assert_eq!(network_probe.direct_messages().len(), 1);
        assert_eq!(network_probe.broadcasts().len(), 1);
        orch.resend_pending_vote();
        assert_eq!(
            network_probe.direct_messages().len(),
            2,
            "the collector should receive the exact signed vote again"
        );
        assert_eq!(
            network_probe.broadcasts().len(),
            1,
            "successful direct resend should not add gossip traffic"
        );

        orch.pending_vote_resend
            .as_mut()
            .expect("vote should remain pending")
            .view = 0;
        orch.resend_pending_vote();
        assert!(orch.pending_vote_resend.is_none());
        assert_eq!(network_probe.direct_messages().len(), 2);
    }

    #[tokio::test]
    async fn test_handle_engine_output_execute_block() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.handle_engine_output(EngineOutput::ExecuteBlock(B256::repeat_byte(0xCC)))
            .await;
    }

    #[tokio::test]
    async fn test_commit_without_execution_confirmation_does_not_advance_head() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        let commit_qc = QuorumCertificate::genesis();
        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: B256::repeat_byte(0xDD),
            commit_qc,
            validator_changes: None,
        })
        .await;

        assert_eq!(
            orch.head_block_hash,
            B256::ZERO,
            "agreement alone must not advance the execution head"
        );
        assert_eq!(orch.committed_block_count, 1);
    }

    /// The log of execution results may drop only what is older than the
    /// applied head: the start and every new head name it.
    #[tokio::test(flavor = "current_thread")]
    async fn the_start_and_every_applied_head_are_noted() {
        let _heads = crate::NOTED_HEADS.lock().await;
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (net_event_tx, net_event_rx) = mpsc::channel(8);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        // No other test of this process uses these hashes.
        let (start, head) = (B256::repeat_byte(0xD5), B256::repeat_byte(0xD6));
        assert!(!n42_consensus::is_applied_head(&head));
        orch.advance_execution_validated_head(1, head, "test");
        assert!(n42_consensus::is_applied_head(&head));
        orch.head_block_hash = start;
        drop(net_event_tx);
        tokio::time::timeout(Duration::from_secs(5), orch.run())
            .await
            .expect("the closed channel ends the loop");
        assert!(n42_consensus::is_applied_head(&start));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn committed_invalid_payload_preserves_validated_head_and_build_parent() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let previous_head = B256::repeat_byte(0x11);
        let bad_hash = B256::repeat_byte(0xDD);
        let view = 1;
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Invalid {
                validation_error: "stale nonce".to_string(),
            },
            PayloadStatusEnum::Syncing,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el.clone());
        orch.head_block_hash = previous_head;
        orch.async_finalize_fcu = false;
        orch.pending_block_data.insert(
            bad_hash,
            test_block_data(previous_head, bad_hash, view).into(),
        );

        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view,
            block_hash: bad_hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;

        assert_eq!(orch.committed_block_count, 1, "QC agreement still advances");
        assert_eq!(orch.head_block_hash, previous_head);
        orch.handle_commit_execution_timeout(view, bad_hash);

        let (hash, imported_view, outcome, block_ts) =
            tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv())
                .await
                .expect("background import should finish")
                .expect("background import channel should remain open");
        assert_eq!((hash, imported_view), (bad_hash, view));
        assert_eq!(
            outcome,
            ImportOutcome::Invalid,
            "mock new_payload Invalid must reject the block"
        );
        orch.handle_import_done(hash, imported_view, outcome, block_ts)
            .await;

        assert_eq!(
            orch.head_block_hash, previous_head,
            "committed invalid block must not pin the local execution head"
        );
        let metric_value =
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| {
                    (key.key().name() == "n42_committed_block_unexecutable_total").then_some(value)
                });
        assert_eq!(metric_value, Some(DebugValue::Counter(1)));

        orch.do_trigger_payload_build(None).await;
        assert_eq!(mock_el.build_parents(), vec![previous_head]);
        assert!(
            !mock_el.build_parents().contains(&bad_hash),
            "no payload build may use the unexecutable committed hash as parent"
        );
    }

    /// S3 acceptance: when consensus is locked on A but reth's last validated
    /// head is the same-height sibling B, the leader must request a payload on
    /// A. A sibling B must not be advertised as A's safe/finalized ancestor.
    #[tokio::test]
    async fn leader_build_uses_locked_qc_parent_over_local_execution_sibling() {
        let locked_parent = B256::repeat_byte(0xA1);
        let execution_sibling = B256::repeat_byte(0xB2);
        let (engine, output_rx) = make_test_engine_locked_on(locked_parent);
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el.clone());
        orch.head_block_hash = execution_sibling;

        orch.do_trigger_payload_build(None).await;

        assert_eq!(mock_el.build_parents(), vec![locked_parent]);
        assert_eq!(
            mock_el.build_forkchoices(),
            vec![(locked_parent, B256::ZERO, B256::ZERO)],
            "LockedQC must drive FCU head without claiming sibling B as its safe/finalized ancestor"
        );
    }

    /// RPC `latest` (D1): while the leader builds on the uncommitted
    /// LockedQC block B, the build's forkchoice update makes B the execution
    /// head; the committed head published for JSON-RPC stays N until B's
    /// commit is finalized, and then names B.
    #[tokio::test(flavor = "current_thread")]
    async fn rpc_committed_head_stays_below_an_uncommitted_locked_block() {
        use crate::committed_head::{CommittedHead, CommittedHeadHandle};
        let committed = B256::repeat_byte(0x70);
        let locked = B256::repeat_byte(0xA1);
        let (engine, output_rx) = make_test_engine_locked_on(locked);
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_hash = committed;
        let handle = CommittedHeadHandle::default();
        let mut orch = orch.with_committed_head(handle.clone());
        assert_eq!(handle.current(), None, "published at start, not at construction");
        orch.publish_startup_committed_head();
        assert_eq!(handle.current().map(|head| head.hash), Some(committed));

        orch.do_trigger_payload_build(None).await;
        assert_eq!(
            mock_el.build_forkchoices(),
            vec![(locked, B256::ZERO, B256::ZERO)],
            "D1: the build names the uncommitted B as the execution head"
        );
        assert_eq!(
            handle.current().map(|head| head.hash),
            Some(committed),
            "JSON-RPC latest stays at the committed head"
        );

        orch.pending_block_data
            .insert(locked, test_block_data(committed, locked, 1).into());
        orch.handle_block_committed(1, locked, test_commit_qc(1, locked), None)
            .await;
        assert_eq!(
            handle.current().map(|head| head.hash),
            Some(committed),
            "agreement alone does not move latest"
        );
        orch.handle_commit_execution_timeout(1, locked);
        let (hash, view, outcome, block_ts) =
            tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv())
                .await
                .expect("background import should finish")
                .expect("background import channel should remain open");
        orch.handle_import_done(hash, view, outcome, block_ts).await;
        assert_eq!(mock_el.fcu_heads(), vec![locked]);
        assert_eq!(orch.head_block_hash, locked);
        assert_eq!(
            handle.current(),
            Some(CommittedHead {
                hash: locked,
                view: 1
            }),
            "B's finalized commit advances JSON-RPC latest"
        );
    }

    /// E14 order: the committed head is published to JSON-RPC's `latest`
    /// before the forkchoice update that moves `safe`/`finalized` to its
    /// parent, on the finalize path (sync and async) and the background
    /// import path.
    #[tokio::test(flavor = "current_thread")]
    async fn rpc_latest_is_published_before_the_forkchoice_moves_safe() {
        use crate::committed_head::CommittedHeadHandle;
        let parent = B256::repeat_byte(0x70);
        for path in ["finalize", "async finalize", "background import"] {
            let block = B256::repeat_byte(0xA1);
            let (engine, output_rx) = make_test_engine_locked_on(block);
            let (network, _cmd_rx, _prx) = make_test_network();
            let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
            let mock_el = Arc::new(MockExecutionLayer::new(
                PayloadStatusEnum::Valid,
                PayloadStatusEnum::Valid,
            ));
            let mut orch =
                ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
            orch.el = Some(mock_el.clone());
            orch.async_finalize_fcu = path == "async finalize";
            orch.head_block_hash = parent;
            let handle = CommittedHeadHandle::default();
            *mock_el.rpc_head.lock().unwrap() = Some(handle.clone());
            let mut orch = orch.with_committed_head(handle.clone());
            orch.publish_startup_committed_head();
            assert_eq!(handle.current().map(|head| head.hash), Some(parent));

            if path == "background import" {
                orch.pending_block_data
                    .insert(block, test_block_data(parent, block, 1).into());
                orch.handle_block_committed(1, block, test_commit_qc(1, block), None)
                    .await;
                orch.handle_commit_execution_timeout(1, block);
                let (hash, view, outcome, block_ts) =
                    tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv())
                        .await
                        .expect("background import should finish")
                        .expect("background import channel should remain open");
                orch.handle_import_done(hash, view, outcome, block_ts).await;
            } else {
                orch.finalize_committed_block(1, block, test_commit_qc(1, block))
                    .await;
                if orch.async_finalize_fcu {
                    tokio::time::timeout(Duration::from_secs(2), orch.finalize_done_rx.recv())
                        .await
                        .expect("async finalize should finish")
                        .expect("finalize channel should remain open");
                }
            }
            assert_eq!(mock_el.fcu_heads(), vec![block], "{path}");
            assert_eq!(
                *mock_el.rpc_heads_at_fcu.lock().unwrap(),
                vec![Some(block)],
                "{path}: latest names the block before reth moves safe to its parent"
            );
        }
    }

    /// Start-up keeps its own order: an update before the decision publishes
    /// nothing, and a stale completion never moves the published head back.
    #[test]
    fn publishing_ahead_of_a_forkchoice_waits_for_the_startup_decision() {
        use crate::committed_head::{CommittedHead, CommittedHeadHandle};
        let handle = CommittedHeadHandle::default();
        let block = B256::repeat_byte(0xA1);
        publish_ahead_of_forkchoice(Some(&handle), block, 5, 0);
        assert!(!handle.is_decided());
        handle.pass_through();
        publish_ahead_of_forkchoice(Some(&handle), block, 5, 0);
        assert_eq!(handle.current(), Some(CommittedHead { hash: block, view: 5 }));
        publish_ahead_of_forkchoice(Some(&handle), B256::repeat_byte(0x01), 4, 5);
        assert_eq!(handle.current().map(|head| head.hash), Some(block));
        // The same from a task whose validated view is an old one.
        publish_ahead_of_forkchoice(Some(&handle), B256::repeat_byte(0x01), 4, 0);
        assert_eq!(handle.current().map(|head| head.hash), Some(block));
    }

    /// RPC `latest` after a restart (cold start): reth's persisted head is
    /// the uncommitted B above the last CommitQC's block N, so `latest`
    /// starts at N. A head that is N, or that N is known to descend from,
    /// is taken as it is.
    #[tokio::test(flavor = "current_thread")]
    async fn rpc_latest_starts_at_the_commit_qc_block_below_a_persisted_uncommitted_head() {
        use crate::committed_head::CommittedHeadHandle;
        let ancestor = B256::repeat_byte(0x60);
        let committed = B256::repeat_byte(0x70);
        let uncommitted = B256::repeat_byte(0xB1);
        let links: std::collections::HashMap<B256, (u64, B256)> = [
            (ancestor, (9, B256::repeat_byte(0x50))),
            (committed, (10, ancestor)),
            (uncommitted, (11, committed)),
        ]
        .into();
        let start = |head: B256| {
            let sk = test_key(0x21);
            let validator_info = ValidatorInfo {
                address: Address::with_last_byte(1),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            };
            let (output_tx, output_rx) = mpsc::channel(1024);
            let engine = ConsensusEngine::with_recovered_state(
                0,
                sk,
                EpochManager::new(ValidatorSet::new(&[validator_info], 0)),
                60_000,
                120_000,
                output_tx,
                2,
                test_commit_qc(2, uncommitted),
                test_commit_qc(1, committed),
                0,
                0,
            );
            let (network, _cmd_rx, _prx) = make_test_network();
            let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
            let links = links.clone();
            let mut orch =
                ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
                    .with_fcu_tags(crate::fcu_tags::ForkchoiceTags::new(
                        move |hash| links.get(hash).copied(),
                        || None,
                    ));
            orch.head_block_hash = head;
            let handle = CommittedHeadHandle::default();
            let orch = orch.with_committed_head(handle.clone());
            orch.publish_startup_committed_head();
            handle.current().map(|published| published.hash)
        };
        assert_eq!(
            start(uncommitted),
            Some(committed),
            "the persisted uncommitted B is not served as latest"
        );
        assert_eq!(start(committed), Some(committed));
        assert_eq!(
            start(ancestor),
            Some(ancestor),
            "an execution head below N is served until N executes"
        );
        // A head of unknown lineage is not trusted either.
        assert_eq!(start(B256::repeat_byte(0xEE)), Some(committed));
    }

    /// RPC `latest` start-up decision: JSON-RPC refuses `latest` until the
    /// orchestrator decides; with no head at all it decides, explicitly, to
    /// pass through.
    #[test]
    fn rpc_startup_without_a_head_decides_to_pass_through() {
        use crate::committed_head::{CommittedHeadHandle, HeadState};
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let handle = CommittedHeadHandle::default();
        let orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_committed_head(handle.clone());
        assert_eq!(orch.head_block_hash, B256::ZERO);
        assert_eq!(handle.state(), HeadState::Undecided);
        orch.publish_startup_committed_head();
        assert_eq!(handle.state(), HeadState::PassThrough);
    }

    #[test]
    fn payload_ready_is_bound_to_captured_locked_qc_context() {
        let locked_parent = B256::repeat_byte(0xA1);
        let wrong_parent = B256::repeat_byte(0xB2);
        let child = B256::repeat_byte(0xC3);
        let (engine, output_rx) = make_test_engine_locked_on(locked_parent);
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let stale_context = PayloadBuildContext {
            view: 2,
            parent_hash: wrong_parent,
        };
        orch.building_on_parent = Some(stale_context);
        orch.build_triggered_at = Some(Instant::now());

        assert!(
            !orch.handle_payload_build_ready(PayloadBuildReady {
                context: stale_context,
                block_hash: child,
                kind: ReadyKind::Payload,
            }),
            "a payload from a sibling parent must not enter consensus"
        );
        assert!(
            orch.output_rx.try_recv().is_err(),
            "no proposal may be emitted"
        );
        assert!(
            orch.next_build_at.is_some(),
            "the leader must retry on LockedQC"
        );

        let locked_context = PayloadBuildContext {
            view: 2,
            parent_hash: locked_parent,
        };
        orch.building_on_parent = Some(locked_context);
        orch.build_triggered_at = Some(Instant::now());
        assert!(orch.handle_payload_build_ready(PayloadBuildReady {
            context: locked_context,
            block_hash: child,
            kind: ReadyKind::Payload,
        }));

        let proposal = match orch.output_rx.try_recv().expect("proposal output") {
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(proposal)) => proposal,
            output => panic!("expected Proposal, got {output:?}"),
        };
        assert_eq!(proposal.view, locked_context.view);
        assert_eq!(proposal.block_hash, child);
        assert_eq!(proposal.justify_qc.block_hash, locked_parent);
    }

    /// A Round-1 (prepare-domain) QC for `block_hash` at `view`, signed by
    /// validators `0..3` of the four `test_key(0..4)` validators.
    fn am38_prepare_qc(view: u64, block_hash: B256) -> QuorumCertificate {
        let message = n42_consensus::protocol::quorum::signing_message(view, &block_hash);
        let signatures = (0..3u8)
            .map(|seed| test_key(seed).sign(&message))
            .collect::<Vec<_>>();
        let refs = signatures.iter().collect::<Vec<_>>();
        let aggregate_signature =
            n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap();
        let mut signers = QuorumCertificate::genesis().signers;
        signers.resize(4, false);
        for index in 0..3 {
            signers.set(index, true);
        }
        QuorumCertificate {
            view,
            block_hash,
            aggregate_signature,
            signers,
        }
    }

    /// Validator 2 of four, the leader of view 6, recovered in view 6 with
    /// its lock on `parent` at view 3.
    fn am38_leader_of_view_6(parent: B256) -> ConsensusService {
        let keys: Vec<_> = (0..4u8).map(test_key).collect();
        let validators = keys
            .iter()
            .enumerate()
            .map(|(idx, key)| ValidatorInfo {
                address: Address::with_last_byte(idx as u8),
                bls_public_key: key.public_key(),
                p2p_peer_id: None,
            })
            .collect::<Vec<_>>();
        let (output_tx, output_rx) = mpsc::channel(1024);
        let engine = ConsensusEngine::with_recovered_state(
            2,
            keys[2].clone(),
            EpochManager::new(ValidatorSet::new(&validators, 1)),
            60_000,
            120_000,
            output_tx,
            6,
            am38_prepare_qc(3, parent),
            QuorumCertificate::genesis(),
            0,
            0,
        );
        assert!(engine.is_current_leader());
        assert_eq!(
            engine.current_phase(),
            n42_consensus::protocol::Phase::WaitingForProposal
        );
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
    }

    /// A late current-view Timeout from validator 3 carrying `high_qc`
    /// (AM38 item 1: adopted at once, the view does not change).
    fn am38_late_timeout(orch: &mut ConsensusService, high_qc: QuorumCertificate) {
        let timeout = TimeoutMessage {
            view: 6,
            high_qc,
            sender: 3,
            signature: test_key(3)
                .sign(&n42_consensus::protocol::quorum::timeout_signing_message(6)),
        };
        orch.engine
            .process_event(n42_consensus::ConsensusEvent::Message(
                ConsensusMessage::Timeout(timeout),
            ))
            .expect("a verified late Timeout is accepted");
        assert_eq!(orch.engine.current_view(), 6, "AM38 item 1: no view change");
        while orch.output_rx.try_recv().is_ok() {}
    }

    fn am38_sent_proposal(orch: &mut ConsensusService) -> Option<Proposal> {
        while let Ok(output) = orch.output_rx.try_recv() {
            if let EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(proposal)) = output {
                return Some(proposal);
            }
        }
        None
    }

    /// AM38 item 6 (clarified): the leader's header-view bound
    /// `justify.view < header.view <= view` must hold for the justify that is
    /// actually sent, even when item 1 moves the lock after the leader chose
    /// what to propose and before it sends. gov5's race: the leader decided
    /// on a block, then a late Timeout's high QC re-certified the parent at a
    /// higher view, then the proposal left with that QC as justify.
    ///
    /// Here the leader of view 6 starts a build on its locked parent B (lock
    /// QC(B, 3)); before the payload is ready, a late Timeout re-certifies B
    /// at view 5. The proposal carries QC(B, 5), read when it is built, and
    /// the block's header view is the build view 6 (`seal_built_payload_for_
    /// profile1` / `normalize_built_payload_for_gov5_h2` stamp the build
    /// context's view), so the bound holds: 5 < 6 <= 6. A re-certification
    /// at q >= 6 cannot exist while this leader has not proposed in view 6.
    /// If the late QC instead moves the lock to another block, the payload is
    /// discarded and a fresh build on the new lock is scheduled.
    #[test]
    fn am38_late_timeout_recertifying_parent_before_send_keeps_header_view_bound() {
        let parent = B256::repeat_byte(0xB0);
        let child = B256::repeat_byte(0xC6);
        let context = PayloadBuildContext {
            view: 6,
            parent_hash: parent,
        };

        // Case 1: the parent is re-certified at view 5 between the decision
        // (build start on B) and the send.
        let mut orch = am38_leader_of_view_6(parent);
        orch.building_on_parent = Some(context);
        orch.build_triggered_at = Some(Instant::now());
        am38_late_timeout(&mut orch, am38_prepare_qc(5, parent));
        assert_eq!(
            orch.engine.locked_qc().view,
            5,
            "the late high QC is the lock"
        );
        assert!(orch.handle_payload_build_ready(PayloadBuildReady {
            context,
            block_hash: child,
            kind: ReadyKind::Payload,
        }));
        let proposal = am38_sent_proposal(&mut orch).expect("the leader proposes");
        assert_eq!(proposal.view, 6);
        assert_eq!(proposal.block_hash, child);
        assert_eq!(
            (proposal.justify_qc.view, proposal.justify_qc.block_hash),
            (5, parent),
            "the justify sent is the lock read at send time, not the one at build start"
        );
        let header_view = context.view;
        assert_eq!(
            crate::profile1_header::check_profile1_header_view_bound(
                header_view,
                proposal.justify_qc.view,
                proposal.view,
            ),
            Ok(()),
            "AM38 item 6 holds for the justify actually sent"
        );

        // Case 2: the late high QC certifies another block C at view 5 (B
        // was not the block re-proposed there). The payload built on B would
        // not extend the justify; it is not sent, and a fresh build on C is
        // scheduled.
        let other = B256::repeat_byte(0xC5);
        let mut orch = am38_leader_of_view_6(parent);
        orch.building_on_parent = Some(context);
        orch.build_triggered_at = Some(Instant::now());
        am38_late_timeout(&mut orch, am38_prepare_qc(5, other));
        assert!(!orch.handle_payload_build_ready(PayloadBuildReady {
            context,
            block_hash: child,
            kind: ReadyKind::Payload,
        }));
        assert!(
            am38_sent_proposal(&mut orch).is_none(),
            "no proposal on the old parent"
        );
        assert!(orch.next_build_at.is_some(), "a fresh build is scheduled");
        assert_eq!(
            orch.required_payload_build_context(),
            Some(PayloadBuildContext {
                view: 6,
                parent_hash: other,
            }),
            "the fresh build extends the new lock"
        );
    }

    #[test]
    fn stale_build_completion_cannot_clear_new_view_guard() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let old_context = PayloadBuildContext {
            view: 7,
            parent_hash: B256::repeat_byte(0x71),
        };
        let new_context = PayloadBuildContext {
            view: 8,
            parent_hash: B256::repeat_byte(0x82),
        };
        orch.building_on_parent = Some(new_context);
        orch.build_triggered_at = Some(Instant::now());

        assert!(!orch.handle_payload_build_complete(old_context));
        assert_eq!(orch.building_on_parent, Some(new_context));
        assert!(orch.build_triggered_at.is_some());
        assert!(orch.handle_payload_build_complete(new_context));
        assert!(orch.building_on_parent.is_none());
        assert!(orch.build_triggered_at.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn committed_syncing_payload_requests_missing_execution_ancestors() {
        let (engine, output_rx) = make_test_engine();
        let (network, mut cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let peer = n42_network::PeerId::random();
        let previous_head = B256::repeat_byte(0x11);
        let waiting_hash = B256::repeat_byte(0x22);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.connected_peers.insert(peer);
        orch.head_block_hash = previous_head;
        orch.committed_blocks.push_back(CommittedBlock {
            view: 1,
            block_hash: waiting_hash,
            commit_qc: QuorumCertificate::genesis(),
            payload: Vec::new(),
            payload_len: 0,
            block_data: None,
            validator_changes: None,
            execution_lineage: Vec::new(),
        });
        orch.pending_sidecar_diffs.insert(
            1,
            (
                waiting_hash,
                n42_execution::state_diff::StateDiff::default(),
            ),
        );

        orch.handle_import_done(waiting_hash, 1, ImportOutcome::Syncing, 0)
            .await;

        assert_eq!(orch.head_block_hash, previous_head);
        assert!(
            orch.pending_sidecar_diffs.contains_key(&1),
            "a retryable missing-parent result must preserve the staged sidecar diff"
        );
        let command = tokio::time::timeout(Duration::from_secs(1), cmd_rx.recv())
            .await
            .expect("catch-up sync command should be sent")
            .expect("network command channel should remain open");
        match command {
            NetworkCommand::RequestSync {
                peer: target,
                request,
            } => {
                assert_eq!(target, peer);
                assert_eq!(request.from_view, 1);
                assert_eq!(request.to_view, 1);
                assert_eq!(request.local_committed_view, 0);
            }
            other => panic!("unexpected network command: {other:?}"),
        }
    }

    #[tokio::test]
    async fn committed_valid_fcu_advances_execution_head() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let previous_head = B256::repeat_byte(0x22);
        let valid_hash = B256::repeat_byte(0xEE);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el);
        orch.head_block_hash = previous_head;
        orch.async_finalize_fcu = false;

        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: valid_hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;

        assert_eq!(orch.committed_block_count, 1);
        assert_eq!(orch.head_block_hash, previous_head);
        orch.handle_eager_import_done(valid_hash, 1, previous_head, 1, false, None)
            .await;
        assert_eq!(orch.head_block_hash, valid_hash);
        assert_eq!(orch.execution_validated_head_view, 1);
    }

    #[tokio::test]
    async fn eager_valid_before_commit_advances_head_only_after_commit() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let previous_head = B256::repeat_byte(0x33);
        let eager_hash = B256::repeat_byte(0xEF);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.head_block_hash = previous_head;

        orch.handle_eager_import_done(eager_hash, 1, previous_head, 1, false, None)
            .await;
        assert_eq!(
            orch.head_block_hash, previous_head,
            "speculative eager validity must not move head before commit"
        );

        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: eager_hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;

        assert_eq!(orch.head_block_hash, eager_hash);
        assert_eq!(orch.execution_validated_head_view, 1);
        assert!(orch.eager_execution_validated.is_empty());
    }

    #[tokio::test]
    async fn queued_eager_validity_drained_during_finalize_advances_head() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let previous_head = B256::repeat_byte(0x34);
        let eager_hash = B256::repeat_byte(0xF0);
        let mock_el = Arc::new(MockExecutionLayer::with_fcu_statuses(
            PayloadStatusEnum::Valid,
            [PayloadStatusEnum::Syncing, PayloadStatusEnum::Valid],
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el);
        orch.head_block_hash = previous_head;
        orch.async_finalize_fcu = false;
        orch.eager_import_done_tx
            .send((eager_hash, 1, previous_head, 1, false, None))
            .await
            .expect("queue eager completion");

        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: eager_hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;

        assert_eq!(orch.head_block_hash, eager_hash);
        assert_eq!(orch.execution_validated_head_view, 1);
        assert!(orch.eager_execution_validated.is_empty());
    }

    #[test]
    fn stale_execution_completion_cannot_regress_head() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let newer_hash = B256::repeat_byte(0x44);

        orch.advance_execution_validated_head(2, newer_hash, "test newer completion");
        orch.advance_execution_validated_head(1, B256::repeat_byte(0x45), "test stale completion");

        assert_eq!(orch.head_block_hash, newer_hash);
        assert_eq!(orch.execution_validated_head_view, 2);
    }

    #[tokio::test]
    async fn test_late_recovered_validator_changes_patch_sync_cache() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        let block_hash = B256::repeat_byte(0xA5);
        orch.store_committed_block(15, block_hash, QuorumCertificate::genesis(), None, &[]);

        orch.handle_engine_output(EngineOutput::CommittedBlockValidatorChangesRecovered {
            view: 15,
            block_hash,
            validator_changes: vec![ValidatorChange::Add {
                address: Address::with_last_byte(0x04),
                bls_public_key: test_key(0x44).public_key(),
                p2p_peer_id: None,
            }],
        })
        .await;

        assert_eq!(orch.committed_blocks.len(), 1);
        assert!(orch.committed_blocks[0].validator_changes.is_some());
        assert_eq!(
            orch.committed_blocks[0]
                .validator_changes
                .as_ref()
                .expect("validator changes should be patched")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn test_handle_engine_output_view_changed() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.handle_engine_output(EngineOutput::ViewChanged { new_view: 5 })
            .await;
    }

    /// AM38 item 9: a view change by TC writes the current view and `c` to
    /// the snapshot right away (not only at the next commit), and a node
    /// restored from it refuses to propose at or below that view.
    #[tokio::test]
    async fn am38_view_change_by_tc_persists_view_and_c_for_restart() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consensus_state.json");
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_state_persistence(path.clone());

        // Single validator: its own timeout is a quorum, the TC moves it on.
        orch.engine.on_timeout().unwrap();
        orch.engine.on_timeout().unwrap();
        let view = orch.engine.current_view();
        assert_eq!(view, 3);
        assert_eq!(orch.engine.consecutive_timeouts(), 2);
        assert!(
            crate::persistence::load_consensus_state(&path)
                .unwrap()
                .is_none()
        );

        orch.handle_engine_output(EngineOutput::ViewChanged { new_view: view })
            .await;
        let snapshot = crate::persistence::load_consensus_state(&path)
            .unwrap()
            .expect("the view change wrote a snapshot");
        assert_eq!(snapshot.current_view, 3);
        assert_eq!(snapshot.consecutive_timeouts, 2);

        // Restart from it: same view and `c`, and no proposal in that view.
        let sk = test_key(0x11);
        let validator_set = ValidatorSet::new(
            &[ValidatorInfo {
                address: Address::with_last_byte(1),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            }],
            0,
        );
        let (output_tx, mut restarted_rx) = mpsc::channel(64);
        let mut restarted = ConsensusEngine::with_recovered_state(
            0,
            sk,
            EpochManager::new(validator_set),
            60_000,
            120_000,
            output_tx,
            snapshot.current_view,
            snapshot.locked_qc,
            snapshot.last_committed_qc,
            snapshot.consecutive_timeouts,
            snapshot.last_voted_view,
        );
        restarted.set_proposal_floor(snapshot.current_view);
        assert_eq!(restarted.current_view(), 3);
        assert_eq!(restarted.consecutive_timeouts(), 2);
        restarted
            .process_event(n42_consensus::ConsensusEvent::BlockReady(
                B256::repeat_byte(0xA3),
                None,
            ))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| restarted_rx.try_recv().ok()).collect();
        assert!(
            !outputs.iter().any(|output| matches!(
                output,
                EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
            )),
            "{outputs:?}"
        );
        // The next view is above the floor: the TC that leaves view 3 lets
        // it propose in view 4.
        restarted.on_timeout().unwrap();
        assert_eq!(restarted.current_view(), 4);
        while restarted_rx.try_recv().is_ok() {}
        restarted
            .process_event(n42_consensus::ConsensusEvent::BlockReady(
                B256::repeat_byte(0xA4),
                None,
            ))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| restarted_rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|output| matches!(
            output,
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(p)) if p.view == 4
        )));
    }

    /// AM38 item 9 / E15: an orchestrator whose state file cannot be
    /// written (its parent is a regular file), as leader of a locked parent.
    fn am38_unpersistable_leader(
        locked_parent: B256,
    ) -> (
        ConsensusService,
        Arc<MockExecutionLayer>,
        tempfile::TempDir,
        std::path::PathBuf,
    ) {
        let (engine, output_rx) = make_test_engine_locked_on(locked_parent);
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_state_persistence(blocker.join("consensus_state.json"));
        orch.el = Some(mock_el.clone());
        (orch, mock_el, dir, blocker)
    }

    fn drain_proposals(orch: &mut ConsensusService) -> Vec<u64> {
        std::iter::from_fn(|| orch.output_rx.try_recv().ok())
            .filter_map(|output| match output {
                EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(p)) => Some(p.view),
                _ => None,
            })
            .collect()
    }

    /// AM38 item 9 / E15: after the view change into v fails to persist, the
    /// leader of v builds nothing and proposes nothing in v (a restart would
    /// restore a lower view and could propose a second block in v). Once a
    /// later view change persists, production resumes.
    #[tokio::test]
    async fn am38_unpersisted_view_refuses_production_until_a_later_persist() {
        let locked_parent = B256::repeat_byte(0xA1);
        let (mut orch, mock_el, _dir, blocker) = am38_unpersistable_leader(locked_parent);
        assert_eq!(orch.engine.current_view(), 2);
        assert!(orch.engine.is_current_leader());

        orch.handle_engine_output(EngineOutput::ViewChanged { new_view: 2 })
            .await;
        assert!(
            !blocker.join("consensus_state.json").exists(),
            "the persist failed"
        );
        // Every production path refuses view 2.
        orch.do_trigger_payload_build(None).await;
        let context = PayloadBuildContext {
            view: 2,
            parent_hash: locked_parent,
        };
        orch.build_on_output(context).await;
        assert!(mock_el.build_parents().is_empty(), "no build in view 2");
        assert!(!orch.handle_payload_build_ready(PayloadBuildReady {
            context,
            block_hash: B256::repeat_byte(0xC2),
            kind: ReadyKind::Payload,
        }));
        assert!(
            drain_proposals(&mut orch).is_empty(),
            "no proposal in view 2"
        );

        // The disk recovers; the TC that leaves view 2 is persisted in view 3.
        std::fs::remove_file(&blocker).unwrap();
        orch.engine.on_timeout().unwrap();
        assert_eq!(orch.engine.current_view(), 3);
        orch.handle_engine_output(EngineOutput::ViewChanged { new_view: 3 })
            .await;
        let state_path = blocker.join("consensus_state.json");
        let snapshot = crate::persistence::load_consensus_state(&state_path)
            .unwrap()
            .expect("view 3 persisted");
        assert_eq!(snapshot.current_view, 3);

        orch.building_on_parent = None;
        orch.do_trigger_payload_build(None).await;
        assert!(
            mock_el.build_parents().contains(&locked_parent),
            "the leader builds in view 3"
        );
        let context = PayloadBuildContext {
            view: 3,
            parent_hash: locked_parent,
        };
        drain_proposals(&mut orch);
        assert!(orch.handle_payload_build_ready(PayloadBuildReady {
            context,
            block_hash: B256::repeat_byte(0xC3),
            kind: ReadyKind::Payload,
        }));
        assert_eq!(drain_proposals(&mut orch), vec![3]);
    }

    /// AM38 item 9 / E15: the persist is retried before producing; when the
    /// retry succeeds the leader proposes in the same view.
    #[tokio::test]
    async fn am38_unpersisted_view_produces_after_a_successful_retry() {
        let locked_parent = B256::repeat_byte(0xA1);
        let (mut orch, _mock_el, _dir, blocker) = am38_unpersistable_leader(locked_parent);
        orch.handle_engine_output(EngineOutput::ViewChanged { new_view: 2 })
            .await;
        let context = PayloadBuildContext {
            view: 2,
            parent_hash: locked_parent,
        };
        let ready = PayloadBuildReady {
            context,
            block_hash: B256::repeat_byte(0xC2),
            kind: ReadyKind::Payload,
        };
        assert!(!orch.handle_payload_build_ready(ready));
        assert!(drain_proposals(&mut orch).is_empty());

        std::fs::remove_file(&blocker).unwrap();
        assert!(orch.handle_payload_build_ready(ready));
        assert_eq!(drain_proposals(&mut orch), vec![2]);
        let state_path = blocker.join("consensus_state.json");
        let snapshot = crate::persistence::load_consensus_state(&state_path)
            .unwrap()
            .expect("the retry persisted view 2");
        assert_eq!(snapshot.current_view, 2);
    }

    #[test]
    fn attaching_epoch_schedule_pre_stages_first_rotation() {
        let current_key = test_key(0x31);
        let current = ValidatorInfo {
            address: Address::with_last_byte(0x31),
            bls_public_key: current_key.public_key(),
            p2p_peer_id: None,
        };
        let next_validators = vec![
            current.clone(),
            ValidatorInfo {
                address: Address::with_last_byte(0x32),
                bls_public_key: test_key(0x32).public_key(),
                p2p_peer_id: None,
            },
        ];
        let dir = tempfile::tempdir().unwrap();
        let schedule_path = dir.path().join("epoch_schedule.json");
        let json = serde_json::json!([{
            "start_epoch": 1,
            "validators": next_validators,
            "fault_tolerance": 0,
        }]);
        std::fs::write(&schedule_path, serde_json::to_vec(&json).unwrap()).unwrap();
        let schedule = EpochSchedule::load(&schedule_path)
            .unwrap()
            .expect("schedule should load");

        let (output_tx, output_rx) = mpsc::channel(64);
        let engine = ConsensusEngine::with_epoch_manager(
            0,
            current_key,
            EpochManager::with_epoch_length(ValidatorSet::new(&[current], 0), 30),
            60_000,
            120_000,
            output_tx,
        );
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_epoch_schedule(schedule);

        assert!(orch.engine.epoch_manager().has_staged_next());
        assert_eq!(
            orch.engine
                .epoch_manager()
                .peek_next_set()
                .expect("epoch 1 should be staged")
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn test_epoch_transition_refreshes_expected_validator_peers() {
        let (engine, output_rx) = make_test_engine();
        let (network, mut cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        let peer0 = Keypair::generate_ed25519().public().to_peer_id();
        let peer1 = Keypair::generate_ed25519().public().to_peer_id();
        let next_validators = vec![
            ValidatorInfo {
                address: Address::with_last_byte(0x10),
                bls_public_key: test_key(0x20).public_key(),
                p2p_peer_id: Some(peer0.to_string()),
            },
            ValidatorInfo {
                address: Address::with_last_byte(0x11),
                bls_public_key: test_key(0x21).public_key(),
                p2p_peer_id: Some(peer1.to_string()),
            },
        ];
        orch.engine
            .epoch_manager_mut()
            .stage_next_epoch(&next_validators, 0)
            .unwrap();
        assert!(orch.engine.epoch_manager_mut().advance_epoch());

        orch.handle_engine_output(EngineOutput::EpochTransition {
            new_epoch: 1,
            validator_count: 2,
        })
        .await;

        match cmd_rx.try_recv().expect("expected network refresh command") {
            NetworkCommand::ReplaceExpectedValidatorPeers { peers } => {
                assert_eq!(peers.get(&0), Some(&peer0));
                assert_eq!(peers.get(&1), Some(&peer1));
            }
            other => panic!("expected ReplaceExpectedValidatorPeers, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_epoch_transition_clears_expected_validator_peers_when_strict_binding_missing() {
        let (engine, output_rx) = make_test_engine();
        let (network, mut cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_allow_deterministic_validator_peers(false);

        let next_validators = vec![
            ValidatorInfo {
                address: Address::with_last_byte(0x20),
                bls_public_key: test_key(0x22).public_key(),
                p2p_peer_id: None,
            },
            ValidatorInfo {
                address: Address::with_last_byte(0x21),
                bls_public_key: test_key(0x23).public_key(),
                p2p_peer_id: None,
            },
        ];
        orch.engine
            .epoch_manager_mut()
            .stage_next_epoch(&next_validators, 0)
            .unwrap();
        assert!(orch.engine.epoch_manager_mut().advance_epoch());

        orch.handle_engine_output(EngineOutput::EpochTransition {
            new_epoch: 1,
            validator_count: 2,
        })
        .await;

        match cmd_rx.try_recv().expect("expected network refresh command") {
            NetworkCommand::ReplaceExpectedValidatorPeers { peers } => {
                assert!(peers.is_empty());
            }
            other => panic!("expected ReplaceExpectedValidatorPeers, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_orchestrator_exits_on_net_event_channel_close() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (net_event_tx, net_event_rx) = mpsc::channel::<NetworkEvent>(8192);
        let orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        drop(net_event_tx);

        let result = tokio::time::timeout(Duration::from_secs(5), orch.run()).await;
        assert!(
            result.is_ok(),
            "orchestrator should exit when network event channel is closed"
        );
    }

    #[tokio::test]
    async fn test_orchestrator_processes_peer_events() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (net_event_tx, net_event_rx) = mpsc::channel::<NetworkEvent>(8192);
        let orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        let peer_id = libp2p::PeerId::random();
        net_event_tx
            .try_send(NetworkEvent::PeerConnected(peer_id))
            .unwrap();
        drop(net_event_tx);

        let result = tokio::time::timeout(Duration::from_secs(5), orch.run()).await;
        assert!(
            result.is_ok(),
            "orchestrator should exit after processing events"
        );
    }

    fn make_test_orchestrator_with_state(
        state: Option<Arc<SharedConsensusState>>,
    ) -> ConsensusService {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.consensus_state = state;
        orch
    }

    #[test]
    fn pending_and_recent_block_caches_share_the_same_allocation() {
        let mut orch = make_test_orchestrator_with_state(None);
        let parent_hash = B256::repeat_byte(0x31);
        let block_hash = B256::repeat_byte(0x32);
        let data = Arc::new(test_block_data(parent_hash, block_hash, 2));

        assert!(orch.cache_pending_block_data(block_hash, Arc::clone(&data), &[block_hash]));

        let pending = Arc::clone(
            orch.pending_block_data
                .get(&block_hash)
                .expect("block is retained for execution"),
        );
        let recent = Arc::clone(
            &orch
                .recent_block_data
                .back()
                .expect("block is retained for lineage")
                .block_data,
        );
        assert!(Arc::ptr_eq(&data, &pending));
        assert!(Arc::ptr_eq(&pending, &recent));

        let expected_payload = bincode::deserialize::<BlockDataBroadcast>(data.as_slice())
            .expect("test block data decodes")
            .payload_json;
        orch.store_committed_block(2, block_hash, QuorumCertificate::genesis(), None, &[]);
        let committed = orch.committed_blocks.back().expect("commit ring entry");
        assert!(
            committed.payload.is_empty(),
            "hot path must not copy payload"
        );
        assert!(Arc::ptr_eq(
            &pending,
            committed.block_data.as_ref().expect("shared envelope")
        ));
        assert_eq!(committed.retained_payload(), expected_payload);
    }

    #[test]
    fn test_cache_pending_block_data_preserves_protected_hash_when_full() {
        let mut orch = make_test_orchestrator_with_state(None);
        let protected_hash = B256::repeat_byte(0x00);
        for byte in 0..super::execution_bridge::MAX_PENDING_BLOCK_DATA {
            let hash = B256::repeat_byte(byte as u8);
            orch.pending_block_data
                .insert(hash, vec![byte as u8].into());
        }

        let incoming_hash = B256::repeat_byte(0xff);
        assert!(orch.cache_pending_block_data(incoming_hash, vec![0xff], &[protected_hash]));

        assert_eq!(
            orch.pending_block_data.len(),
            super::execution_bridge::MAX_PENDING_BLOCK_DATA
        );
        assert!(orch.pending_block_data.contains_key(&protected_hash));
        assert!(orch.pending_block_data.contains_key(&incoming_hash));
        assert!(
            !orch
                .pending_block_data
                .contains_key(&B256::repeat_byte(0x01))
        );
    }

    #[test]
    fn test_leader_payload_drain_preserves_finalizing_hash_when_full() {
        let mut orch = make_test_orchestrator_with_state(None);
        for byte in 1..=super::execution_bridge::MAX_PENDING_BLOCK_DATA {
            let hash = B256::repeat_byte(byte as u8);
            orch.pending_block_data
                .insert(hash, vec![byte as u8].into());
        }

        let finalizing_hash = B256::repeat_byte(0x00);
        let later_hash = B256::repeat_byte(0xff);
        orch.leader_payload_tx
            .try_send((finalizing_hash, b"target".to_vec().into()))
            .expect("leader payload channel should accept target");
        orch.leader_payload_tx
            .try_send((later_hash, b"later".to_vec().into()))
            .expect("leader payload channel should accept later payload");

        orch.drain_leader_payload_rx(&[finalizing_hash]);

        assert_eq!(
            orch.pending_block_data
                .get(&finalizing_hash)
                .map(|data| data.as_slice()),
            Some(&b"target"[..])
        );
        assert_eq!(
            orch.pending_block_data.len(),
            super::execution_bridge::MAX_PENDING_BLOCK_DATA
        );
        assert!(orch.pending_block_data.contains_key(&later_hash));
        assert!(
            !orch
                .pending_block_data
                .contains_key(&B256::repeat_byte(0x01))
        );
    }

    #[test]
    fn committed_block_ring_is_bounded_by_bytes_after_the_newest_blocks() {
        let entry = |view: u64, bytes: usize| CommittedBlock {
            view,
            block_hash: B256::from(U256::from(view)),
            commit_qc: QuorumCertificate::genesis(),
            payload: Vec::new(),
            payload_len: 0,
            block_data: Some(Arc::new(vec![0u8; bytes])),
            validator_changes: None,
            execution_lineage: Vec::new(),
        };
        let mut ring = VecDeque::new();
        for view in 0..200 {
            ring.push_back(entry(view, 1_000));
            state_mgmt::trim_committed_blocks(&mut ring, 10_000, 100_000);
        }
        // 100 entries of 1,000 bytes fit the budget; the oldest left first.
        assert_eq!(ring.len(), 100);
        assert_eq!(ring.front().map(|block| block.view), Some(100));
        assert_eq!(ring.back().map(|block| block.view), Some(199));

        // Blocks larger than the whole budget still keep the newest 64.
        for view in 200..300 {
            ring.push_back(entry(view, 1_000_000));
            state_mgmt::trim_committed_blocks(&mut ring, 10_000, 100_000);
        }
        assert_eq!(ring.len(), 64);
        assert_eq!(ring.back().map(|block| block.view), Some(299));

        // The entry cap still applies to small blocks.
        let retained = state_mgmt::trim_committed_blocks(&mut ring, 10, usize::MAX);
        assert_eq!(ring.len(), 10);
        assert_eq!(retained, 10 * 1_000_000);
    }

    #[test]
    fn leader_payload_drain_backfills_committed_sync_payload() {
        let mut orch = make_test_orchestrator_with_state(None);
        let parent_hash = B256::repeat_byte(0x31);
        let block_hash = B256::repeat_byte(0x32);
        let data = test_block_data(parent_hash, block_hash, 2);
        let expected_payload = bincode::deserialize::<BlockDataBroadcast>(&data)
            .expect("test broadcast decodes")
            .payload_json;
        orch.committed_blocks.push_back(CommittedBlock {
            view: 2,
            block_hash,
            commit_qc: QuorumCertificate::genesis(),
            payload: Vec::new(),
            payload_len: 0,
            block_data: None,
            validator_changes: None,
            execution_lineage: Vec::new(),
        });
        orch.leader_payload_tx
            .try_send((block_hash, data.into()))
            .expect("leader payload channel should accept block");

        orch.drain_leader_payload_rx(&[block_hash]);

        assert_eq!(
            orch.committed_blocks[0].retained_payload(),
            expected_payload
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn committed_child_uses_execution_number_when_ancestor_payload_is_missing() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let durable_head = B256::repeat_byte(0x53);
        let missing_parent = B256::repeat_byte(0x54);
        let committed_hash = B256::repeat_byte(0x55);
        let data = test_block_data_at_number(missing_parent, committed_hash, 145, 145);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.head_block_hash = durable_head;
        orch.committed_block_count = 143;
        assert!(orch.cache_pending_block_data(committed_hash, data, &[committed_hash]));

        orch.handle_block_committed(
            145,
            committed_hash,
            test_commit_qc(145, committed_hash),
            None,
        )
        .await;

        assert_eq!(
            orch.committed_block_count, 145,
            "the child payload reveals the real execution height even before its parent is recovered"
        );
        assert_eq!(orch.head_block_hash, durable_head);
        assert_eq!(orch.committed_blocks.len(), 1);
        assert_eq!(
            orch.committed_blocks[0].execution_lineage.len(),
            0,
            "an incomplete raw ancestry is not retained as a trusted recovery lineage"
        );
    }

    #[tokio::test]
    async fn test_block_committed_updates_shared_state() {
        let vs = ValidatorSet::new(&[], 0);
        let state = Arc::new(SharedConsensusState::new(vs));
        let mut orch = make_test_orchestrator_with_state(Some(state.clone()));

        assert!(
            state.load_committed_qc().is_none(),
            "should start with no QC"
        );

        let commit_qc = QuorumCertificate::genesis();
        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: B256::repeat_byte(0xEE),
            commit_qc,
            validator_changes: None,
        })
        .await;

        assert!(
            state.load_committed_qc().is_some(),
            "should have QC after commit"
        );
    }

    #[tokio::test]
    async fn committed_waits_for_execution_ready_before_finalized_fcu() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el.clone());
        orch.async_finalize_fcu = false;
        let block_hash = B256::repeat_byte(0xc1);

        orch.handle_block_committed(1, block_hash, test_commit_qc(1, block_hash), None)
            .await;

        assert!(mock_el.fcu_heads().is_empty());
        assert_eq!(
            orch.async_commit_states.get(&1).map(|state| state.stage),
            Some(AsyncCommitStage::Committed)
        );

        orch.handle_eager_import_done(block_hash, 1, B256::ZERO, 1, false, None)
            .await;

        assert_eq!(mock_el.fcu_heads(), vec![block_hash]);
        assert_eq!(
            orch.async_commit_states.get(&1).map(|state| state.stage),
            Some(AsyncCommitStage::Finalized)
        );
    }

    #[tokio::test]
    async fn late_failed_fcu_cannot_reopen_a_normally_finalized_commit() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        let hash = B256::repeat_byte(0xc2);
        orch.handle_block_committed(1, hash, test_commit_qc(1, hash), None)
            .await;
        orch.handle_eager_import_done(hash, 1, B256::ZERO, 1, false, None)
            .await;
        assert!(orch.h2_v4_catchup_finalized.is_empty());
        assert_eq!(
            orch.async_commit_states[&1].stage,
            AsyncCommitStage::Finalized
        );
        orch.handle_finalize_done(1, hash, test_commit_qc(1, hash), false)
            .await;
        assert_eq!(
            orch.async_commit_states[&1].stage,
            AsyncCommitStage::Finalized
        );
        assert_eq!(mock.fcu_heads(), vec![hash]);
    }

    #[tokio::test]
    async fn execution_ready_children_finalize_in_commit_order() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el.clone());
        orch.async_finalize_fcu = false;
        let first = B256::repeat_byte(0xd1);
        let second = B256::repeat_byte(0xd2);
        orch.handle_block_committed(1, first, test_commit_qc(1, first), None)
            .await;
        orch.handle_block_committed(2, second, test_commit_qc(2, second), None)
            .await;

        orch.handle_eager_import_done(second, 2, first, 2, false, None)
            .await;
        assert!(mock_el.fcu_heads().is_empty());

        orch.handle_eager_import_done(first, 1, B256::ZERO, 1, false, None)
            .await;
        assert_eq!(mock_el.fcu_heads(), vec![first, second]);
    }

    #[tokio::test]
    async fn execution_ready_marks_every_view_reusing_the_same_block() {
        let mut orch = make_test_orchestrator_with_state(None);
        let block_hash = B256::repeat_byte(0xd3);
        orch.handle_block_committed(1, block_hash, test_commit_qc(1, block_hash), None)
            .await;
        orch.handle_block_committed(2, block_hash, test_commit_qc(2, block_hash), None)
            .await;

        orch.handle_eager_import_done(block_hash, 1, B256::ZERO, 1, false, None)
            .await;

        assert!(orch.async_commit_states.values().all(|state| {
            state.block_hash != block_hash || state.stage == AsyncCommitStage::Finalized
        }));
    }

    /// mxc3 J-n26: the timed-out view's block (A, height 85) reaches the
    /// follower after the TC and is validated; the next view's proposal (B)
    /// is a fork sibling at the same height. B must still go to the
    /// execution layer, report its eager completion (which releases an H2
    /// commit vote) and finalize when committed.
    #[tokio::test]
    async fn a_late_block_does_not_hide_the_re_proposal_at_its_height() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el.clone());
        orch.async_finalize_fcu = false;
        let parent = B256::repeat_byte(0x71);
        let late = B256::repeat_byte(0x4b);
        let re_proposal = B256::repeat_byte(0xac);

        async fn next_eager_done(orch: &mut ConsensusService) -> B256 {
            tokio::time::timeout(Duration::from_secs(5), orch.eager_import_done_rx.recv())
                .await
                .expect("eager import completes")
                .expect("eager import channel open")
                .0
        }

        orch.handle_block_data(test_block_data_at_number(parent, late, 91, 85))
            .await;
        assert_eq!(next_eager_done(&mut orch).await, late);

        orch.handle_block_data(test_block_data_at_number(parent, re_proposal, 92, 85))
            .await;
        assert_eq!(next_eager_done(&mut orch).await, re_proposal);
        assert_eq!(mock_el.new_payload_hashes(), vec![late, re_proposal]);

        orch.handle_block_committed(92, re_proposal, test_commit_qc(92, re_proposal), None)
            .await;
        orch.handle_eager_import_done(re_proposal, 1, parent, 85, false, None)
            .await;
        assert_eq!(mock_el.fcu_heads(), vec![re_proposal]);
        assert_eq!(
            orch.async_commit_states.get(&92).map(|state| state.stage),
            Some(AsyncCommitStage::Finalized)
        );

        // The same block delivered again is not executed a second time.
        orch.pending_block_data.remove(&late);
        orch.handle_block_data(test_block_data_at_number(parent, late, 91, 85))
            .await;
        tokio::task::yield_now().await;
        let late_imports = mock_el
            .new_payload_hashes()
            .into_iter()
            .filter(|hash| *hash == late)
            .count();
        assert_eq!(late_imports, 1);
    }

    fn own_block_report(kind: ReadyKind, view: u64) -> PayloadBuildReady {
        PayloadBuildReady {
            context: PayloadBuildContext {
                view,
                parent_hash: B256::repeat_byte(0x0A),
            },
            block_hash: B256::repeat_byte(0x0B),
            kind,
        }
    }

    #[test]
    fn a_sealed_own_block_starts_its_child_on_its_output() {
        let sealed = own_block_report(ReadyKind::OwnBlockSealed, 5);
        let child = PayloadBuildContext {
            view: 6,
            parent_hash: sealed.block_hash,
        };
        assert_eq!(
            ahead_step(&sealed, 5, 1, true, true, false),
            AheadStep::BuildOnOutput(child)
        );
        // Switched off, a sealed block starts nothing.
        assert_eq!(ahead_step(&sealed, 5, 1, true, false, false), AheadStep::Skip);
        // Not the next leader, or the view has moved on.
        assert_eq!(ahead_step(&sealed, 5, 1, false, true, false), AheadStep::Skip);
        assert_eq!(ahead_step(&sealed, 6, 1, true, true, false), AheadStep::Skip);
        // The block's own view has not started: one block ahead at most.
        assert_eq!(ahead_step(&sealed, 4, 1, true, true, false), AheadStep::Hold);
        // A child already built starts nothing.
        assert_eq!(ahead_step(&sealed, 5, 1, true, true, true), AheadStep::Skip);
        // A proposal release is never a reason to build ahead.
        let payload = own_block_report(ReadyKind::Payload, 5);
        assert_eq!(ahead_step(&payload, 5, 1, true, true, false), AheadStep::Skip);
    }

    #[test]
    fn two_blocks_ahead_build_on_the_next_views_output() {
        // Block of view 6 sealed while view 5 is current: its child, of view
        // 7, is built on its output.
        let sealed = own_block_report(ReadyKind::OwnBlockSealed, 6);
        let child = PayloadBuildContext {
            view: 7,
            parent_hash: sealed.block_hash,
        };
        assert_eq!(
            ahead_step(&sealed, 5, 2, true, true, false),
            AheadStep::BuildOnOutput(child)
        );
        assert_eq!(ahead_step(&sealed, 5, 1, true, true, false), AheadStep::Hold);
        // Two blocks ahead at most.
        let further = own_block_report(ReadyKind::OwnBlockSealed, 7);
        assert_eq!(ahead_step(&further, 5, 2, true, true, false), AheadStep::Hold);
        assert_eq!(
            ahead_step(&further, 6, 2, true, true, false),
            AheadStep::BuildOnOutput(PayloadBuildContext {
                view: 8,
                parent_hash: further.block_hash
            })
        );
        // The validation of a block whose child is under way only moves
        // the head; without a build of the child it waits for its view.
        let validated = own_block_report(ReadyKind::OwnBlockValidated, 6);
        assert_eq!(
            ahead_step(&validated, 5, 2, true, true, true),
            AheadStep::AnnounceHead
        );
        assert_eq!(ahead_step(&validated, 5, 2, true, true, false), AheadStep::Hold);
        assert_eq!(
            ahead_step(&validated, 6, 2, true, true, false),
            AheadStep::Build(child)
        );
        // Not leading the view after the block's.
        assert_eq!(ahead_step(&sealed, 5, 2, false, true, false), AheadStep::Skip);
    }

    #[test]
    fn a_sealed_own_block_guards_its_own_view_before_its_child_starts() {
        // run148: the child build on the output took over `ahead_building`
        // while the block's proposal was still pending; the block's own view
        // then started a second build on the block's parent.
        let sealed = own_block_report(ReadyKind::OwnBlockSealed, 5);
        assert_eq!(own_block_guards(&sealed, 5), (Some(sealed.context), None));
        assert_eq!(own_block_guards(&sealed, 4), (Some(sealed.context), None));
        assert_eq!(own_block_guards(&sealed, 6), (None, None));
        let validated = own_block_report(ReadyKind::OwnBlockValidated, 5);
        assert_eq!(
            own_block_guards(&validated, 5),
            (
                Some(validated.context),
                Some((validated.block_hash, validated.context.parent_hash))
            )
        );
    }

    #[test]
    fn a_validated_own_block_builds_its_child_once() {
        let validated = own_block_report(ReadyKind::OwnBlockValidated, 5);
        let child = PayloadBuildContext {
            view: 6,
            parent_hash: validated.block_hash,
        };
        assert_eq!(
            ahead_step(&validated, 5, 1, true, true, false),
            AheadStep::Build(child)
        );
        assert_eq!(
            ahead_step(&validated, 5, 1, true, true, true),
            AheadStep::AnnounceHead,
            "the child is built already"
        );
        assert_eq!(ahead_step(&validated, 4, 1, true, true, false), AheadStep::Hold);
    }

    #[test]
    fn a_produced_child_held_for_its_view_covers_its_parent() {
        let mut orch = make_test_orchestrator_with_state(None);
        let validated = own_block_report(ReadyKind::OwnBlockValidated, 5);
        let child = PayloadBuildContext {
            view: 6,
            parent_hash: validated.block_hash,
        };
        // The child was built on the output, produced, and its record ended.
        orch.ahead.hold_payload(PayloadBuildReady {
            context: child,
            block_hash: B256::repeat_byte(0x0D),
            kind: ReadyKind::Payload,
        });
        assert!(orch.ahead.child_covered(child));
        assert!(orch.ahead.output_build(child).is_none());
    }

    #[test]
    fn a_build_on_output_without_a_payload_falls_back_to_the_validated_block() {
        let mut orch = make_test_orchestrator_with_state(None);
        let validated = own_block_report(ReadyKind::OwnBlockValidated, 5);
        let child = PayloadBuildContext {
            view: 6,
            parent_hash: validated.block_hash,
        };
        orch.ahead.start_output_build(child);
        orch.ahead.output_build_mut(child).unwrap().validated = Some(validated);
        let other = PayloadBuildContext { view: 7, ..child };
        assert_eq!(orch.take_failed_output_build(other), None);
        assert!(orch.ahead.output_build(child).is_some(), "another build's end keeps the record");
        assert_eq!(orch.take_failed_output_build(child), Some(validated));
        assert!(orch.ahead.output_build(child).is_none());

        // A build that released its payload needs no second build.
        orch.ahead.start_output_build(child);
        orch.ahead.output_build_mut(child).unwrap().validated = Some(validated);
        orch.ahead.start_building(child);
        orch.handle_payload_build_ready(PayloadBuildReady {
            context: child,
            block_hash: B256::repeat_byte(0x0D),
            kind: ReadyKind::Payload,
        });
        assert!(orch.ahead.output_build(child).is_some_and(|build| build.produced));
        assert!(orch.ahead.building_on(child.parent_hash).is_none());
        assert_eq!(orch.take_failed_output_build(child), None);
    }

    #[tokio::test]
    async fn a_view_change_releases_the_held_payload_and_keeps_the_next_one() {
        let mut orch = make_test_orchestrator_with_state(None);
        let view = orch.engine.current_view();
        let required = orch.required_payload_build_context().expect("genesis context");
        let first = PayloadBuildReady {
            context: PayloadBuildContext { view, ..required },
            block_hash: B256::repeat_byte(0x21),
            kind: ReadyKind::Payload,
        };
        let second = PayloadBuildReady {
            context: PayloadBuildContext {
                view: view + 1,
                parent_hash: first.block_hash,
            },
            block_hash: B256::repeat_byte(0x22),
            kind: ReadyKind::Payload,
        };
        orch.ahead.hold_payload(second);
        orch.ahead.hold_payload(first);
        // The released payload goes to consensus; the next view's waits.
        orch.take_ahead_build(view).await;
        assert_eq!(orch.ahead.ready, vec![second]);
    }

    #[tokio::test]
    async fn test_block_ready_channel() {
        let mut orch = make_test_orchestrator_with_state(None);
        let block_ready_tx = orch.block_ready_tx.clone();

        let test_hash = B256::repeat_byte(0xFF);
        let ready = PayloadBuildReady {
            context: PayloadBuildContext {
                view: 7,
                parent_hash: B256::repeat_byte(0xEE),
            },
            block_hash: test_hash,
            kind: ReadyKind::Payload,
        };
        block_ready_tx.send(ready).await.unwrap();

        let received = orch.block_ready_rx.try_recv();
        assert!(received.is_ok(), "should receive BlockReady context");
        assert_eq!(received.unwrap(), ready);
    }

    #[test]
    fn test_restore_failed_tx_forward_batch_preserves_recent_suffix() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        let txs: Vec<Vec<u8>> = (0..5000)
            .map(|i| vec![(i & 0xff) as u8, ((i >> 8) & 0xff) as u8])
            .collect();
        let expected_tail = txs[2952..].to_vec();

        orch.restore_failed_tx_forward_batch(txs, 1);

        assert_eq!(orch.tx_forward_buffer.len(), 2048);
        assert_eq!(orch.tx_forward_buffer, expected_tail);
    }

    #[test]
    fn test_missing_tx_forward_leader_warns_once_per_view() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        assert!(orch.should_warn_missing_tx_forward_leader(41));
        assert!(!orch.should_warn_missing_tx_forward_leader(41));
        assert!(orch.should_warn_missing_tx_forward_leader(42));
        assert!(!orch.should_warn_missing_tx_forward_leader(42));
    }

    #[tokio::test]
    async fn test_sync_timeout_resets_in_flight() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        orch.connected_peers.insert(libp2p::PeerId::random());
        orch.sync_in_flight = true;
        orch.sync_started_at =
            Some(Instant::now() - state_mgmt::sync_request_timeout() - Duration::from_secs(1));

        orch.initiate_sync(1, 10);

        assert!(orch.sync_in_flight, "new sync request should be in flight");
        let started = orch.sync_started_at.expect("sync_started_at should be set");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "sync_started_at should be recent after timeout reset"
        );
    }

    #[tokio::test]
    async fn independent_sync_deadline_refans_out_the_original_range() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let peers = [libp2p::PeerId::random(), libp2p::PeerId::random()];
        orch.connected_peers.extend(peers);
        orch.sync_in_flight = true;
        orch.sync_started_at =
            Some(Instant::now() - state_mgmt::sync_request_timeout() - Duration::from_secs(1));
        orch.sync_request_range = Some((41, 47));
        orch.sync_requested_peers.insert(peers[0]);

        orch.retry_expired_sync_request();

        assert!(orch.sync_in_flight);
        assert_eq!(orch.sync_request_range, Some((41, 47)));
        assert_eq!(orch.sync_requested_peers, peers.into_iter().collect());
        assert!(
            orch.sync_started_at
                .expect("replacement request has a deadline")
                .elapsed()
                < Duration::from_secs(2)
        );
    }

    fn test_h2_identity() -> n42_network::h2_v4::H2V4ChainIdentity {
        n42_network::h2_v4::H2V4ChainIdentity {
            chain_id: 42,
            genesis_hash: B256::repeat_byte(0x42),
        }
    }

    /// A block-data envelope is unauthenticated bincode: `block_hash` is a
    /// self-declared field, and nothing has checked it against the payload by
    /// the time `handle_block_data` returns. Retiring a Gov5 fetch on it would
    /// let anyone who can reach this port cancel an in-flight ancestry fetch —
    /// and suppress re-requests for 30s — by gossiping a forged envelope
    /// carrying the victim's target hash.
    #[tokio::test]
    async fn forged_block_data_envelope_cannot_retire_a_gov5_fetch() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_h2_v4_participant(test_h2_identity());
        let target_hash = B256::repeat_byte(0xa6);
        let peer = libp2p::PeerId::random();
        orch.h2_v4_fetch_requested_at
            .insert(target_hash, (Instant::now(), peer));

        // The envelope names the hash the victim is fetching. Its payload is
        // never validated against that claim on this path.
        orch.handle_block_data(test_block_data(B256::ZERO, target_hash, 1))
            .await;

        assert!(
            orch.h2_v4_fetch_requested_at.contains_key(&target_hash),
            "an unauthenticated envelope must not cancel a live fetch"
        );
        assert!(
            prx.try_recv().is_err(),
            "no cancellation command may be derived from a claimed hash"
        );
    }

    /// Retirement moves to the eager-import completion callback: reth only
    /// reaches it after accepting that exact payload, so the hash is proven
    /// rather than claimed. Both the local tracker and the shared network-layer
    /// request are retired there, including a fetch owned by the other
    /// orchestrator sharing this network service.
    #[tokio::test]
    async fn validated_import_retires_concurrent_gov5_hash_fetch() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_h2_v4_participant(test_h2_identity());
        let block_hash = B256::repeat_byte(0xa6);
        let peer = libp2p::PeerId::random();
        orch.h2_v4_fetch_requested_at
            .insert(block_hash, (Instant::now(), peer));

        orch.handle_eager_import_done(block_hash, 1, B256::ZERO, 1, false, None)
            .await;

        assert!(!orch.h2_v4_fetch_requested_at.contains_key(&block_hash));
        assert!(matches!(
            prx.try_recv().expect("cross-path cancellation command"),
            NetworkCommand::CancelGov5BlockFetch { block_hash: hash }
                if hash == block_hash
        ));
    }

    #[tokio::test]
    async fn validated_import_retires_fetch_owned_by_other_consumer() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_h2_v4_participant(test_h2_identity());
        let block_hash = B256::repeat_byte(0xa7);

        assert!(!orch.h2_v4_fetch_requested_at.contains_key(&block_hash));
        orch.handle_eager_import_done(block_hash, 1, B256::ZERO, 1, false, None)
            .await;

        assert!(matches!(
            prx.try_recv().expect("shared fetch cancellation command"),
            NetworkCommand::CancelGov5BlockFetch { block_hash: hash }
                if hash == block_hash
        ));
    }

    /// Native mode never fetches bodies from Gov5, so it must not pay for the
    /// tombstone write or the network command on every block.
    #[tokio::test]
    async fn native_mode_import_does_not_touch_gov5_fetch_state() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let block_hash = B256::repeat_byte(0xa9);

        orch.handle_eager_import_done(block_hash, 1, B256::ZERO, 1, false, None)
            .await;

        assert!(prx.try_recv().is_err());
    }

    #[tokio::test]
    async fn fulfilled_block_cannot_rearm_a_local_h2_fetch_deadline() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_h2_v4_participant(test_h2_identity());
        let block_hash = B256::repeat_byte(0xa8);
        let peer = libp2p::PeerId::random();

        orch.handle_eager_import_done(block_hash, 1, B256::ZERO, 1, false, None)
            .await;
        assert!(matches!(
            prx.try_recv().expect("body delivery cancellation command"),
            NetworkCommand::CancelGov5BlockFetch { block_hash: hash }
                if hash == block_hash
        ));

        // A duplicate proposal/QC can be queued behind the body and ask for
        // the same hash after it has already advanced out of the head slot.
        orch.request_h2_v4_gov5_block(peer, block_hash);

        assert!(!orch.h2_v4_fetch_requested_at.contains_key(&block_hash));
        assert!(
            prx.try_recv().is_err(),
            "a recently fulfilled hash must not queue another request"
        );

        // Also fail closed if an already-queued command managed to create a
        // local deadline just before the fulfillment tombstone was observed.
        orch.connected_peers.insert(peer);
        orch.h2_v4_fetch_requested_at.insert(
            block_hash,
            (
                Instant::now() - H2_V4_FETCH_RETRY_TIMEOUT - Duration::from_secs(1),
                peer,
            ),
        );
        orch.retry_expired_h2_v4_fetches();

        assert!(!orch.h2_v4_fetch_requested_at.contains_key(&block_hash));
        assert!(
            prx.try_recv().is_err(),
            "a fulfilled hash must not be retried from a stale local deadline"
        );
    }

    #[tokio::test]
    async fn expired_h2_block_fetch_rotates_without_a_network_failure_event() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let peers = [
            libp2p::PeerId::random(),
            libp2p::PeerId::random(),
            libp2p::PeerId::random(),
        ];
        let block_hash = B256::repeat_byte(0xa7);
        orch.connected_peers.extend(peers);

        orch.request_h2_v4_gov5_block(peers[0], block_hash);
        let first = prx.try_recv().expect("initial fetch command");
        assert!(matches!(
            first,
            NetworkCommand::RequestGov5BlockByHash { peer, block_hash: hash }
                if peer == peers[0] && hash == block_hash
        ));
        orch.h2_v4_fetch_requested_at.insert(
            block_hash,
            (
                Instant::now() - H2_V4_FETCH_RETRY_TIMEOUT - Duration::from_secs(1),
                peers[0],
            ),
        );

        orch.retry_expired_h2_v4_fetches();

        let retry = prx.try_recv().expect("deadline retry command");
        let NetworkCommand::RequestGov5BlockByHash {
            peer: second_peer,
            block_hash: second_hash,
        } = retry
        else {
            panic!("expected block fetch retry command")
        };
        assert_ne!(second_peer, peers[0]);
        assert_eq!(second_hash, block_hash);
        assert_eq!(
            orch.h2_v4_fetch_requested_at
                .get(&block_hash)
                .map(|(_, peer)| *peer),
            Some(second_peer)
        );

        orch.h2_v4_fetch_requested_at.insert(
            block_hash,
            (
                Instant::now() - H2_V4_FETCH_RETRY_TIMEOUT - Duration::from_secs(1),
                second_peer,
            ),
        );
        orch.retry_expired_h2_v4_fetches();
        let third = prx.try_recv().expect("second deadline retry command");
        assert!(matches!(
            third,
            NetworkCommand::RequestGov5BlockByHash { peer, block_hash: hash }
                if peer != peers[0] && peer != second_peer && hash == block_hash
        ));
    }

    #[tokio::test]
    async fn refused_h2_block_fetch_backs_off_instead_of_looping() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.h2_v4_identity = Some(test_h2_identity());
        let peers = [libp2p::PeerId::random(), libp2p::PeerId::random()];
        orch.connected_peers.extend(peers);
        let block_hash = B256::repeat_byte(0xb6);

        orch.request_h2_v4_gov5_block(peers[0], block_hash);
        assert!(matches!(
            prx.try_recv().expect("initial fetch"),
            NetworkCommand::RequestGov5BlockByHash { block_hash: hash, .. } if hash == block_hash
        ));

        // The other peer is asked at once, but once.
        orch.handle_network_event(NetworkEvent::Gov5BlockFetchFailed {
            source: peers[0],
            block_hash,
            error: "all fan-out peers failed".into(),
            permanent: false,
            wrong_body: false,
        })
        .await;
        assert!(matches!(
            prx.try_recv().expect("the other peer"),
            NetworkCommand::RequestGov5BlockByHash { peer, .. } if peer == peers[1]
        ));

        // Every peer refuses, as when they cannot serve the block. Before the
        // backoff each refusal re-sent the request at once (~1000/s).
        // Each pass ends one round and begins the next.
        for source in [peers[1], peers[0]].repeat(50) {
            orch.handle_network_event(NetworkEvent::Gov5BlockFetchFailed {
                source,
                block_hash,
                error: "all fan-out peers failed".into(),
                permanent: false,
                wrong_body: false,
            })
            .await;
            // Other triggers (proposals, the reverse walk) ask again.
            orch.request_h2_v4_gov5_block(peers[1], block_hash);
        }
        assert!(
            prx.try_recv().is_err(),
            "a refused hash must not be re-requested while backed off"
        );
        assert_eq!(orch.h2_v4_fetch_backoff.failures(&block_hash), 50);
        let due = orch.h2_v4_fetch_backoff.next_due().expect("parked retry");
        assert!(due > Instant::now() + Duration::from_secs(29));

        // Progress resets the backoff.
        orch.remember_h2_v4_fetch_fulfilled(block_hash, Instant::now());
        assert_eq!(orch.h2_v4_fetch_backoff.failures(&block_hash), 0);

        // After one refusal by the only peer (250 ms hold) the parked retry goes
        // out exactly once when the fetch timer runs after the hold.
        orch.connected_peers.remove(&peers[1]);
        let other = B256::repeat_byte(0xb7);
        orch.request_h2_v4_gov5_block(peers[0], other);
        prx.try_recv().expect("initial fetch of the second hash");
        orch.handle_network_event(NetworkEvent::Gov5BlockFetchFailed {
            source: peers[0],
            block_hash: other,
            error: "refused".into(),
            permanent: false,
            wrong_body: false,
        })
        .await;
        assert!(prx.try_recv().is_err());
        orch.retry_expired_h2_v4_fetches();
        assert!(prx.try_recv().is_err(), "still held");
        tokio::time::sleep(Duration::from_millis(300)).await;
        orch.retry_expired_h2_v4_fetches();
        assert!(matches!(
            prx.try_recv().expect("released retry"),
            NetworkCommand::RequestGov5BlockByHash { block_hash: hash, .. } if hash == other
        ));
        orch.retry_expired_h2_v4_fetches();
        assert!(prx.try_recv().is_err(), "released once");
    }

    /// Six peers without the block: in every round each is asked once, without a
    /// pause; the hash backs off between rounds only.
    #[tokio::test]
    async fn every_round_of_a_fetch_asks_all_peers_without_a_pause() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.h2_v4_identity = Some(test_h2_identity());
        let peers: Vec<_> = (0..6).map(|_| libp2p::PeerId::random()).collect();
        orch.connected_peers.extend(peers.iter().copied());
        let block_hash = B256::repeat_byte(0xb9);
        orch.request_h2_v4_gov5_block(peers[0], block_hash);
        for round in 1..=3 {
            let mut asked = Vec::new();
            while let Ok(command) = prx.try_recv() {
                let NetworkCommand::RequestGov5BlockByHash { peer, .. } = command else {
                    panic!("not a fetch");
                };
                asked.push(peer);
                orch.handle_network_event(NetworkEvent::Gov5BlockFetchFailed {
                    source: peer,
                    block_hash,
                    error: "not here".into(),
                    permanent: false,
                    wrong_body: false,
                })
                .await;
            }
            let distinct: HashSet<_> = asked.iter().copied().collect();
            assert_eq!((asked.len(), distinct.len()), (6, 6), "round {round}");
            assert_eq!(orch.h2_v4_fetch_backoff.failures(&block_hash), round);
            let due = orch.h2_v4_fetch_backoff.next_due().expect("asked again");
            orch.retry_expired_h2_v4_fetches();
            assert!(prx.try_recv().is_err(), "a pause between rounds");
            tokio::time::sleep_until(due).await;
            orch.retry_expired_h2_v4_fetches();
        }
    }

    /// Wrong bodies for a hash: every other peer is asked once, at once, the
    /// ones that answered wrongly not again before; then the hash backs off.
    #[tokio::test]
    async fn after_a_wrong_body_another_peer_is_asked_at_once() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.h2_v4_identity = Some(test_h2_identity());
        let peers: Vec<_> = (0..4).map(|_| libp2p::PeerId::random()).collect();
        orch.connected_peers.extend(peers.iter().copied());
        let block_hash = B256::repeat_byte(0xb8);
        orch.request_h2_v4_gov5_block(peers[0], block_hash);
        let mut asked = Vec::new();
        while let Ok(command) = prx.try_recv() {
            let NetworkCommand::RequestGov5BlockByHash { peer, .. } = command else {
                panic!("not a fetch");
            };
            asked.push(peer);
            orch.handle_network_event(NetworkEvent::Gov5BlockFetchFailed {
                source: peer,
                block_hash,
                error: "gov5 block rewards do not match the header commitment".into(),
                permanent: false,
                wrong_body: true,
            })
            .await;
        }
        let distinct: HashSet<_> = asked.iter().copied().collect();
        assert_eq!((asked.len(), distinct.len()), (4, 4));
        assert_eq!(orch.h2_v4_fetch_backoff.failures(&block_hash), 1);
        assert!(
            orch.h2_v4_fetch_backoff.next_due().is_some(),
            "asked again later"
        );
        assert!(!orch.bad_blocks.should_skip(block_hash, "test"));
    }

    /// Three peers, the first of which answered one hash with a wrong body: for
    /// the next hashes it is asked last, whoever is named first, and it is asked.
    /// A lone one is asked as before, and after ten minutes there is no mark.
    #[tokio::test]
    async fn a_peer_that_sent_a_wrong_body_is_asked_last_for_every_hash() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.h2_v4_identity = Some(test_h2_identity());
        let peers: Vec<_> = (0..3).map(|_| libp2p::PeerId::random()).collect();
        orch.connected_peers.extend(peers.iter().copied());
        let mut asked = || match prx.try_recv() {
            Ok(NetworkCommand::RequestGov5BlockByHash { peer, .. }) => Some(peer),
            Ok(_) => panic!("not a fetch"),
            Err(_) => None,
        };
        let failed = |source, block_hash, wrong_body| NetworkEvent::Gov5BlockFetchFailed {
            source,
            block_hash,
            error: "failed".into(),
            permanent: false,
            wrong_body,
        };

        let first = B256::repeat_byte(0xc1);
        orch.request_h2_v4_gov5_block(peers[0], first);
        assert_eq!(asked(), Some(peers[0]));
        orch.handle_network_event(failed(peers[0], first, true))
            .await;
        assert_ne!(asked().expect("asked at once"), peers[0]);

        for tag in [0xc2, 0xc3] {
            let hash = B256::repeat_byte(tag);
            orch.request_h2_v4_gov5_block(peers[0], hash);
            let one = asked().expect("asked");
            assert_ne!(one, peers[0]);
            // Its turn comes when the others have failed.
            let other = *peers[1..].iter().find(|peer| **peer != one).unwrap();
            let round = HashSet::from([one, other]);
            assert_eq!(
                orch.next_fetch_peer(Some(&round), Instant::now()),
                Some(peers[0])
            );
            orch.h2_v4_fetch_failed_peers
                .insert(hash, (Instant::now(), round));
            orch.h2_v4_fetch_requested_at.remove(&hash);
            orch.request_h2_v4_gov5_block(peers[0], hash);
            assert_eq!(asked(), Some(peers[0]));
        }

        orch.connected_peers.retain(|peer| *peer == peers[0]);
        orch.request_h2_v4_gov5_block(peers[0], B256::repeat_byte(0xc4));
        assert_eq!(asked(), Some(peers[0]));
        let later = Instant::now() + FAULT_WINDOW + Duration::from_secs(1);
        assert!(orch.sent_wrong_body(&peers[0], Instant::now()));
        assert!(!orch.sent_wrong_body(&peers[0], later));
    }

    #[tokio::test]
    async fn staged_h2_parent_does_not_start_an_overlapping_ancestry_walk() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, mut prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let peer = libp2p::PeerId::random();
        let staged_hash = B256::repeat_byte(0xa8);
        let staged_height = 42;
        orch.h2_v4_block_numbers.insert(staged_hash, staged_height);
        orch.h2_v4_catchup_blocks
            .insert(staged_height, (peer, vec![0x42], 43));

        orch.request_h2_v4_gov5_block(peer, staged_hash);

        assert!(
            prx.try_recv().is_err(),
            "an already-staged hash must not recursively walk the same ancestry"
        );
        assert!(!orch.h2_v4_fetch_requested_at.contains_key(&staged_hash));
    }

    #[tokio::test]
    async fn expired_state_sync_yields_to_execution_catchup_fanout() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let peers = [libp2p::PeerId::random(), libp2p::PeerId::random()];
        orch.connected_peers.extend(peers);

        orch.sync_in_flight = true;
        orch.sync_started_at =
            Some(Instant::now() - state_mgmt::sync_request_timeout() - Duration::from_secs(1));
        orch.sync_request_range = Some((88, 89));
        orch.sync_requested_peers.insert(peers[0]);

        orch.initiate_execution_catchup_sync(86, 116);

        assert!(orch.sync_in_flight, "catch-up request should be in flight");
        assert_eq!(orch.sync_request_range, Some((87, 116)));
        assert_eq!(
            orch.sync_requested_peers,
            peers.into_iter().collect(),
            "execution catch-up must replace the stale request and fan out"
        );
        let started = orch.sync_started_at.expect("sync_started_at should be set");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "sync_started_at should belong to the replacement request"
        );
    }

    // === gov5 execution pull (devlog-142 stall follow-up) ===

    /// Both network channels: `RequestSync` travels on the ordinary command
    /// channel, `RequestGov5BlockByHash` on the priority channel.
    struct TestNetworkRx {
        cmd_rx: mpsc::Receiver<NetworkCommand>,
        prx: mpsc::Receiver<NetworkCommand>,
    }

    fn gov5_lag_orchestrator(
        gov5: bool,
    ) -> (ConsensusService, TestNetworkRx, libp2p::PeerId, B256) {
        let (engine, output_rx) = make_test_engine();
        let (network, cmd_rx, prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        if gov5 {
            orch = orch.with_h2_v4_participant(test_h2_identity());
        }
        let peer = libp2p::PeerId::random();
        orch.connected_peers.insert(peer);
        // Execution validated view 10 at head 0xAA; the fleet committed view 12
        // whose body never reached this member (`pending_data=false`).
        orch.execution_validated_head_view = 10;
        orch.head_block_hash = B256::repeat_byte(0xAA);
        orch.head_block_number = 13_562_197;
        let committed_hash = B256::repeat_byte(0xC1);
        orch.async_commit_states.insert(
            12,
            AsyncCommitState {
                view: 12,
                block_hash: committed_hash,
                commit_qc: QuorumCertificate::genesis(),
                stage: AsyncCommitStage::Committed,
                finalize_in_flight: false,
                committed_at: Instant::now(),
            },
        );
        (orch, TestNetworkRx { cmd_rx, prx }, peer, committed_hash)
    }

    fn drain_commands(rx: &mut TestNetworkRx) -> Vec<NetworkCommand> {
        let mut out = Vec::new();
        while let Ok(command) = rx.cmd_rx.try_recv() {
            out.push(command);
        }
        while let Ok(command) = rx.prx.try_recv() {
            out.push(command);
        }
        out
    }

    fn counter_value(
        snapshotter: &metrics_util::debugging::Snapshotter,
        name: &str,
        label: (&str, &str),
    ) -> u64 {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(key, _, _, value)| {
                let key = key.key();
                (key.name() == name
                    && key
                        .labels()
                        .any(|l| l.key() == label.0 && l.value() == label.1))
                .then_some(match value {
                    DebugValue::Counter(count) => count,
                    _ => 0,
                })
            })
            .unwrap_or(0)
    }

    /// The commit-execution deadline (the trigger seen in the 06:27 stall)
    /// must pull the committed block by hash from a gov5 peer, not fan out an
    /// N42 state-sync that no gov5 member answers.
    #[tokio::test(flavor = "current_thread")]
    async fn gov5_execution_lag_pulls_by_hash_and_never_requests_state_sync() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (mut orch, mut cmd_rx, peer, committed_hash) = gov5_lag_orchestrator(true);

        orch.handle_commit_execution_timeout(12, committed_hash);

        assert!(
            !orch.sync_in_flight,
            "gov5 members must never own an N42 state-sync request"
        );
        assert!(orch.sync_requested_peers.is_empty());
        assert!(
            orch.h2_v4_fetch_requested_at.contains_key(&committed_hash),
            "the committed block is tracked as an authenticated gov5 fetch"
        );
        let commands = drain_commands(&mut cmd_rx);
        assert_eq!(commands.len(), 1, "exactly one pull: {commands:?}");
        match &commands[0] {
            NetworkCommand::RequestGov5BlockByHash {
                peer: requested_peer,
                block_hash,
            } => {
                assert_eq!(*requested_peer, peer);
                assert_eq!(*block_hash, committed_hash);
            }
            other => panic!("expected a gov5 block-by-hash pull, got {other:?}"),
        }
        assert_eq!(
            counter_value(
                &snapshotter,
                "n42_gov5_execution_pull_started_total",
                ("reason", "execution_catchup"),
            ),
            1
        );
    }

    /// Without the gov5 profile the pre-existing recovery is untouched: the
    /// deadline fans out the N42 execution catch-up request.
    #[tokio::test(flavor = "current_thread")]
    async fn standard_profile_execution_lag_still_uses_state_sync() {
        let (mut orch, mut cmd_rx, _peer, committed_hash) = gov5_lag_orchestrator(false);

        orch.handle_commit_execution_timeout(12, committed_hash);

        assert!(
            orch.sync_in_flight,
            "standard profile keeps the state-sync fan-out"
        );
        assert!(orch.h2_v4_fetch_requested_at.is_empty());
        let commands = drain_commands(&mut cmd_rx);
        assert!(
            matches!(commands.as_slice(), [NetworkCommand::RequestSync { .. }]),
            "expected one state-sync request, got {commands:?}"
        );
    }

    /// Every sync entry point (execution catch-up, state sync, the per-view
    /// re-arm) converges on one outstanding pull per target hash.
    #[tokio::test(flavor = "current_thread")]
    async fn gov5_execution_pull_is_not_duplicated_while_in_flight() {
        let (mut orch, mut cmd_rx, _peer, committed_hash) = gov5_lag_orchestrator(true);

        assert!(orch.initiate_gov5_execution_pull("execution_catchup"));
        orch.initiate_execution_catchup_sync(10, 12);
        orch.initiate_sync(10, 12);
        assert!(
            orch.initiate_gov5_execution_pull("state_sync"),
            "still in flight"
        );
        orch.rearm_gov5_execution_pull();
        orch.handle_view_changed(13).await;

        assert!(!orch.sync_in_flight);
        assert_eq!(orch.h2_v4_fetch_requested_at.len(), 1);
        assert_eq!(
            orch.gov5_execution_pull_rounds, 1,
            "one peer draw for one pull"
        );
        let commands = drain_commands(&mut cmd_rx);
        let pulls = commands
            .iter()
            .filter(|command| {
                matches!(
                    command,
                    NetworkCommand::RequestGov5BlockByHash { block_hash, .. } if *block_hash == committed_hash
                )
            })
            .count();
        assert_eq!(
            pulls, 1,
            "one network pull for one in-flight target: {commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, NetworkCommand::RequestSync { .. })),
            "no state-sync under the gov5 profile: {commands:?}"
        );
    }

    /// The pull targets the newest authenticated block above the execution
    /// head (its ancestry walk covers everything below it), and nothing is
    /// pulled once execution has caught up.
    #[tokio::test(flavor = "current_thread")]
    async fn gov5_execution_pull_targets_newest_authenticated_block_and_stops_when_caught_up() {
        let (mut orch, mut cmd_rx, _peer, committed_hash) = gov5_lag_orchestrator(true);
        let newer_hash = B256::repeat_byte(0xC5);
        orch.h2_v4_block_views.insert(newer_hash, 15);
        // Parent sentinels (view 0) are never a target.
        orch.h2_v4_block_views.insert(B256::repeat_byte(0xC4), 0);
        assert_eq!(orch.gov5_execution_pull_target(), Some((newer_hash, 15)));

        orch.initiate_execution_catchup_sync(10, 15);
        let commands = drain_commands(&mut cmd_rx);
        assert!(
            matches!(
                commands.as_slice(),
                [NetworkCommand::RequestGov5BlockByHash { block_hash, .. }] if *block_hash == newer_hash
            ),
            "newest authenticated block is pulled: {commands:?}"
        );
        assert!(!orch.h2_v4_fetch_requested_at.contains_key(&committed_hash));

        // Execution reaches the fleet's head: nothing above it, no pull.
        orch.h2_v4_fetch_requested_at.clear();
        orch.execution_validated_head_view = 15;
        assert_eq!(orch.gov5_execution_pull_target(), None);
        orch.gov5_execution_pull_last_at = None;
        assert!(!orch.initiate_gov5_execution_pull("execution_catchup"));
        orch.rearm_gov5_execution_pull();
        assert!(drain_commands(&mut cmd_rx).is_empty());
    }

    /// A parent held only as native block data does not count as delivered
    /// once the execution head has stood still for a fetch deadline: its
    /// import returned Syncing during catch-up and its view was jumped over,
    /// so nothing offers it to execution again. The staged child then needs
    /// the Gov5 copy, which only a fetch past the native cache can bring.
    #[tokio::test(flavor = "current_thread")]
    async fn stalled_reverse_walk_refetches_a_parent_held_only_as_native_block_data() {
        let (mut orch, mut cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        let head = orch.head_block_hash;
        let number = orch.head_block_number;
        let (parent_hash, parent_rlp) = test_gov5_block_rlp(head, number + 1, 11);
        let (child_hash, child_rlp) = test_gov5_block_rlp(parent_hash, number + 2, 12);
        let parent_fetches = |commands: &[NetworkCommand]| {
            commands
                .iter()
                .filter(|command| {
                    matches!(
                        command,
                        NetworkCommand::RequestGov5BlockByHash { block_hash, .. } if *block_hash == parent_hash
                    )
                })
                .count()
        };

        orch.pending_block_data
            .insert(parent_hash, test_block_data(head, parent_hash, 11).into());
        orch.remember_h2_v4_fetch_fulfilled(parent_hash, Instant::now());
        orch.remember_h2_v4_block_view(child_hash, 12);
        note_test_commit(&mut orch, 12, child_hash);
        orch.handle_h2_v4_gov5_block(peer, child_rlp, None).await;
        assert!(orch.h2_v4_catchup_blocks.contains_key(&(number + 2)));
        assert_eq!(
            parent_fetches(&drain_commands(&mut cmd_rx)),
            0,
            "the native copy is trusted while its import can still complete"
        );

        // First observation of this execution head: nothing is known to be
        // stalled yet.
        orch.rearm_gov5_execution_pull();
        assert_eq!(parent_fetches(&drain_commands(&mut cmd_rx)), 0);

        // A fetch deadline later the head has not moved.
        orch.gov5_ancestry_stall_probe = Some((
            Instant::now() - H2_V4_FETCH_RETRY_TIMEOUT - Duration::from_millis(1),
            head,
        ));
        orch.rearm_gov5_execution_pull();
        assert_eq!(
            parent_fetches(&drain_commands(&mut cmd_rx)),
            1,
            "the stalled walk fetches the Gov5 copy of the cached parent"
        );

        // The fetched body closes the gap although the native copy is still
        // cached: parent and child reach execution in order.
        orch.handle_h2_v4_gov5_block(peer, parent_rlp, Some(parent_hash))
            .await;
        assert_eq!(mock.new_payload_hashes(), vec![parent_hash, child_hash]);
        assert_eq!(orch.head_block_hash, child_hash);
        assert_eq!(orch.head_block_number, number + 2);
    }

    /// A fetched parent is certain by its hash, but its header names its own
    /// view. One above the child's is refused before execution and staging.
    #[tokio::test(flavor = "current_thread")]
    async fn a_parent_whose_header_view_is_above_its_childs_is_refused() {
        for (parent_view, admitted) in [(u64::MAX - 1, false), (13, false), (12, true), (11, true)]
        {
            let (mut orch, _cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
            let mock = Arc::new(MockExecutionLayer::new(
                PayloadStatusEnum::Valid,
                PayloadStatusEnum::Valid,
            ));
            orch.el = Some(mock.clone());
            orch.async_finalize_fcu = false;
            let number = orch.head_block_number;
            let (parent_hash, parent_rlp) =
                test_gov5_block_rlp(orch.head_block_hash, number + 1, parent_view);
            let (child_hash, child_rlp) = test_gov5_block_rlp(parent_hash, number + 2, 12);
            // Certified in a later view than its header names.
            orch.remember_h2_v4_block_view(child_hash, 14);
            note_test_commit(&mut orch, 14, child_hash);
            orch.handle_h2_v4_gov5_block(peer, child_rlp, None).await;
            assert_eq!(orch.h2_v4_parent_view_limits.get(&parent_hash), Some(&12));

            orch.handle_h2_v4_gov5_block(peer, parent_rlp, Some(parent_hash))
                .await;
            let expected = if admitted { vec![parent_hash, child_hash] } else { vec![] };
            assert_eq!(mock.new_payload_hashes(), expected, "parent view {parent_view}");
            assert_eq!(orch.h2_v4_parent_view_limits.is_empty(), admitted);
        }
    }

    /// A pulled block that only its child names, without a certificate of its own,
    /// gives the execution head the view of its own header: not 0, and not the view
    /// of the commit above it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pulled_parent_gives_the_execution_head_its_header_view() {
        let (mut orch, mut cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
        // The child is refused, so the head stays at the parent.
        let refused = PayloadStatusEnum::Invalid {
            validation_error: "refused".to_string(),
        };
        let mock = Arc::new(MockExecutionLayer::with_new_payload_statuses(
            [PayloadStatusEnum::Valid, refused],
            PayloadStatusEnum::Valid,
        ));
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        let number = orch.head_block_number;
        let (parent, parent_rlp) = test_gov5_block_rlp(orch.head_block_hash, number + 1, 12);
        let (child, child_rlp) = test_gov5_block_rlp(parent, number + 2, 13);
        orch.remember_h2_v4_block_view(child, 15);
        note_test_commit(&mut orch, 15, child);
        orch.handle_h2_v4_gov5_block(peer, child_rlp, None).await;
        assert_eq!(orch.h2_v4_block_views.get(&parent), Some(&0));
        assert!(drain_commands(&mut cmd_rx).iter().any(|command| matches!(
            command,
            NetworkCommand::RequestGov5BlockByHash { block_hash, .. } if *block_hash == parent
        )));

        orch.handle_h2_v4_gov5_block(peer, parent_rlp, Some(parent)).await;
        assert_eq!(mock.new_payload_hashes(), vec![parent, child]);
        assert_eq!(mock.fcu_heads(), vec![parent]);
        assert_eq!((orch.head_block_hash, orch.head_block_number), (parent, number + 1));
        assert_eq!(orch.execution_validated_head_view, 12);
    }

    /// The sixth case of `lost-records-late-floor-6.json` (rule 5e iii): a child
    /// whose header view is 0 or unreadable lifts no bound for its parent. With 0
    /// the bound of the child itself, here the certified view, stays in force. The
    /// unreadable child is refused as early as the decode. The floor that the
    /// abstaining member takes then lies below the views refused.
    #[tokio::test(flavor = "current_thread")]
    async fn a_child_without_a_view_lifts_no_bound_for_its_parent() {
        let file: serde_json::Value = serde_json::from_str(include_str!(
            "../../../n42-network/tests/fixtures/v14-lost-records/lost-records-late-floor-6.json"
        ))
        .unwrap();
        let vector = &file["vectors"][5];
        assert_eq!(vector["name"], "a_child_without_a_view_lifts_no_bound");
        let certified = vector["steps"][1]["view"].as_u64().unwrap();
        let mut cases: Vec<(Option<u64>, u64, bool)> = vector["steps"][2]["pulls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|case| {
                (
                    case["view_of_Q"].as_u64(),
                    case["view_of_R"].as_u64().unwrap(),
                    case["stores_R"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(cases.len(), 4);
        let last = &vector["steps"][3];
        let floor = last["operator_floor"].as_u64().unwrap();
        let floor_below = last["floor_below"].as_u64().unwrap();
        assert_eq!((floor, floor_below), (17, 1_000_000));
        cases.extend([
            (Some(0), certified + 1, false),
            (Some(0), certified - 1, true),
        ]);
        for (child_view, parent_view, stored) in cases {
            let at = format!("Q {child_view:?}, R {parent_view}");
            let (mut orch, _cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
            let mock = Arc::new(MockExecutionLayer::new(
                PayloadStatusEnum::Valid,
                PayloadStatusEnum::Valid,
            ));
            orch.el = Some(mock.clone());
            orch.async_finalize_fcu = false;
            orch.execution_validated_head_view = 0;
            orch.engine.allow_floor_from_reports();
            orch.engine.abstain_without_vote_floor();
            let number = orch.head_block_number;
            let (r, r_rlp) = test_gov5_block_rlp(orch.head_block_hash, number + 1, parent_view);
            let (q, q_rlp) = match child_view {
                Some(view) => test_gov5_block_rlp(r, number + 2, view),
                None => {
                    // Without the magic no view can be read from the header.
                    let (_, mut rlp) = test_gov5_block_rlp(r, number + 2, 9);
                    let at = rlp.windows(4).position(|bytes| bytes == b"N42H").unwrap();
                    rlp[at] = b'X';
                    (n42_network::gov5_attributable_hash(&rlp).unwrap(), rlp)
                }
            };
            orch.remember_h2_v4_block_view(q, certified);
            orch.handle_h2_v4_gov5_block(peer, q_rlp, None).await;
            assert_eq!(
                orch.h2_v4_block_views.contains_key(&r),
                child_view.is_some(),
                "{at}: an unreadable child asks for no parent"
            );
            orch.handle_h2_v4_gov5_block(peer, r_rlp, Some(r)).await;
            assert_eq!(mock.new_payload_hashes().contains(&r), stored, "{at}");
            orch.engine.allow_floor_from_reports();
            let taken = orch.engine.adopt_view_report_floor(floor).unwrap().unwrap();
            assert!((floor..floor_below).contains(&taken), "{at}: floor {taken}");
        }
    }

    /// The bound goes on through a second child without a view, and Profile 1 wants
    /// the parent below its child.
    #[test]
    fn the_limit_of_a_parents_view() {
        for profile1 in [false, true] {
            assert_eq!(parent_view_limit(0, 9, profile1), 9);
            assert_eq!(parent_view_limit(0, 0, profile1), 0);
        }
        assert_eq!(parent_view_limit(9, 14, false), 9);
        assert_eq!(parent_view_limit(9, 14, true), 8);
        assert_eq!(parent_view_limit(1, 14, true), 0);
    }

    /// Two children in a row without a view: the certified view still bounds the
    /// grandparent.
    #[tokio::test(flavor = "current_thread")]
    async fn the_bound_goes_through_a_parent_without_a_view() {
        let (mut orch, _cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
        let number = orch.head_block_number;
        let (r, _) = test_gov5_block_rlp(orch.head_block_hash, number + 1, 8);
        let (q, q_rlp) = test_gov5_block_rlp(r, number + 2, 0);
        let (p, p_rlp) = test_gov5_block_rlp(q, number + 3, 0);
        orch.remember_h2_v4_block_view(p, 9);
        orch.handle_h2_v4_gov5_block(peer, p_rlp, None).await;
        assert_eq!(orch.h2_v4_parent_view_limits.get(&q), Some(&9));
        orch.handle_h2_v4_gov5_block(peer, q_rlp, Some(q)).await;
        assert_eq!(orch.h2_v4_parent_view_limits.get(&r), Some(&9));
    }

    /// A child with a wrong low view in its header does not shut its parent out for
    /// an honest child.
    #[tokio::test(flavor = "current_thread")]
    async fn a_child_with_a_low_view_does_not_shut_its_parent_out() {
        let (mut orch, _cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        let number = orch.head_block_number;
        let (parent_hash, parent_rlp) =
            test_gov5_block_rlp(orch.head_block_hash, number + 1, 10);
        for (header_view, bound) in [(5, 11), (12, 14)] {
            let (child_hash, child_rlp) = test_gov5_block_rlp(parent_hash, number + 2, header_view);
            orch.remember_h2_v4_block_view(child_hash, bound);
            note_test_commit(&mut orch, bound, child_hash);
            orch.handle_h2_v4_gov5_block(peer, child_rlp, None).await;
        }
        assert_eq!(orch.h2_v4_parent_view_limits.get(&parent_hash), Some(&12));
        orch.handle_h2_v4_gov5_block(peer, parent_rlp, Some(parent_hash)).await;
        assert_eq!(mock.new_payload_hashes().first(), Some(&parent_hash));
    }

    /// While a reverse walk waits for a parent, a later block that arrives as
    /// native block data first must still be staged from its Gov5 copy.
    /// Dropping that copy as a duplicate leaves a hole in the staged suffix at
    /// every such height, and the suffix can then never be released.
    #[tokio::test(flavor = "current_thread")]
    async fn waiting_reverse_walk_stages_the_gov5_copy_of_a_natively_cached_block() {
        let (mut orch, _cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
        let head = orch.head_block_hash;
        let number = orch.head_block_number;
        let (parent_hash, _) = test_gov5_block_rlp(head, number + 1, 11);
        let (child_hash, child_rlp) = test_gov5_block_rlp(parent_hash, number + 2, 12);
        let (later_hash, later_rlp) = test_gov5_block_rlp(child_hash, number + 3, 13);
        orch.remember_h2_v4_block_view(child_hash, 12);
        orch.handle_h2_v4_gov5_block(peer, child_rlp, None).await;
        assert!(orch.h2_v4_catchup_active);

        orch.pending_block_data.insert(
            later_hash,
            test_block_data(child_hash, later_hash, 13).into(),
        );
        orch.remember_h2_v4_block_view(later_hash, 13);
        orch.handle_h2_v4_gov5_block(peer, later_rlp, None).await;

        assert!(
            orch.h2_v4_catchup_blocks.contains_key(&(number + 3)),
            "the waiting walk keeps a contiguous staged suffix"
        );
    }

    /// AM35: after a whole-set restart the journal replay validates the
    /// uncommitted lock without moving forkchoice. Its Gov5 child must be
    /// imported, not staged as a reverse walk to a parent no peer is asked
    /// for (the halt the kill-after-commit e2e found).
    #[tokio::test(flavor = "current_thread")]
    async fn gov5_child_of_a_replayed_lock_is_not_staged_as_missing_its_parent() {
        let (mut orch, _cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
        let head = orch.head_block_hash;
        let number = orch.head_block_number;
        let (locked_hash, _) = test_gov5_block_rlp(head, number + 1, 11);
        let (child_hash, child_rlp) = test_gov5_block_rlp(locked_hash, number + 2, 12);
        orch.pending_block_data
            .insert(locked_hash, test_block_data(head, locked_hash, 11).into());
        orch.replayed_side_blocks.insert(locked_hash, number + 1);
        orch.remember_h2_v4_block_view(child_hash, 12);

        orch.handle_h2_v4_gov5_block(peer, child_rlp.clone(), None).await;

        assert!(!orch.h2_v4_catchup_active, "a child of the replayed lock starts no catch-up");
        assert!(
            orch.pending_block_data.contains_key(&child_hash),
            "the child goes to import (as block data), not only to the reverse-walk buffer"
        );

        // Control: without the replay entry the same child waits for its parent.
        let (mut control, _cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
        control
            .pending_block_data
            .insert(locked_hash, test_block_data(head, locked_hash, 11).into());
        control.remember_h2_v4_block_view(child_hash, 12);
        control.handle_h2_v4_gov5_block(peer, child_rlp, None).await;
        assert!(control.h2_v4_catchup_active);
        assert!(!control.pending_block_data.contains_key(&child_hash));
    }

    #[test]
    fn replayed_side_blocks_drop_once_the_head_covers_them() {
        let mut orch = make_test_orchestrator_with_state(None);
        let parent = B256::repeat_byte(0x61);
        orch.head_block_number = 7;
        orch.replayed_side_blocks.insert(parent, 8);
        let (_, rlp) = test_gov5_block_rlp(parent, 9, 9);
        let child = n42_network::decode_gov5_block_rlp(&rlp).unwrap();
        assert!(orch.parent_is_replayed_side_block(&child));
        let (_, rlp) = test_gov5_block_rlp(parent, 10, 10);
        let not_child = n42_network::decode_gov5_block_rlp(&rlp).unwrap();
        assert!(!orch.parent_is_replayed_side_block(&not_child), "the number must follow the parent");
        orch.head_block_number = 8;
        assert!(!orch.parent_is_replayed_side_block(&child));
        assert!(orch.replayed_side_blocks.is_empty());
    }

    /// While the execution head keeps moving, a natively cached parent is
    /// left to its own import: no Gov5 fetch is spent on it.
    #[tokio::test(flavor = "current_thread")]
    async fn advancing_execution_head_does_not_refetch_a_natively_cached_parent() {
        let (mut orch, mut cmd_rx, peer, _committed_hash) = gov5_lag_orchestrator(true);
        let head = orch.head_block_hash;
        let number = orch.head_block_number;
        let (parent_hash, _) = test_gov5_block_rlp(head, number + 1, 11);
        let (child_hash, child_rlp) = test_gov5_block_rlp(parent_hash, number + 2, 12);
        orch.pending_block_data
            .insert(parent_hash, test_block_data(head, parent_hash, 11).into());
        orch.remember_h2_v4_block_view(child_hash, 12);
        orch.handle_h2_v4_gov5_block(peer, child_rlp, None).await;

        // The probe saw an older head a deadline ago; execution has moved.
        orch.gov5_ancestry_stall_probe = Some((
            Instant::now() - H2_V4_FETCH_RETRY_TIMEOUT - Duration::from_millis(1),
            B256::repeat_byte(0xA9),
        ));
        orch.rearm_gov5_execution_pull();
        assert!(
            !drain_commands(&mut cmd_rx).iter().any(|command| matches!(
                command,
                NetworkCommand::RequestGov5BlockByHash { block_hash, .. } if *block_hash == parent_hash
            )),
            "a moving head is not a stalled walk"
        );
    }

    /// A pull whose fetch retired without moving the execution head is
    /// re-issued on a later view change, throttled to one per fetch deadline
    /// and rotated to the next peer.
    #[tokio::test(flavor = "current_thread")]
    async fn gov5_execution_pull_rearms_on_view_change_after_the_fetch_retired() {
        let (mut orch, mut cmd_rx, first_peer, committed_hash) = gov5_lag_orchestrator(true);
        let second_peer = libp2p::PeerId::random();
        orch.connected_peers.insert(second_peer);

        orch.handle_commit_execution_timeout(12, committed_hash);
        let first = drain_commands(&mut cmd_rx);
        assert_eq!(first.len(), 1);

        // The fetch retired (deadline retry exhausted / body discarded) but
        // execution is still behind; within the throttle nothing happens.
        orch.h2_v4_fetch_requested_at.clear();
        orch.handle_view_changed(13).await;
        assert!(
            drain_commands(&mut cmd_rx).is_empty(),
            "throttled inside the fetch deadline"
        );

        orch.gov5_execution_pull_last_at =
            Some(Instant::now() - H2_V4_FETCH_RETRY_TIMEOUT - Duration::from_millis(1));
        orch.handle_view_changed(14).await;
        let second = drain_commands(&mut cmd_rx);
        let peers_used: Vec<_> = first
            .iter()
            .chain(second.iter())
            .filter_map(|command| match command {
                NetworkCommand::RequestGov5BlockByHash { peer, block_hash }
                    if *block_hash == committed_hash =>
                {
                    Some(*peer)
                }
                _ => None,
            })
            .collect();
        assert_eq!(peers_used.len(), 2, "re-armed exactly once: {second:?}");
        assert_ne!(
            peers_used[0], peers_used[1],
            "the re-arm rotates to the other peer"
        );
        assert!(peers_used.contains(&first_peer) && peers_used.contains(&second_peer));
        assert!(!orch.sync_in_flight);
    }

    #[test]
    fn executed_h2_history_cannot_exhaust_the_bounded_catchup_suffix() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let peer = n42_network::PeerId::random();

        for height in 1..=2048 {
            orch.h2_v4_catchup_blocks
                .insert(height, (peer, vec![height as u8], height));
        }
        orch.h2_v4_catchup_active = true;
        orch.head_block_number = 1600;
        orch.prune_executed_h2_v4_catchup_history();

        assert_eq!(orch.h2_v4_catchup_blocks.len(), 448);
        assert_eq!(orch.h2_v4_last_pruned_head_block_number, Some(1600));
        assert_eq!(
            orch.h2_v4_catchup_blocks
                .first_key_value()
                .map(|(height, _)| *height),
            Some(1601)
        );
        assert!(orch.h2_v4_catchup_active);

        orch.h2_v4_catchup_blocks
            .insert(1500, (peer, vec![0xff], 1500));
        orch.prune_executed_h2_v4_catchup_history();
        assert!(!orch.h2_v4_catchup_blocks.contains_key(&1500));

        orch.head_block_number = 2048;
        orch.prune_executed_h2_v4_catchup_history();
        assert!(orch.h2_v4_catchup_blocks.is_empty());
        assert!(!orch.h2_v4_catchup_active);
    }

    #[test]
    fn h2_catchup_buffer_keeps_the_conservative_default() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_h2_v4_catchup_buffer_blocks(DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS);
        let peer = n42_network::PeerId::random();

        for height in 1..=DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS {
            orch.h2_v4_catchup_blocks
                .insert(height as u64, (peer, vec![height as u8], height as u64));
        }

        assert!(!orch.stage_h2_v4_catchup_block(peer, vec![0xff], 2049, 3049, true));
        assert_eq!(
            orch.h2_v4_catchup_blocks.len(),
            DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS
        );
    }

    #[test]
    fn h2_catchup_buffer_can_be_explicitly_expanded_but_remains_hard_capped() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_h2_v4_catchup_buffer_blocks(4096);
        let peer = n42_network::PeerId::random();

        for height in 1..=DEFAULT_H2_V4_CATCHUP_BUFFER_BLOCKS {
            orch.h2_v4_catchup_blocks
                .insert(height as u64, (peer, vec![height as u8], height as u64));
        }

        assert!(orch.stage_h2_v4_catchup_block(peer, vec![0xff], 2049, 3049, true));
        assert_eq!(orch.h2_v4_catchup_blocks.len(), 2049);
        assert_eq!(
            orch.h2_v4_catchup_blocks
                .get(&2049)
                .map(|(_, _, authenticated_view)| *authenticated_view),
            Some(3049)
        );

        orch = orch.with_h2_v4_catchup_buffer_blocks(usize::MAX);
        assert_eq!(
            orch.h2_v4_catchup_buffer_blocks,
            MAX_H2_V4_CATCHUP_BUFFER_BLOCKS
        );
    }

    #[test]
    fn long_h2_catchup_retains_views_after_live_binding_eviction() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_h2_v4_catchup_buffer_blocks(4096);
        let source = n42_network::PeerId::random();
        let mut parent = B256::repeat_byte(0x61);
        orch.head_block_hash = parent;

        for height in 1..=2049_u64 {
            let view = height + 100;
            let (hash, rlp) = test_gov5_block_rlp(parent, height, view);
            orch.h2_v4_catchup_blocks
                .insert(height, (source, rlp, view));
            orch.remember_h2_v4_block_view(hash, view);
            parent = hash;
        }
        orch.h2_v4_catchup_active = true;

        assert_eq!(orch.h2_v4_block_views.len(), 2048);
        assert_eq!(
            orch.ready_h2_v4_catchup_heights(),
            Some((1..=2049).collect())
        );
        assert_eq!(
            orch.h2_v4_catchup_blocks
                .get(&1)
                .map(|(_, _, authenticated_view)| *authenticated_view),
            Some(101)
        );
    }

    #[test]
    fn bound_h2_bodies_are_released_in_execution_height_order() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let source = n42_network::PeerId::random();
        let mut parent = B256::repeat_byte(0x70);
        let mut expected = Vec::new();

        for (height, view) in [(101, 201), (102, 202), (103, 203)] {
            let (hash, rlp) = test_gov5_block_rlp(parent, height, view);
            orch.hold_unbound_body(hash, source, rlp);
            orch.h2_v4_block_views.insert(hash, view);
            expected.push(hash);
            parent = hash;
        }

        assert_eq!(
            orch.ready_h2_v4_bound_blocks_in_height_order(),
            expected,
            "a hash-keyed body cache must still release canonical ancestry by height"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn successive_h2_certificates_preserve_execution_order_for_reused_header_view() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.head_block_number = 100;
        orch.head_block_hash = B256::repeat_byte(0x70);
        orch.execution_validated_head_view = 200;
        let source = n42_network::PeerId::random();
        let mut expected = Vec::new();

        for (height, certificate_view) in [(101, 201), (102, 202)] {
            let (hash, rlp) = test_gov5_block_rlp(orch.head_block_hash, height, 201);
            orch.remember_h2_v4_block_view(hash, certificate_view);
            note_test_commit(&mut orch, certificate_view, hash);
            orch.h2_v4_catchup_active = true;
            orch.handle_h2_v4_gov5_block(source, rlp, Some(hash)).await;
            assert_eq!(orch.head_block_hash, hash);
            assert_eq!(orch.head_block_number, height);
            assert_eq!(orch.execution_validated_head_view, certificate_view);
            assert_eq!(orch.h2_v4_block_views[&hash], certificate_view);
            expected.push(hash);
        }
        assert_eq!(mock.fcu_heads(), expected);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catchup_valid_fcu_closes_matching_commit_lifecycles_and_releases_live_commit() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_number = 100;
        orch.head_block_hash = B256::repeat_byte(0x70);
        orch.execution_validated_head_view = 200;
        let (hash, rlp) = test_gov5_block_rlp(orch.head_block_hash, 101, 201);
        let next = B256::repeat_byte(0x71);
        for (view, block_hash, stage) in [
            (201, hash, AsyncCommitStage::Committed),
            (202, hash, AsyncCommitStage::Committed),
            (203, next, AsyncCommitStage::ExecutionReady),
        ] {
            orch.async_commit_states.insert(
                view,
                AsyncCommitState {
                    view,
                    block_hash,
                    commit_qc: test_commit_qc(view, block_hash),
                    stage,
                    finalize_in_flight: false,
                    committed_at: Instant::now(),
                },
            );
        }
        assert!(
            orch.import_h2_v4_catchup_block(
                n42_network::PeerId::random(),
                n42_network::decode_gov5_block_rlp(&rlp).unwrap(),
                201,
                true,
            )
            .await
        );
        for view in [201, 202] {
            assert_eq!(
                orch.async_commit_states[&view].stage,
                AsyncCommitStage::Finalized
            );
        }
        assert_eq!(mock.fcu_heads(), vec![hash]);
        orch.drive_async_commits().await;
        assert_eq!(mock.fcu_heads(), vec![hash, next]);
        assert_eq!(
            orch.async_commit_states[&203].stage,
            AsyncCommitStage::Finalized
        );
    }

    /// An orchestrator on a 10-view epoch schedule at execution head 0, and a
    /// chain of `count` catch-up blocks at views 1..=count.
    /// (hash, number = view, Gov5 RLP).
    type TestCatchupBlock = (B256, u64, Vec<u8>);

    fn epoch_catchup_fixture(
        count: u64,
    ) -> (ConsensusService, Arc<MockExecutionLayer>, Vec<TestCatchupBlock>) {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let set = orch.engine.epoch_manager().current_validator_set().clone();
        *orch.engine.epoch_manager_mut() = EpochManager::with_epoch_length(set, 10);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_hash = B256::repeat_byte(0x40);
        let mut parent = orch.head_block_hash;
        let blocks = (1..=count)
            .map(|number| {
                let (hash, rlp) = test_gov5_block_rlp(parent, number, number);
                parent = hash;
                (hash, number, rlp)
            })
            .collect();
        (orch, mock, blocks)
    }

    /// After catch-up to view 25 on a 10-view schedule the engine is in epoch
    /// 2 with its view untouched, and every view of that epoch resolves its
    /// validator set exactly: `validator_set_for_view` never reaches its
    /// "not in history" fallback for the first live QCs.
    fn assert_caught_up_through_epoch_two(orch: &ConsensusService) {
        let epochs = orch.engine.epoch_manager();
        assert_eq!(orch.engine.current_view(), 1, "catch-up does not move the view");
        assert_eq!(epochs.current_epoch(), 2);
        for view in 21..=30 {
            assert_eq!(epochs.epoch_for_view(view), epochs.current_epoch(), "view {view}");
            assert!(epochs.known_validator_set_for_view(view).is_some(), "view {view}");
        }
    }

    /// A commit_qc anchor one epoch past the engine's: unverifiable from the
    /// engine alone (no staged next set), verified under Profile 1's fixed
    /// genesis set, and still refused under any other set.
    #[test]
    fn range_qc_check_resolves_the_next_epoch_from_a_fixed_set() {
        use n42_network::h2_v4::commit_signing_message;
        use crate::range_catchup::QcCheck;
        use n42_primitives::bls::AggregateSignature;
        let (mut engine, _output_rx) = make_test_engine_with_fault_tolerance(4, 0, 1);
        let set = engine.epoch_manager().current_validator_set().clone();
        *engine.epoch_manager_mut() = EpochManager::with_epoch_length(set.clone(), 10);
        let identity = n42_network::h2_v4::H2V4ChainIdentity {
            chain_id: 4242,
            genesis_hash: B256::repeat_byte(0x42),
        };
        let (view, block_hash) = (15, B256::repeat_byte(0x15));
        let message = commit_signing_message(identity, view, block_hash, B256::ZERO);
        let signatures: Vec<_> = (0..3).map(|i| test_key(i).sign_h2_v4(&message)).collect();
        let refs: Vec<_> = signatures.iter().collect();
        let qc = n42_network::h2_wire::H2QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: AggregateSignature::aggregate(&refs).unwrap().to_bytes().to_vec(),
            signers_bitmap: vec![4, 0, 0b0111],
        };
        let check = |fixed: Option<&ValidatorSet>| {
            range_sync::range_qc_check(&engine, None, Some(identity), fixed, &qc)
        };
        assert_eq!(check(None), QcCheck::UnknownEpoch);
        assert_eq!(check(Some(&set)), QcCheck::Verified);
        let infos: Vec<_> = (0x60..0x64)
            .map(|seed| ValidatorInfo {
                address: Address::with_last_byte(seed),
                bls_public_key: test_key(seed).public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let other_set = ValidatorSet::new(&infos, 1);
        assert_eq!(check(Some(&other_set)), QcCheck::Invalid);
    }

    /// Serial catch-up path (one FCU per block) crosses epoch boundaries.
    #[tokio::test(flavor = "current_thread")]
    async fn serial_catchup_import_crosses_epoch_boundaries() {
        let (mut orch, mock, blocks) = epoch_catchup_fixture(25);
        for (_, view, rlp) in &blocks {
            assert!(
                orch.import_h2_v4_catchup_block(
                    n42_network::PeerId::random(),
                    n42_network::decode_gov5_block_rlp(rlp).unwrap(),
                    *view,
                    true,
                )
                .await
            );
        }
        assert_eq!(mock.fcu_heads().len(), 25);
        assert_eq!(orch.execution_validated_head_view, 25);
        assert_caught_up_through_epoch_two(&orch);
    }

    /// Batched range import (one FCU per batch) crosses epoch boundaries too:
    /// it runs the same per-block bookkeeping as the serial path.
    #[tokio::test(flavor = "current_thread")]
    async fn batched_range_import_crosses_epoch_boundaries() {
        let (mut orch, mock, blocks) = epoch_catchup_fixture(25);
        let source = n42_network::PeerId::random();
        let mut parent = orch.head_block_hash;
        let ready = blocks
            .iter()
            .map(|(hash, number, rlp)| {
                let block = crate::range_catchup::ReadyBlock {
                    source,
                    number: *number,
                    hash: *hash,
                    parent,
                    view: *number,
                    rlp: rlp.clone(),
                    loose_only: false,
                };
                parent = *hash;
                block
            })
            .collect();
        let (end, imported) = orch.import_range_batch_pipelined(ready, std::time::Instant::now()).await;
        assert!(matches!(end, range_import::BatchEnd::Done));
        assert_eq!(imported, 25);
        assert!(mock.fcu_heads().len() < 25, "batched: {:?}", mock.fcu_heads().len());
        assert_eq!(orch.execution_validated_head_view, 25);
        assert_caught_up_through_epoch_two(&orch);
    }

    /// E9 kill 10: a stale snapshot rewound the consensus head below reth's
    /// persisted head. A catch-up block reth already holds as persisted
    /// canonical must not get an FCU (reth answers "too deep reorg"), yet it
    /// must still advance the execution head and release the gated vote.
    #[tokio::test(flavor = "current_thread")]
    async fn catchup_skips_fcu_for_reth_persisted_canonical_block() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_number = 100;
        orch.head_block_hash = B256::repeat_byte(0x70);
        orch.execution_validated_head_view = 200;
        let (hash, rlp) = test_gov5_block_rlp(orch.head_block_hash, 101, 201);
        orch = orch.with_persisted_canonical_suffix(HashMap::from([(hash, 101)]));
        assert!(
            orch.import_h2_v4_catchup_block(
                n42_network::PeerId::random(),
                n42_network::decode_gov5_block_rlp(&rlp).unwrap(),
                201,
                true,
            )
            .await
        );
        assert!(mock.fcu_heads().is_empty(), "no FCU to reth's own persisted block");
        assert_eq!(orch.head_block_number, 101);
        assert_eq!(orch.execution_validated_head_view, 201);
        assert!(orch.persisted_canonical_suffix.is_empty());
    }

    /// A block at the same height as a persisted one but with another hash is
    /// a sibling reorg; it keeps its FCU.
    #[tokio::test(flavor = "current_thread")]
    async fn catchup_keeps_fcu_for_block_off_reth_persisted_chain() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_number = 100;
        orch.head_block_hash = B256::repeat_byte(0x70);
        orch.execution_validated_head_view = 200;
        let (hash, rlp) = test_gov5_block_rlp(orch.head_block_hash, 101, 201);
        orch = orch.with_persisted_canonical_suffix(HashMap::from([(B256::repeat_byte(0x99), 101)]));
        assert!(
            orch.import_h2_v4_catchup_block(
                n42_network::PeerId::random(),
                n42_network::decode_gov5_block_rlp(&rlp).unwrap(),
                201,
                true,
            )
            .await
        );
        assert_eq!(mock.fcu_heads(), vec![hash]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catchup_valid_fcu_before_commit_output_does_not_block_live_finalization() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_number = 100;
        orch.head_block_hash = B256::repeat_byte(0x70);
        orch.execution_validated_head_view = 200;
        let (hash, rlp) = test_gov5_block_rlp(orch.head_block_hash, 101, 201);
        assert!(
            orch.import_h2_v4_catchup_block(
                n42_network::PeerId::random(),
                n42_network::decode_gov5_block_rlp(&rlp).unwrap(),
                201,
                true,
            )
            .await
        );
        // Both a late original commit and a later view reusing that exact
        // hash are already finalized. Neither should dispatch an older FCU.
        for view in [201, 202] {
            orch.handle_block_committed(view, hash, test_commit_qc(view, hash), None)
                .await;
            assert_eq!(
                orch.async_commit_states[&view].stage,
                AsyncCommitStage::Finalized
            );
        }
        assert_eq!(mock.fcu_heads(), vec![hash]);
        orch.handle_finalize_done(201, hash, test_commit_qc(201, hash), false)
            .await;
        assert_eq!(
            orch.async_commit_states[&201].stage,
            AsyncCommitStage::Finalized
        );
        let next = B256::repeat_byte(0x71);
        orch.handle_block_committed(203, next, test_commit_qc(203, next), None)
            .await;
        assert_eq!(
            orch.async_commit_states[&203].stage,
            AsyncCommitStage::Committed
        );
        orch.handle_eager_import_done(next, 203, hash, 102, false, None)
            .await;
        assert_eq!(mock.fcu_heads(), vec![hash, next]);
        assert_eq!(
            orch.async_commit_states[&203].stage,
            AsyncCommitStage::Finalized
        );
    }

    /// A late-joining follower commits a block whose eager import returned
    /// Syncing (parent missing); sync then imports and finalizes it. The
    /// lifecycle entry must close, or the next commit's finalize FCU never
    /// runs (E2E scenario 4: the last node's head stayed three blocks behind).
    #[tokio::test(flavor = "current_thread")]
    async fn sync_import_closes_a_commit_that_was_waiting_for_execution() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        let parent = B256::repeat_byte(0x60);
        orch.head_block_hash = parent;
        orch.execution_validated_head_view = 1;

        let hash = B256::repeat_byte(0x61);
        orch.handle_block_committed(2, hash, test_commit_qc(2, hash), None)
            .await;
        assert_eq!(
            orch.async_commit_states[&2].stage,
            AsyncCommitStage::Committed
        );

        let broadcast = BlockDataBroadcast {
            block_hash: hash,
            view: 2,
            payload_json: serde_json::to_vec(&test_execution_data(parent, hash)).unwrap(),
            timestamp: 0,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        assert!(orch.import_and_notify(broadcast).await);
        assert_eq!(
            orch.async_commit_states[&2].stage,
            AsyncCommitStage::Finalized
        );

        // The next live commit is no longer blocked behind view 2.
        let next = B256::repeat_byte(0x62);
        orch.handle_block_committed(3, next, test_commit_qc(3, next), None)
            .await;
        orch.handle_eager_import_done(next, 3, hash, 3, false, None)
            .await;
        assert_eq!(mock.fcu_heads().last(), Some(&next));
        assert_eq!(
            orch.async_commit_states[&3].stage,
            AsyncCommitStage::Finalized
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catchup_finalized_hash_history_is_bounded_and_deduplicated() {
        let mut orch = make_test_orchestrator_with_state(None);
        let limit = h2_v4_catchup_buffer_blocks();
        for number in 0..=limit {
            let mut bytes = [0; 32];
            bytes[..8].copy_from_slice(&(number as u64).to_be_bytes());
            let hash = B256::from(bytes);
            orch.mark_catchup_commits_finalized(hash);
            orch.mark_catchup_commits_finalized(hash);
        }
        assert_eq!(orch.h2_v4_catchup_finalized.len(), limit);
        assert_eq!(orch.h2_v4_catchup_finalized_order.len(), limit);
        assert!(!orch.h2_v4_catchup_finalized.contains(&B256::ZERO));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catchup_nonvalid_fcu_preserves_commit_barrier() {
        for status in [PayloadStatusEnum::Syncing, PayloadStatusEnum::Accepted] {
            let (engine, output_rx) = make_test_engine();
            let (network, _cmd_rx, _prx) = make_test_network();
            let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
            let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, status));
            let mut orch =
                ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
            orch.el = Some(mock);
            orch.head_block_number = 100;
            orch.head_block_hash = B256::repeat_byte(0x70);
            orch.execution_validated_head_view = 200;
            let (hash, rlp) = test_gov5_block_rlp(orch.head_block_hash, 101, 201);
            orch.async_commit_states.insert(
                201,
                AsyncCommitState {
                    view: 201,
                    block_hash: hash,
                    commit_qc: test_commit_qc(201, hash),
                    stage: AsyncCommitStage::Committed,
                    finalize_in_flight: false,
                    committed_at: Instant::now(),
                },
            );
            assert!(
                !orch
                    .import_h2_v4_catchup_block(
                        n42_network::PeerId::random(),
                        n42_network::decode_gov5_block_rlp(&rlp).unwrap(),
                        201,
                        true,
                    )
                    .await
            );
            assert!(orch.h2_v4_catchup_finalized.is_empty());
            assert_eq!(
                orch.async_commit_states[&201].stage,
                AsyncCommitStage::Committed
            );
            assert_eq!(orch.head_block_number, 100);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn eager_leader_height_waits_for_fcu_and_reconnects_the_catchup_suffix() {
        let mut orch =
            make_test_orchestrator_with_state(None).with_h2_v4_participant(test_h2_identity());
        let parent = B256::repeat_byte(0x70);
        orch.head_block_hash = parent;
        orch.head_block_number = 100;
        orch.execution_validated_head_view = 200;
        let (leader, _) = test_gov5_block_rlp(parent, 101, 201);
        // No leader envelope has reached the metadata cache yet.
        orch.handle_eager_import_done(leader, 1, parent, 101, false, None)
            .await;
        assert_eq!(orch.head_block_hash, parent);
        assert_eq!(orch.head_block_number, 100);
        assert_eq!(orch.h2_v4_block_numbers[&leader], 101);
        orch.advance_execution_validated_head(201, leader, "test Valid leader FCU");
        assert_eq!(orch.head_block_number, 101);
        assert!(!orch.h2_v4_block_numbers.contains_key(&leader));
        let (_, child) = test_gov5_block_rlp(leader, 102, 202);
        assert!(orch.stage_h2_v4_catchup_block(
            n42_network::PeerId::random(),
            child,
            102,
            202,
            true,
        ));
        assert_eq!(orch.ready_h2_v4_catchup_heights(), Some(vec![102]));
    }

    #[test]
    fn full_h2_binding_cache_evicts_oldest_not_new_low_hash() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let mut oldest = B256::ZERO;

        for index in 0..2048_u64 {
            let mut bytes = [0xf0; 32];
            bytes[24..].copy_from_slice(&index.to_be_bytes());
            let hash = B256::from(bytes);
            if index == 0 {
                oldest = hash;
            }
            orch.remember_h2_v4_block_view(hash, index + 1);
        }

        let live_low_hash = B256::repeat_byte(0x05);
        orch.remember_h2_v4_block_view(live_low_hash, 4096);

        assert_eq!(orch.h2_v4_block_views.len(), 2048);
        assert!(
            orch.h2_v4_block_views.contains_key(&live_low_hash),
            "a newly authenticated low-valued hash must not evict itself"
        );
        assert!(
            !orch.h2_v4_block_views.contains_key(&oldest),
            "capacity eviction must remove the oldest binding"
        );
        let mut second_bytes = [0xf0; 32];
        second_bytes[24..].copy_from_slice(&1_u64.to_be_bytes());
        assert_eq!(
            orch.h2_v4_block_view_order.front().copied(),
            Some(B256::from(second_bytes))
        );
        assert_eq!(
            orch.h2_v4_block_view_order.back().copied(),
            Some(live_low_hash)
        );
    }

    #[test]
    fn direct_h2_successor_is_staged_before_a_later_child_activates_catchup() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let source = n42_network::PeerId::random();
        orch.head_block_number = 100;

        assert!(orch.stage_h2_v4_catchup_block(source, vec![0x01], 101, 201, false));
        assert!(!orch.h2_v4_catchup_active);
        assert!(orch.stage_h2_v4_catchup_block(source, vec![0x02], 102, 202, true));
        assert!(orch.h2_v4_catchup_active);
        assert_eq!(
            orch.h2_v4_catchup_blocks
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![101, 102],
            "the first missing parent must remain available when its child reveals the gap"
        );

        orch.head_block_number = 101;
        orch.prune_executed_h2_v4_catchup_history();
        assert_eq!(
            orch.h2_v4_catchup_blocks
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![102]
        );
    }

    #[test]
    fn staged_h2_successor_becomes_releasable_when_async_parent_advances_head() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let source = n42_network::PeerId::random();
        let old_head = B256::repeat_byte(0x60);
        let (parent_hash, _parent_rlp) = test_gov5_block_rlp(old_head, 101, 201);
        let (successor_hash, successor_rlp) = test_gov5_block_rlp(parent_hash, 102, 202);
        orch.head_block_hash = old_head;
        orch.head_block_number = 100;
        orch.remember_h2_v4_block_view(successor_hash, 202);

        assert!(orch.stage_h2_v4_catchup_block(source, successor_rlp, 102, 202, true));
        assert_eq!(
            orch.ready_h2_v4_catchup_heights(),
            None,
            "the successor must wait while its parent is still executing"
        );

        // This models the asynchronous parent new_payload/FCU completion that
        // previously left the already-buffered successor stranded forever.
        orch.head_block_hash = parent_hash;
        orch.head_block_number = 101;
        orch.prune_executed_h2_v4_catchup_history();

        assert_eq!(
            orch.ready_h2_v4_catchup_heights(),
            Some(vec![102]),
            "moving the durable head to the parent must release the staged successor"
        );
    }

    #[test]
    fn test_prev_randao_from_commit_qc() {
        use alloy_primitives::keccak256;

        // No commit QC → B256::ZERO
        let none_qc: Option<&QuorumCertificate> = None;
        let randao = none_qc
            .map(|qc| keccak256(qc.aggregate_signature.to_bytes()))
            .unwrap_or(B256::ZERO);
        assert_eq!(randao, B256::ZERO);

        // With commit QC → deterministic non-zero
        let qc = QuorumCertificate::genesis();
        let r1 = keccak256(qc.aggregate_signature.to_bytes());
        let r2 = keccak256(qc.aggregate_signature.to_bytes());
        assert_eq!(r1, r2, "must be deterministic");
    }

    #[test]
    fn test_with_recovered_commit_qc_restores_prev_randao() {
        use alloy_primitives::keccak256;

        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);

        // Before recovery: prev_randao_cache is ZERO
        assert_eq!(orch.prev_randao_cache, B256::ZERO);

        // After recovery: prev_randao_cache matches QC hash
        let qc = QuorumCertificate::genesis();
        let expected = keccak256(qc.aggregate_signature.to_bytes());
        let orch = orch.with_recovered_commit_qc(qc);
        assert_eq!(orch.prev_randao_cache, expected);
        assert!(orch.last_commit_qc.is_some());
    }

    #[test]
    fn recovered_head_timestamp_keeps_first_build_above_durable_parent() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_recovered_head_timestamp(2_000_000_000);
        let attrs = orch.build_payload_attributes(Some(1_900_000_000), B256::ZERO);
        assert_eq!(attrs.timestamp, 2_000_000_001);
        let mut orch = orch.with_recovered_head_timestamp(1);
        assert_eq!(
            orch.build_payload_attributes(Some(1), B256::ZERO).timestamp,
            2_000_000_001
        );
    }

    #[test]
    fn test_connected_validator_peer_count() {
        let (engine, output_rx) = make_test_engine_with_validator_count(2, 0);
        let mock_peers = vec![
            (0u32, Keypair::generate_ed25519().public().to_peer_id()),
            (1u32, Keypair::generate_ed25519().public().to_peer_id()),
        ];
        let network = Arc::new(MockConsensusNetwork::with_peers(mock_peers.clone()));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);

        let non_validator = Keypair::generate_ed25519().public().to_peer_id();
        orch.connected_peers.insert(non_validator);
        orch.connected_peers.insert(mock_peers[0].1);
        orch.connected_peers.insert(mock_peers[1].1);

        assert_eq!(orch.connected_validator_peer_count(), 2);
    }

    #[test]
    fn test_has_quorum_peers() {
        let (engine, output_rx) = make_test_engine_with_validator_count(7, 1);
        let mock_peers = (0..7)
            .map(|idx| {
                (
                    idx as u32,
                    Keypair::generate_ed25519().public().to_peer_id(),
                )
            })
            .collect::<Vec<_>>();
        let network = Arc::new(MockConsensusNetwork::with_peers(mock_peers.clone()));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);

        orch.connected_peers.insert(mock_peers[0].1);
        orch.connected_peers.insert(mock_peers[1].1);
        orch.connected_peers.insert(mock_peers[2].1);

        assert!(!orch.has_quorum_peers());
        orch.connected_peers.insert(mock_peers[4].1);
        assert!(orch.has_quorum_peers());
    }

    #[tokio::test]
    async fn h2_v4_participant_publishes_local_txs_on_the_gov5_topic_instead_of_forwarding() {
        // A known, connected leader that is not us: bound mode would forward.
        let (engine, output_rx) = make_test_engine_with_validator_count(4, 1);
        let leader = engine.current_leader_index();
        let leader_peer = Keypair::generate_ed25519().public().to_peer_id();
        let network = Arc::new(MockConsensusNetwork::with_peers(vec![(
            leader,
            leader_peer,
        )]));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network.clone(), net_event_rx, output_rx);
        let (import_tx, mut import_rx) = mpsc::channel(8);
        let (_broadcast_tx, broadcast_rx) = mpsc::channel(8);
        orch = orch.with_tx_pool_bridge(import_tx, broadcast_rx);

        // Not a participant: the old path forwards to the leader.
        if !orch.engine.is_current_leader() {
            orch.tx_forward_buffer = vec![vec![0xaa]];
            orch.flush_tx_forward_buffer().await;
            assert_eq!(network.forwarded_tx_batches.lock().unwrap().len(), 1);
            assert!(network.gov5_tx_publishes.lock().unwrap().is_empty());
        }

        orch.h2_v4_identity = Some(test_h2_identity());
        orch.tx_forward_buffer = vec![vec![0x01], vec![0x02]];
        let forwarded_before = network.forwarded_tx_batches.lock().unwrap().len();
        orch.flush_tx_forward_buffer().await;
        assert_eq!(
            *network.gov5_tx_publishes.lock().unwrap(),
            vec![vec![vec![0x01], vec![0x02]]]
        );
        assert_eq!(
            network.forwarded_tx_batches.lock().unwrap().len(),
            forwarded_before,
            "nothing goes out twice"
        );
        assert!(orch.tx_forward_buffer.is_empty());
        // The transactions came from the local pool: no re-import.
        assert!(import_rx.try_recv().is_err());

        // Unbound Profile 1 takes the same path.
        let mut orch = orch.with_unbound_validator_peers(true);
        orch.tx_forward_buffer = vec![vec![0x03]];
        orch.flush_tx_forward_buffer().await;
        assert_eq!(network.gov5_tx_publishes.lock().unwrap().len(), 2);
        assert!(import_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn gov5_gossiped_transactions_land_in_the_pool_import_channel() {
        let (engine, output_rx) = make_test_engine_with_validator_count(4, 1);
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let orch = ConsensusService::new(engine, network.clone(), net_event_rx, output_rx);
        let (import_tx, mut import_rx) = mpsc::channel(8);
        let (_broadcast_tx, broadcast_rx) = mpsc::channel(8);
        let mut orch = orch.with_tx_pool_bridge(import_tx, broadcast_rx);
        orch.h2_v4_identity = Some(test_h2_identity());

        let txs = vec![vec![0xf8, 0x01], vec![0xb8, 0x02]];
        orch.handle_network_event(NetworkEvent::Gov5TransactionsReceived {
            source: Keypair::generate_ed25519().public().to_peer_id(),
            txs: txs.clone(),
        })
        .await;
        assert_eq!(import_rx.try_recv().unwrap(), txs);
        assert!(
            network.gov5_tx_publishes.lock().unwrap().is_empty(),
            "no echo"
        );
    }

    #[test]
    fn unbound_profile1_leader_counts_connected_peers_for_quorum() {
        // A Profile-1 validator without PeerId bindings has an empty
        // validator routing table: the build gate must not wait on it forever.
        let (engine, output_rx) = make_test_engine_with_validator_count(4, 1);
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);
        assert_eq!(orch.quorum_peers_needed(), 2);
        orch.connected_peers.insert(Keypair::generate_ed25519().public().to_peer_id());
        orch.connected_peers.insert(Keypair::generate_ed25519().public().to_peer_id());
        assert!(!orch.has_quorum_peers(), "bound mode counts routed validators only");

        let mut orch = orch.with_unbound_validator_peers(true);
        assert!(orch.has_quorum_peers());
        orch.connected_peers.clear();
        orch.connected_peers.insert(Keypair::generate_ed25519().public().to_peer_id());
        assert!(!orch.has_quorum_peers());
    }

    #[test]
    fn test_quorum_peers_needed_uses_engine_quorum() {
        let (engine, output_rx) = make_test_engine_with_fault_tolerance(7, 1, 1);
        let mock_peers = (0..7)
            .map(|idx| {
                (
                    idx as u32,
                    Keypair::generate_ed25519().public().to_peer_id(),
                )
            })
            .collect::<Vec<_>>();
        let network = Arc::new(MockConsensusNetwork::with_peers(mock_peers.clone()));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);

        assert_eq!(orch.quorum_peers_needed(), 5);
        for (_, peer_id) in mock_peers.iter().take(4) {
            orch.connected_peers.insert(*peer_id);
        }
        assert!(!orch.has_quorum_peers());
        orch.connected_peers.insert(mock_peers[4].1);
        assert!(orch.has_quorum_peers());
    }

    #[test]
    fn test_quorum_peers_needed_single_validator() {
        let (engine, output_rx) = make_test_engine_with_validator_count(1, 0);
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let orch = ConsensusService::new(engine, network, net_event_rx, output_rx);
        assert_eq!(orch.quorum_peers_needed(), 0);
        assert!(orch.has_quorum_peers());
    }

    #[test]
    fn test_quorum_peers_needed_zero_fault_multi_validator() {
        let (engine, output_rx) = make_test_engine_with_fault_tolerance(3, 1, 0);
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let orch = ConsensusService::new(engine, network, net_event_rx, output_rx);
        assert_eq!(orch.quorum_peers_needed(), 2);
        assert!(!orch.has_quorum_peers());
    }

    #[tokio::test]
    async fn test_startup_leader_gate_waits_for_validator_quorum() {
        let (engine, output_rx) = make_test_engine_with_validator_count(7, 1);
        let mock_peers = (0..7)
            .map(|idx| {
                (
                    idx as u32,
                    Keypair::generate_ed25519().public().to_peer_id(),
                )
            })
            .collect::<Vec<_>>();
        let network = Arc::new(MockConsensusNetwork::with_peers(mock_peers.clone()));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);

        orch.begin_leader_build_wait(LeaderBuildWaitMode::Direct, None);

        for idx in 0..3 {
            orch.handle_network_event(NetworkEvent::PeerConnected(mock_peers[idx as usize].1))
                .await;
            assert!(orch.leader_build_waiting_view.is_some());
        }
        orch.handle_network_event(NetworkEvent::PeerConnected(mock_peers[3].1))
            .await;
        assert!(orch.leader_build_waiting_view.is_none());
    }

    #[tokio::test]
    async fn test_startup_leader_gate_honors_warmup_floor_after_quorum() {
        let (engine, output_rx) = make_test_engine_with_validator_count(7, 1);
        let mock_peers = (0..7)
            .map(|idx| {
                (
                    idx as u32,
                    Keypair::generate_ed25519().public().to_peer_id(),
                )
            })
            .collect::<Vec<_>>();
        let network = Arc::new(MockConsensusNetwork::with_peers(mock_peers.clone()));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);
        let view = orch.engine.current_view();

        orch.begin_leader_build_wait(LeaderBuildWaitMode::Direct, None);
        orch.leader_build_not_before = Some((view, Instant::now() + Duration::from_secs(60)));

        for (_, peer_id) in mock_peers.iter().take(4) {
            orch.handle_network_event(NetworkEvent::PeerConnected(*peer_id))
                .await;
        }

        assert_eq!(
            orch.leader_build_waiting_view,
            Some((view, LeaderBuildWaitMode::Direct))
        );
        assert!(orch.leader_build_not_before.is_some());
        assert!(orch.next_build_at.is_some());

        orch.leader_build_not_before = Some((view, Instant::now()));
        orch.evaluate_leader_build_wait(None).await;

        assert!(orch.leader_build_waiting_view.is_none());
        assert!(orch.leader_build_not_before.is_none());
    }

    #[test]
    fn test_leader_build_timer_rearms_direct_wait_after_scheduled_gate_clears() {
        let (engine, output_rx) = make_test_engine_with_validator_count(7, 1);
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);

        assert!(orch.leader_build_waiting_view.is_none());

        orch.arm_leader_build_timer_as_direct_wait(Some(12345));

        assert_eq!(
            orch.leader_build_waiting_view,
            Some((orch.engine.current_view(), LeaderBuildWaitMode::Direct))
        );
        assert_eq!(orch.next_slot_timestamp, Some(12345));
    }

    #[test]
    fn test_leader_build_timer_preserves_existing_wait_mode() {
        let (engine, output_rx) = make_test_engine_with_validator_count(7, 1);
        let network = Arc::new(MockConsensusNetwork::default());
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, network, net_event_rx, output_rx);

        orch.begin_leader_build_wait(LeaderBuildWaitMode::Scheduled, None);
        orch.arm_leader_build_timer_as_direct_wait(None);

        assert_eq!(
            orch.leader_build_waiting_view,
            Some((orch.engine.current_view(), LeaderBuildWaitMode::Scheduled))
        );
    }

    /// Counting StateSink: records every applied diff (Task 2 spy).
    struct SpyStateSink {
        applies: Arc<Mutex<Vec<usize>>>, // account counts per apply
    }

    impl SpyStateSink {
        fn new() -> (Arc<Self>, Arc<Mutex<Vec<usize>>>) {
            let applies = Arc::new(Mutex::new(Vec::new()));
            (
                Arc::new(Self {
                    applies: Arc::clone(&applies),
                }),
                applies,
            )
        }
    }

    impl crate::sinks::StateSink for SpyStateSink {
        fn apply_diff(
            &self,
            _block_hash: B256,
            diff: &n42_execution::state_diff::StateDiff,
        ) -> Result<(u64, B256), String> {
            self.applies.lock().expect("spy sink lock").push(diff.len());
            Ok((1, B256::repeat_byte(0xAB)))
        }
    }

    async fn drain_spawned_tasks() {
        // The sidecar worker runs the sink on spawn_blocking; yield until
        // the pool has run it.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// Task 2: a committed block whose execution reth REJECTS must never reach
    /// the sidecar state trees; the rejected diff is discarded, and the sink
    /// records zero applies.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sidecar_diff_withheld_when_execution_rejected() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let previous_head = B256::repeat_byte(0x11);
        let bad_hash = B256::repeat_byte(0xDD);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Invalid {
                validation_error: "stale nonce".to_string(),
            },
            PayloadStatusEnum::Syncing,
        ));
        let (sink, applies) = SpyStateSink::new();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el);
        orch.jmt = Some(sink);
        orch.head_block_hash = previous_head;
        orch.async_finalize_fcu = false;
        orch.pending_block_data
            .insert(bad_hash, test_block_data(previous_head, bad_hash, 1).into());
        // The broadcast fixture carries no execution output, so stage the diff
        // directly - the staging/flush timing is what this test pins down.
        orch.pending_sidecar_diffs.insert(
            1,
            (bad_hash, n42_execution::state_diff::StateDiff::default()),
        );

        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: bad_hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;
        orch.handle_commit_execution_timeout(1, bad_hash);
        let (hash, view, outcome, ts) =
            tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv())
                .await
                .expect("bg import finishes")
                .expect("channel open");
        assert_eq!(outcome, ImportOutcome::Invalid);
        orch.handle_import_done(hash, view, outcome, ts).await;
        drain_spawned_tasks().await;

        assert!(
            applies.lock().unwrap().is_empty(),
            "sidecar sink must not see a diff for an execution-rejected block"
        );
        assert!(
            orch.pending_sidecar_diffs.is_empty(),
            "a rejected block's staged diff must be discarded"
        );
    }

    /// Task 2 happy path: once execution IS confirmed (head advances to the
    /// block), the staged diff is applied exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sidecar_diff_applied_once_after_confirmation() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let good_hash = B256::repeat_byte(0x22);
        let (sink, applies) = SpyStateSink::new();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.jmt = Some(sink);
        orch.pending_sidecar_diffs.insert(
            1,
            (good_hash, n42_execution::state_diff::StateDiff::default()),
        );

        orch.advance_execution_validated_head(1, good_hash, "test confirmation");
        drain_spawned_tasks().await;
        assert_eq!(
            applies.lock().unwrap().len(),
            1,
            "confirmed block applies its staged diff exactly once"
        );
        assert!(orch.pending_sidecar_diffs.is_empty());

        // A second confirmation of the same hash is a no-op (diff consumed).
        orch.advance_execution_validated_head(1, good_hash, "duplicate confirmation");
        drain_spawned_tasks().await;
        assert_eq!(applies.lock().unwrap().len(), 1);
    }

    /// F8: a missing committed diff is an ordering barrier. A later confirmed
    /// diff waits, then both apply in order once late BlockData repairs the gap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sidecar_missing_diff_pauses_and_late_block_data_recovers_in_order() {
        use n42_execution::state_diff::{AccountChangeType, AccountDiff, StateDiff};

        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let (sink, applies) = SpyStateSink::new();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.jmt = Some(sink);

        let parent = B256::repeat_byte(0x30);
        let missing_hash = B256::repeat_byte(0x31);
        let later_hash = B256::repeat_byte(0x32);
        orch.missing_sidecar_diffs.insert(1, missing_hash);
        let mut later_diff = StateDiff::default();
        for index in 0..2u8 {
            later_diff.accounts.insert(
                Address::with_last_byte(index + 1),
                AccountDiff {
                    change_type: AccountChangeType::Created,
                    balance: None,
                    nonce: None,
                    code_change: None,
                    storage: BTreeMap::new(),
                },
            );
        }
        orch.pending_sidecar_diffs
            .insert(2, (later_hash, later_diff));

        orch.advance_execution_validated_head(1, missing_hash, "confirm missing diff hash");
        orch.advance_execution_validated_head(2, later_hash, "confirm across missing diff");
        drain_spawned_tasks().await;
        assert!(
            applies.lock().unwrap().is_empty(),
            "view 2 must not apply across the missing view 1 diff"
        );
        assert!(orch.pending_sidecar_diffs.contains_key(&2));

        let late_data = test_block_data_with_empty_execution(parent, missing_hash, 1);
        orch.cache_pending_block_data(missing_hash, late_data, &[missing_hash]);
        drain_spawned_tasks().await;

        assert_eq!(
            *applies.lock().unwrap(),
            vec![0, 2],
            "recovered view 1 must apply before the already-confirmed view 2"
        );
        assert!(orch.missing_sidecar_diffs.is_empty());
        assert!(orch.pending_sidecar_diffs.is_empty());
    }

    #[test]
    fn asynchronous_state_diff_completion_closes_committed_gap() {
        use n42_execution::state_diff::StateDiff;

        let mut orch = make_test_orchestrator_with_state(None);
        let parent = B256::repeat_byte(0x41);
        let block_hash = B256::repeat_byte(0x42);
        let data = test_block_data(parent, block_hash, 7);
        assert!(orch.cache_pending_block_data(block_hash, data, &[block_hash]));
        orch.missing_sidecar_diffs.insert(7, block_hash);

        orch.handle_state_diff_ready(block_hash, StateDiff::default());

        assert!(!orch.missing_sidecar_diffs.contains_key(&7));
        assert_eq!(
            orch.pending_sidecar_diffs.get(&7).map(|entry| entry.0),
            Some(block_hash)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sidecar_diffs_apply_in_committed_view_order() {
        use n42_execution::state_diff::{AccountChangeType, AccountDiff, StateDiff};

        fn diff_with_accounts(count: u8) -> StateDiff {
            let mut diff = StateDiff::default();
            for index in 0..count {
                diff.accounts.insert(
                    Address::with_last_byte(index + 1),
                    AccountDiff {
                        change_type: AccountChangeType::Modified,
                        balance: None,
                        nonce: None,
                        code_change: None,
                        storage: BTreeMap::new(),
                    },
                );
            }
            diff
        }

        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let (sink, applies) = SpyStateSink::new();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.jmt = Some(sink);
        let first_hash = B256::repeat_byte(0x23);
        let second_hash = B256::repeat_byte(0x24);
        orch.pending_sidecar_diffs
            .insert(1, (first_hash, diff_with_accounts(1)));
        orch.pending_sidecar_diffs
            .insert(2, (second_hash, diff_with_accounts(2)));

        // The later completion arrives first, but cannot authorize the staged
        // earlier hash by itself. Once the exact earlier completion arrives,
        // the worker applies both diffs in view order without regressing head.
        orch.advance_execution_validated_head(2, second_hash, "later confirmation first");
        assert!(applies.lock().unwrap().is_empty());
        orch.advance_execution_validated_head(1, first_hash, "earlier confirmation observed late");
        drain_spawned_tasks().await;

        assert_eq!(*applies.lock().unwrap(), vec![1, 2]);
        assert!(orch.pending_sidecar_diffs.is_empty());
        assert!(orch.sidecar_apply_queue.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sidecar_flush_rejects_diff_for_noncanonical_hash_at_view() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let (sink, applies) = SpyStateSink::new();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.jmt = Some(sink);
        let forged_hash = B256::repeat_byte(0x81);
        let canonical_hash = B256::repeat_byte(0x82);
        orch.pending_sidecar_diffs.insert(
            1,
            (forged_hash, n42_execution::state_diff::StateDiff::default()),
        );

        orch.advance_execution_validated_head(1, canonical_hash, "canonical import");
        drain_spawned_tasks().await;

        assert!(applies.lock().unwrap().is_empty());
        assert!(!orch.pending_sidecar_diffs.contains_key(&1));
        assert_eq!(orch.missing_sidecar_diffs.get(&1), Some(&canonical_hash));
    }

    /// F7 defense-in-depth: if an out-of-order entry ever reaches the apply
    /// queue, the single FIFO worker skips it rather than applying a lower view
    /// after a higher one (which would diverge the append-ordered root).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sidecar_worker_skips_out_of_order_apply_across_worker_restarts() {
        use n42_execution::state_diff::{AccountChangeType, AccountDiff, StateDiff};

        fn diff_with_accounts(count: u8) -> StateDiff {
            let mut diff = StateDiff::default();
            for index in 0..count {
                diff.accounts.insert(
                    Address::with_last_byte(index + 1),
                    AccountDiff {
                        change_type: AccountChangeType::Modified,
                        balance: None,
                        nonce: None,
                        code_change: None,
                        storage: BTreeMap::new(),
                    },
                );
            }
            diff
        }

        // NB: the worker runs on spawn_blocking (a separate thread), so a
        // thread-local metrics recorder would not see its counter — the
        // observable `applies` order below is the assertion that matters.
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let (sink, applies) = SpyStateSink::new();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.jmt = Some(sink);
        let hash = B256::repeat_byte(0x25);

        // First worker lifetime: normally apply view 2, then let the queue drain
        // and the worker exit.
        orch.pending_sidecar_diffs
            .insert(2, (hash, diff_with_accounts(2)));
        orch.advance_execution_validated_head(2, hash, "confirm view 2");
        drain_spawned_tasks().await;
        assert_eq!(*applies.lock().unwrap(), vec![2]);

        // Second worker lifetime: inject stale view 1 before normally-confirmed
        // view 3. A worker-local last-view variable would reset to zero here and
        // incorrectly apply [1, 3]; the shared high-water mark must skip 1.
        orch.sidecar_apply_queue
            .lock()
            .unwrap()
            .push_back((1, hash, diff_with_accounts(1)));
        orch.pending_sidecar_diffs
            .insert(3, (hash, diff_with_accounts(3)));
        orch.advance_execution_validated_head(3, hash, "confirm view 3");
        drain_spawned_tasks().await;

        assert_eq!(
            *applies.lock().unwrap(),
            vec![2, 3],
            "the out-of-order lower view must be skipped, not applied"
        );
    }

    /// Task 3: a stale pending finalization whose block the committed ring
    /// still holds re-drives the import LOCALLY - no sync round-trip for data
    /// this node already has.
    #[tokio::test]
    async fn stale_pending_finalization_redrives_from_committed_broadcast() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let head = B256::repeat_byte(0x31);
        let committed_hash = B256::repeat_byte(0x44);
        let raw = test_block_data(head, committed_hash, 3);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el.clone());
        orch.pending_block_data.insert(committed_hash, raw.into());
        orch.store_committed_block(3, committed_hash, QuorumCertificate::genesis(), None, &[]);
        orch.defer_finalization(3, committed_hash, QuorumCertificate::genesis());
        orch.pending_block_data.clear(); // the eviction that used to force a sync

        orch.handle_view_changed(6).await; // 3 views past the pending one

        assert!(
            orch.pending_finalization.is_none(),
            "stale pending finalization is consumed"
        );
        assert!(
            !orch.sync_in_flight,
            "locally retained broadcast must not fall back to sync"
        );
        let (hash, view, outcome, _ts) =
            tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv())
                .await
                .expect("local re-drive import completes")
                .expect("channel open");
        assert_eq!((hash, view), (committed_hash, 3));
        assert_eq!(
            outcome,
            ImportOutcome::Valid,
            "the retained broadcast re-imports successfully"
        );
        assert_eq!(
            mock_el.new_payload_hashes(),
            vec![committed_hash],
            "the re-drive imports the retained broadcast through new_payload"
        );
        // The block IS committed - the re-driven import legitimately finishes
        // with the commit-authorized fork-choice update (Case B semantics).
        assert_eq!(mock_el.fcu_heads(), vec![committed_hash]);
    }

    /// Task 3 fallback: with no retained broadcast the stale finalization
    /// still goes to sync (the pre-existing behavior).
    #[tokio::test]
    async fn stale_pending_finalization_without_payload_falls_back_to_sync() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let committed_hash = B256::repeat_byte(0x55);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.connected_peers.insert(n42_network::PeerId::random());
        orch.defer_finalization(3, committed_hash, QuorumCertificate::genesis());

        orch.handle_view_changed(6).await;

        assert!(orch.pending_finalization.is_none());
        assert!(
            orch.sync_in_flight,
            "no local data -> sync is the only recovery"
        );
        assert!(!orch.bg_import_hashes.contains(&committed_hash));
    }

    /// Task 5: import paths must NEVER move reth fork choice - the
    /// single-canonical-writer invariant. Passive block data import and the
    /// commit-driven finalize are driven back to back; only the finalize may
    /// produce an attribute-less FCU.
    #[tokio::test]
    async fn import_paths_never_issue_fcu() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let head = B256::repeat_byte(0x61);
        let block_hash = B256::repeat_byte(0x62);
        let mock_el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el.clone());
        orch.head_block_hash = head;
        orch.async_finalize_fcu = false;

        // Passive path: block data arrives from the network.
        orch.handle_block_data(test_block_data(head, block_hash, 1))
            .await;
        assert!(
            mock_el.fcu_heads().is_empty(),
            "passive block-data import must not call forkchoiceUpdated"
        );

        // Commit-driven finalize is the ONLY canonical writer.
        orch.finalize_committed_block(1, block_hash, QuorumCertificate::genesis())
            .await;
        assert!(
            !mock_el.fcu_heads().is_empty(),
            "finalize is expected to move the fork choice"
        );
        assert_eq!(mock_el.fcu_heads(), vec![block_hash]);
    }

    // ─────────────────────────────────────────────────────────────────────
    // Restart-boundary hardening (PR #21 re-audit T1-T4)
    // ─────────────────────────────────────────────────────────────────────

    /// T2 unit: the FCU-suppression predicate refuses only backward or
    /// sideways moves; a strictly-newer view, an idempotent re-import of the
    /// same head, and the view-0 restart/genesis seed are all admissible.
    #[test]
    fn import_would_regress_head_is_backward_or_sideways_only() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let head = B256::repeat_byte(0x22);
        orch.execution_validated_head_view = 5;
        orch.head_block_hash = head;

        assert!(
            orch.import_would_regress_head(4, B256::repeat_byte(0x33)),
            "strictly older view regresses"
        );
        assert!(
            orch.import_would_regress_head(5, B256::repeat_byte(0x33)),
            "same view, different hash is a sideways regress"
        );
        assert!(
            !orch.import_would_regress_head(5, head),
            "same view, same head is idempotent, not a regress"
        );
        assert!(
            !orch.import_would_regress_head(6, B256::repeat_byte(0x33)),
            "strictly newer view is forward"
        );

        // View 0 is the restart/genesis seed: the same-view conflict is exempt
        // so the very first advance can seed the head.
        orch.execution_validated_head_view = 0;
        assert!(!orch.import_would_regress_head(0, B256::repeat_byte(0x77)));
    }

    /// T2b core (F1): a stale block reth would accept as `Valid`, imported at a
    /// view at or below the execution-validated head, must NOT move reth fork
    /// choice backward. The guard fires ahead of the FCU side effect.
    #[tokio::test(flavor = "current_thread")]
    async fn sync_import_below_validated_head_issues_no_backward_fcu() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let head = B256::repeat_byte(0x50);
        let old_hash = B256::repeat_byte(0x40);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let el: Arc<dyn ExecutionLayer> = mock.clone();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(el);
        orch.head_block_hash = head;
        orch.execution_validated_head_view = 10;

        let broadcast = BlockDataBroadcast {
            block_hash: old_hash,
            view: 5,
            payload_json: serde_json::to_vec(&test_execution_data(head, old_hash)).unwrap(),
            timestamp: 0,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        let _ = orch.import_and_notify(broadcast).await;

        assert!(
            mock.fcu_heads().is_empty(),
            "an import below the validated head must not fork-choice-update reth backward"
        );
        assert_eq!(
            orch.head_block_hash, head,
            "the execution-validated head must not regress"
        );
        let skipped =
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| {
                    (key.key().name() == "n42_import_fcu_skipped_backward_total").then_some(value)
                });
        assert_eq!(skipped, Some(DebugValue::Counter(1)));
    }

    /// One peer in the request group must not be able to stall the consensus
    /// task with a frame full of entries that each need BLS verification.
    #[tokio::test(flavor = "current_thread")]
    async fn oversized_sync_response_is_dropped_before_any_verification() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let peer = n42_network::PeerId::random();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.sync_request_range = Some((10, 20));
        orch.sync_requested_peers.insert(peer);

        let block = n42_network::SyncBlock {
            view: 15,
            block_hash: B256::repeat_byte(0x34),
            commit_qc: QuorumCertificate::genesis(),
            payload: vec![1],
            validator_changes: None,
        };
        let response = n42_network::BlockSyncResponse {
            blocks: vec![block; 129],
            peer_committed_view: 20,
            execution_lineage: Vec::new(),
        };
        orch.handle_sync_response(peer, response).await;

        let oversized =
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| {
                    (key.key().name() == "n42_sync_responses_oversized_total").then_some(value)
                });
        assert_eq!(oversized, Some(DebugValue::Counter(1)));
    }

    /// T2a: a sync response block outside the requested `[from_view, to_view]`
    /// range is dropped before QC verification and never counted.
    #[tokio::test(flavor = "current_thread")]
    async fn sync_response_drops_blocks_outside_requested_range() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let peer = n42_network::PeerId::random();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.sync_request_range = Some((10, 20));
        orch.sync_requested_peers.insert(peer);
        let before = orch.committed_block_count;

        let response = n42_network::BlockSyncResponse {
            blocks: vec![n42_network::SyncBlock {
                view: 5, // below the requested [10, 20]
                block_hash: B256::repeat_byte(0x33),
                commit_qc: QuorumCertificate::genesis(),
                payload: vec![1, 2, 3], // non-empty so it is not skipped as empty
                validator_changes: None,
            }],
            peer_committed_view: 5,
            execution_lineage: Vec::new(),
        };
        orch.handle_sync_response(peer, response).await;

        assert_eq!(
            orch.committed_block_count, before,
            "an out-of-range block must not be counted"
        );
        let dropped =
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| {
                    (key.key().name() == "n42_sync_blocks_out_of_range_total").then_some(value)
                });
        assert_eq!(dropped, Some(DebugValue::Counter(1)));
    }

    #[test]
    fn sync_qc_rejects_old_committee_signing_future_view() {
        let (mut engine, output_rx) = make_test_engine_with_validator_count(4, 0);
        let old_keys: Vec<_> = (0..4).map(test_key).collect();
        let old_set = engine.epoch_manager().current_validator_set().clone();
        *engine.epoch_manager_mut() = EpochManager::with_epoch_length(old_set.clone(), 10);

        let next_infos = (0..5)
            .map(|i| {
                let key = test_key(0x80 + i);
                ValidatorInfo {
                    address: Address::with_last_byte(0x80 + i),
                    bls_public_key: key.public_key(),
                    p2p_peer_id: None,
                }
            })
            .collect::<Vec<_>>();
        engine
            .epoch_manager_mut()
            .stage_next_epoch(&next_infos, 1)
            .unwrap();
        assert!(engine.epoch_manager_mut().advance_epoch());

        let block_hash = B256::repeat_byte(0xA9);
        let message =
            n42_consensus::protocol::quorum::commit_signing_message(11, &block_hash, &B256::ZERO);
        let signatures = old_keys[..3]
            .iter()
            .map(|key| key.sign(&message))
            .collect::<Vec<_>>();
        let signature_refs = signatures.iter().collect::<Vec<_>>();
        let aggregate_signature =
            n42_primitives::bls::AggregateSignature::aggregate(&signature_refs).unwrap();
        let mut signers = QuorumCertificate::genesis().signers;
        signers.resize(4, false);
        for index in 0..3 {
            signers.set(index, true);
        }
        let commit_qc = QuorumCertificate {
            view: 11,
            block_hash,
            aggregate_signature,
            signers,
        };

        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let service = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        let block = n42_network::SyncBlock {
            view: 11,
            block_hash,
            commit_qc,
            payload: vec![1],
            validator_changes: None,
        };

        assert!(
            !service.verify_sync_block_qc(&block),
            "a cryptographically valid old committee is not authorized at the future view"
        );
    }

    /// A CommitQC child can finalize a prepared execution ancestor that has no
    /// CommitQC of its own. Restart recovery must import both raw payloads in
    /// parent order, preserve their compact outputs for later peers, advance
    /// the real execution block number, and apply both Twig/QMDB sidecars.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sync_recovers_prepared_ancestor_execution_lineage() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let peer = n42_network::PeerId::random();
        let durable_head = B256::repeat_byte(0x43);
        let prepared_hash = B256::repeat_byte(0x44);
        let committed_hash = B256::repeat_byte(0x45);
        let prepared_data =
            test_block_data_with_empty_execution_at_number(durable_head, prepared_hash, 2, 144);
        let committed_data =
            test_block_data_with_empty_execution_at_number(prepared_hash, committed_hash, 3, 145);
        let committed_broadcast: BlockDataBroadcast =
            bincode::deserialize(&committed_data).expect("test broadcast decodes");
        let mock = Arc::new(MockExecutionLayer::with_fcu_statuses(
            PayloadStatusEnum::Valid,
            [PayloadStatusEnum::Valid, PayloadStatusEnum::Valid],
        ));
        let el: Arc<dyn ExecutionLayer> = mock.clone();
        let (twig, applies) = SpyStateSink::new();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_twig(twig);
        orch.el = Some(el);
        orch.head_block_hash = durable_head;
        orch.execution_validated_head_view = 1;
        orch.committed_block_count = 143;
        orch.sync_in_flight = true;
        orch.sync_started_at = Some(Instant::now());
        orch.sync_request_range = Some((2, 3));
        orch.sync_requested_peers.insert(peer);

        orch.handle_sync_response(
            peer,
            n42_network::BlockSyncResponse {
                blocks: vec![n42_network::SyncBlock {
                    view: 3,
                    block_hash: committed_hash,
                    commit_qc: test_commit_qc(3, committed_hash),
                    payload: committed_broadcast.payload_json.clone(),
                    validator_changes: None,
                }],
                peer_committed_view: 3,
                execution_lineage: vec![
                    n42_network::SyncPayload {
                        view: 2,
                        block_hash: prepared_hash,
                        block_data: prepared_data,
                    },
                    n42_network::SyncPayload {
                        view: 3,
                        block_hash: committed_hash,
                        block_data: committed_data,
                    },
                ],
            },
        )
        .await;
        drain_spawned_tasks().await;

        assert_eq!(
            mock.new_payload_hashes(),
            vec![prepared_hash, committed_hash],
            "reth receives the prepared ancestor before its CommitQC child"
        );
        assert_eq!(mock.fcu_heads(), vec![prepared_hash, committed_hash]);
        assert_eq!(orch.head_block_hash, committed_hash);
        assert_eq!(orch.execution_validated_head_view, 3);
        assert_eq!(
            orch.committed_block_count, 145,
            "metadata follows the execution payload number, not CommitQC count"
        );
        let retained = orch
            .committed_blocks
            .back()
            .expect("synced committed block retained");
        assert_eq!(retained.execution_lineage.len(), 2);
        assert_eq!(retained.execution_lineage[0].block_hash, prepared_hash);
        assert_eq!(retained.execution_lineage[1].block_hash, committed_hash);
        assert_eq!(
            applies.lock().expect("spy sink lock").len(),
            2,
            "both execution StateDiffs reach the binary-tree sidecar"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_does_not_trust_raw_lineage_that_misses_exact_head() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let peer = n42_network::PeerId::random();
        let exact_head = B256::repeat_byte(0x63);
        let foreign_parent = B256::repeat_byte(0x99);
        let prepared_hash = B256::repeat_byte(0x64);
        let committed_hash = B256::repeat_byte(0x65);
        let prepared_data = test_block_data_at_number(foreign_parent, prepared_hash, 2, 144);
        let committed_data = test_block_data_at_number(prepared_hash, committed_hash, 3, 145);
        let committed_broadcast: BlockDataBroadcast =
            bincode::deserialize(&committed_data).expect("test broadcast decodes");
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Syncing,
            PayloadStatusEnum::Valid,
        ));
        let el: Arc<dyn ExecutionLayer> = mock.clone();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(el);
        orch.head_block_hash = exact_head;
        orch.execution_validated_head_view = 1;
        orch.committed_block_count = 143;
        orch.sync_in_flight = true;
        orch.sync_started_at = Some(Instant::now());
        orch.sync_request_range = Some((2, 3));
        orch.sync_requested_peers.insert(peer);

        orch.handle_sync_response(
            peer,
            n42_network::BlockSyncResponse {
                blocks: vec![n42_network::SyncBlock {
                    view: 3,
                    block_hash: committed_hash,
                    commit_qc: test_commit_qc(3, committed_hash),
                    payload: committed_broadcast.payload_json,
                    validator_changes: None,
                }],
                peer_committed_view: 3,
                execution_lineage: vec![
                    n42_network::SyncPayload {
                        view: 2,
                        block_hash: prepared_hash,
                        block_data: prepared_data,
                    },
                    n42_network::SyncPayload {
                        view: 3,
                        block_hash: committed_hash,
                        block_data: committed_data,
                    },
                ],
            },
        )
        .await;

        assert_eq!(
            mock.new_payload_hashes(),
            vec![committed_hash],
            "the foreign prepared payload and its cached output are never submitted"
        );
        assert!(mock.fcu_heads().is_empty());
        assert_eq!(orch.head_block_hash, exact_head);
        assert_eq!(orch.execution_validated_head_view, 1);
        assert_eq!(orch.syncing_blocks.len(), 1);
        assert!(
            orch.committed_blocks
                .back()
                .expect("QC metadata remains recoverable")
                .execution_lineage
                .is_empty(),
            "an unproven raw lineage must not enter the sync-serving ring"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unsolicited_sync_response_cannot_cancel_active_request() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let expected_peer = n42_network::PeerId::random();
        let unexpected_peer = n42_network::PeerId::random();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.sync_in_flight = true;
        orch.sync_started_at = Some(Instant::now());
        orch.sync_request_range = Some((10, 20));
        orch.sync_requested_peers.insert(expected_peer);

        orch.handle_sync_response(
            unexpected_peer,
            n42_network::BlockSyncResponse {
                blocks: Vec::new(),
                peer_committed_view: 20,
                execution_lineage: Vec::new(),
            },
        )
        .await;

        assert!(orch.sync_in_flight, "the real request must remain active");
        assert_eq!(orch.sync_request_range, Some((10, 20)));
        assert!(orch.sync_requested_peers.contains(&expected_peer));
    }

    /// T3 (F2): restart recovery seeds the execution floor from a view/hash pair
    /// proven against reth's canonical head. Catch-up must preserve that floor.
    #[tokio::test(flavor = "current_thread")]
    async fn post_restart_catchup_floor_uses_recovered_execution_view() {
        let (engine, output_rx) = make_test_engine();
        let (network, mut cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let peer = n42_network::PeerId::random();
        let waiting = B256::repeat_byte(0x22);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.connected_peers.insert(peer);
        orch.head_block_hash = B256::repeat_byte(0x11);
        orch = orch.with_recovered_execution_validated_head(100);

        let mut recovered = QuorumCertificate::genesis();
        recovered.view = 100;
        orch.last_commit_qc = Some(recovered);
        orch.committed_blocks.push_back(CommittedBlock {
            view: 105,
            block_hash: waiting,
            commit_qc: QuorumCertificate::genesis(),
            payload: Vec::new(),
            payload_len: 0,
            block_data: None,
            validator_changes: None,
            execution_lineage: Vec::new(),
        });

        orch.handle_import_done(waiting, 105, ImportOutcome::Syncing, 0)
            .await;

        let command = tokio::time::timeout(Duration::from_secs(1), cmd_rx.recv())
            .await
            .expect("a catch-up sync command should be sent")
            .expect("network command channel should remain open");
        match command {
            NetworkCommand::RequestSync { request, .. } => {
                assert_eq!(
                    request.from_view, 101,
                    "floor derives from the recovered committed view (100), not 1"
                );
            }
            other => panic!("unexpected network command: {other:?}"),
        }
    }

    /// A joining validator may receive a Decide for a descendant before it has
    /// any ancestor payloads. Its newly learned commit view is not an execution
    /// floor: catch-up must start after genesis so the missing lineage is not
    /// skipped.
    #[tokio::test(flavor = "current_thread")]
    async fn fresh_joiner_catchup_does_not_use_learned_commit_view_as_floor() {
        let (engine, output_rx) = make_test_engine();
        let (network, mut cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let peer = n42_network::PeerId::random();
        let waiting = B256::repeat_byte(0x32);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.connected_peers.insert(peer);
        orch.head_block_hash = B256::repeat_byte(0x31);
        orch.execution_validated_head_view = 0;

        let mut learned = QuorumCertificate::genesis();
        learned.view = 3;
        orch.last_commit_qc = Some(learned);
        orch.committed_blocks.push_back(CommittedBlock {
            view: 3,
            block_hash: waiting,
            commit_qc: QuorumCertificate::genesis(),
            payload: Vec::new(),
            payload_len: 0,
            block_data: None,
            validator_changes: None,
            execution_lineage: Vec::new(),
        });

        orch.handle_import_done(waiting, 3, ImportOutcome::Syncing, 0)
            .await;

        let command = tokio::time::timeout(Duration::from_secs(1), cmd_rx.recv())
            .await
            .expect("a catch-up sync command should be sent")
            .expect("network command channel should remain open");
        match command {
            NetworkCommand::RequestSync { request, .. } => {
                assert_eq!(
                    request.from_view, 1,
                    "a fresh joiner must request ancestors after its execution floor"
                );
            }
            other => panic!("unexpected network command: {other:?}"),
        }
    }

    /// T4 (F3): `Accepted` from `new_payload` means the payload was stored for a
    /// side chain WITHOUT execution. It must not advance the head nor flush the
    /// staged sidecar diff; the block is queued for retry.
    #[tokio::test(flavor = "current_thread")]
    async fn accepted_new_payload_is_not_execution_validity() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let head = B256::repeat_byte(0x11);
        let block = B256::repeat_byte(0x22);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Accepted,
            PayloadStatusEnum::Accepted,
        ));
        let el: Arc<dyn ExecutionLayer> = mock.clone();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(el);
        orch.head_block_hash = head;
        orch.execution_validated_head_view = 0;
        orch.pending_sidecar_diffs
            .insert(3, (block, n42_execution::state_diff::StateDiff::default()));

        let broadcast = BlockDataBroadcast {
            block_hash: block,
            view: 3,
            payload_json: serde_json::to_vec(&test_execution_data(head, block)).unwrap(),
            timestamp: 0,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        let _ = orch.import_and_notify(broadcast).await;

        assert_eq!(
            orch.head_block_hash, head,
            "Accepted (stored, not executed) must not advance the head"
        );
        assert_eq!(orch.execution_validated_head_view, 0);
        assert!(
            mock.fcu_heads().is_empty(),
            "Accepted must not fork-choice-update reth"
        );
        assert!(
            orch.pending_sidecar_diffs.contains_key(&3),
            "the staged sidecar diff must not be flushed for an unexecuted block"
        );
        assert!(
            !orch.syncing_blocks.is_empty(),
            "Accepted is queued for retry, exactly like Syncing"
        );
    }

    /// A `Valid` new-payload response is insufficient when the following FCU
    /// says `Accepted`: reth has executed the payload but has not accepted it as
    /// the requested canonical/finalized head.
    #[tokio::test(flavor = "current_thread")]
    async fn accepted_fcu_does_not_advance_execution_head() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let head = B256::repeat_byte(0x11);
        let block = B256::repeat_byte(0x22);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Accepted,
        ));
        let el: Arc<dyn ExecutionLayer> = mock.clone();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(el);
        orch.head_block_hash = head;
        orch.execution_validated_head_view = 1;

        let _ = orch
            .import_and_notify(BlockDataBroadcast {
                block_hash: block,
                view: 2,
                payload_json: serde_json::to_vec(&test_execution_data(head, block)).unwrap(),
                timestamp: 0,
                execution_output: None,
                leader_ready_unix_ms: 0,
                native_header_rlp: None,
            })
            .await;

        assert_eq!(orch.head_block_hash, head);
        assert_eq!(orch.execution_validated_head_view, 1);
        assert_eq!(mock.fcu_heads(), vec![block]);
        assert_eq!(orch.syncing_blocks.len(), 1, "the FCU is retried later");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_payload_is_cached_and_second_sync_arrival_skips_engine() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x31);
        let bad_hash = B256::repeat_byte(0x32);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Invalid {
                validation_error: "state root mismatch".to_owned(),
            },
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());

        for expected_submission in [false, false] {
            let broadcast = bincode::deserialize(&test_block_data(parent, bad_hash, 1))
                .expect("test broadcast decodes");
            assert_eq!(orch.import_and_notify(broadcast).await, expected_submission);
        }

        assert_eq!(
            mock.new_payload_hashes(),
            vec![bad_hash],
            "the cached second arrival must not reach new_payload"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn declared_hash_poison_is_evicted_and_honest_block_can_follow() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x71);
        let honest_hash = B256::repeat_byte(0x72);
        let mock = Arc::new(MockExecutionLayer::with_new_payload_statuses(
            [
                PayloadStatusEnum::Invalid {
                    validation_error: format!(
                        "block hash mismatch: want {}, got {}",
                        B256::repeat_byte(0x73),
                        honest_hash
                    ),
                },
                PayloadStatusEnum::Valid,
            ],
            PayloadStatusEnum::Valid,
        ));
        let cache = Arc::new(MockExecutionOutputCache::default());
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_exec_output_cache(cache.clone());
        orch.el = Some(mock.clone());
        orch.head_block_hash = parent;

        let forged = BlockDataBroadcast {
            block_hash: honest_hash,
            view: 1,
            // The envelope and payload both declare the honest hash so the
            // pre-submit field check passes, while the payload contents differ
            // from the honest arrival below. Reth is what recomputes the hash.
            payload_json: serde_json::to_vec(&test_execution_data_at_number(
                parent,
                honest_hash,
                999,
            ))
            .unwrap(),
            timestamp: 1,
            // The mock cache deliberately accepts arbitrary bytes: this models
            // a peer-supplied bundle keyed by the honest block's declared hash.
            execution_output: Some(vec![0xFA, 0xCE]),
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        assert!(!orch.import_and_notify(forged).await);
        assert_eq!(cache.evicted(), vec![honest_hash]);
        assert!(!cache.contains(honest_hash));
        assert!(
            !orch.bad_blocks.should_skip(honest_hash, "test"),
            "a recomputed-hash mismatch must not blacklist the declared honest hash"
        );

        let honest = BlockDataBroadcast {
            block_hash: honest_hash,
            view: 1,
            payload_json: serde_json::to_vec(&test_execution_data(parent, honest_hash)).unwrap(),
            timestamp: 1,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        assert!(orch.import_and_notify(honest).await);
        assert_eq!(orch.head_block_hash, honest_hash);
        assert_eq!(mock.new_payload_hashes(), vec![honest_hash, honest_hash]);
    }

    /// HIGH-1: the payload itself can honestly declare `H` while an
    /// unauthenticated peer substitutes only the compact execution output. In
    /// production reth then reports a state-root mismatch. That verdict is
    /// about the injected bytes, not block `H`, so the cache must be evicted
    /// without blacklisting `H`; a later honest compact-free arrival must run.
    #[tokio::test(flavor = "current_thread")]
    async fn refused_peer_output_is_dropped_and_the_block_executed_locally() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x76);
        let hash = B256::repeat_byte(0x77);
        // The verdict with the peer's output is Invalid; local execution says Valid.
        let mock = Arc::new(MockExecutionLayer::with_new_payload_statuses(
            [
                PayloadStatusEnum::Invalid {
                    validation_error: "cached execution output refused".to_owned(),
                },
                PayloadStatusEnum::Valid,
            ],
            PayloadStatusEnum::Valid,
        ));
        let cache = Arc::new(MockExecutionOutputCache::default());
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_exec_output_cache(cache.clone());
        orch.el = Some(mock.clone());
        orch.head_block_hash = parent;

        let data = bincode::serialize(&BlockDataBroadcast {
            block_hash: hash,
            view: 1,
            payload_json: serde_json::to_vec(&test_execution_data(parent, hash)).unwrap(),
            timestamp: 1,
            execution_output: Some(vec![0xBA, 0xD0, 0x00, 0x01]),
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        })
        .unwrap();
        orch.handle_block_data(data).await;
        for _ in 0..400 {
            if mock.new_payload_hashes().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(mock.new_payload_hashes(), vec![hash, hash]);
        assert_eq!(cache.evicted(), vec![hash]);
        assert!(!cache.contains(hash));
        assert!(!orch.bad_blocks.should_skip(hash, "test"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn forged_compact_output_does_not_blacklist_honest_hash() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x74);
        let honest_hash = B256::repeat_byte(0x75);
        let mock = Arc::new(MockExecutionLayer::with_new_payload_statuses(
            [
                PayloadStatusEnum::Invalid {
                    validation_error: "state root mismatch from compact output".to_owned(),
                },
                PayloadStatusEnum::Valid,
            ],
            PayloadStatusEnum::Valid,
        ));
        let cache = Arc::new(MockExecutionOutputCache::default());
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_exec_output_cache(cache.clone());
        orch.el = Some(mock.clone());
        orch.head_block_hash = parent;

        let forged_compact = BlockDataBroadcast {
            block_hash: honest_hash,
            view: 1,
            // This payload is the honest block and passes the envelope hash
            // check. Only its independently carried compact bytes are forged.
            payload_json: serde_json::to_vec(&test_execution_data(parent, honest_hash)).unwrap(),
            timestamp: 1,
            execution_output: Some(vec![0xBA, 0xD0, 0x00, 0x01]),
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        assert!(!orch.import_and_notify(forged_compact).await);
        assert_eq!(cache.evicted(), vec![honest_hash]);
        assert!(!cache.contains(honest_hash));
        assert!(
            !orch.bad_blocks.should_skip(honest_hash, "test"),
            "state-root failure after compact injection must not blacklist H"
        );

        let honest = BlockDataBroadcast {
            block_hash: honest_hash,
            view: 1,
            payload_json: serde_json::to_vec(&test_execution_data(parent, honest_hash)).unwrap(),
            timestamp: 1,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        };
        assert!(orch.import_and_notify(honest).await);
        assert_eq!(orch.head_block_hash, honest_hash);
        assert_eq!(mock.new_payload_hashes(), vec![honest_hash, honest_hash]);
    }

    /// HIGH-1 observer/committed path: Case-B background import must apply the
    /// same no-blacklist rule when it injected peer-provided compact bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_compact_rejection_does_not_blacklist_block_hash() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x76);
        let honest_hash = B256::repeat_byte(0x77);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Invalid {
                validation_error: "state root mismatch from compact output".to_owned(),
            },
            PayloadStatusEnum::Syncing,
        ));
        let cache = Arc::new(MockExecutionOutputCache::default());
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_exec_output_cache(cache.clone());
        orch.el = Some(mock.clone());
        orch.head_block_hash = parent;
        orch.async_finalize_fcu = false;
        orch.pending_block_data.insert(
            honest_hash,
            test_block_data_with_empty_execution(parent, honest_hash, 1).into(),
        );

        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: honest_hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;
        orch.handle_commit_execution_timeout(1, honest_hash);
        let (hash, view, outcome, _) =
            tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv())
                .await
                .expect("background import finishes")
                .expect("channel open");

        assert_eq!(
            (hash, view, outcome),
            (honest_hash, 1, ImportOutcome::Invalid)
        );
        assert_eq!(cache.evicted(), vec![honest_hash]);
        assert!(!cache.contains(honest_hash));
        assert!(
            !orch.bad_blocks.should_skip(honest_hash, "test"),
            "committed compact rejection must not blacklist the block hash"
        );
        assert_eq!(mock.new_payload_hashes(), vec![honest_hash]);
    }

    /// `BlockDataBroadcast` is unsigned and its timestamp sits outside the block
    /// hash. It must not move the floor the next leader build is stamped from,
    /// or one gossip message drags chain time arbitrarily far forward.
    #[tokio::test(flavor = "current_thread")]
    async fn forged_broadcast_timestamp_never_reaches_the_build_floor() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x37);
        let block_hash = B256::repeat_byte(0x38);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());

        let mut broadcast: BlockDataBroadcast =
            bincode::deserialize(&test_block_data(parent, block_hash, 1)).unwrap();
        broadcast.timestamp = u64::MAX;

        // Gossip arrival: nothing has authenticated the envelope yet.
        orch.handle_block_data(bincode::serialize(&broadcast).unwrap())
            .await;
        assert_eq!(orch.last_committed_timestamp, 0);

        // Sync import: only the hash-bound payload timestamp counts, after Valid.
        assert!(orch.import_and_notify(broadcast).await);
        assert_eq!(orch.last_committed_timestamp, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn direct_block_arrival_is_filtered_by_bad_block_cache() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x35);
        let bad_hash = B256::repeat_byte(0x36);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());
        orch.bad_blocks
            .insert_invalid_payload(bad_hash, "known invalid", "test_setup");

        orch.handle_block_data(test_block_data(parent, bad_hash, 1))
            .await;

        assert!(mock.new_payload_hashes().is_empty());
        assert!(
            !orch.pending_block_data.contains_key(&bad_hash),
            "known bad direct/gossip data must be dropped before consensus notification"
        );
    }

    /// An envelope naming an honest block's hash over a payload of another
    /// hash is dropped once its import task has seen the mismatch, so the
    /// real copy is taken instead of being treated as a duplicate.
    #[tokio::test(flavor = "current_thread")]
    async fn forged_block_data_gives_way_to_the_real_copy() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x51);
        let block_hash = B256::repeat_byte(0x52);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());

        // The payload inside is the block of another hash.
        let payload_json =
            serde_json::to_vec(&test_execution_data(parent, B256::repeat_byte(0x53))).unwrap();
        let forged = bincode::serialize(&BlockDataBroadcast {
            block_hash,
            view: u64::MAX,
            payload_json,
            timestamp: 1,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: None,
        })
        .unwrap();
        orch.handle_block_data(forged).await;
        assert!(orch.pending_block_data.contains_key(&block_hash));
        drain_spawned_tasks().await;
        assert!(mock.new_payload_hashes().is_empty());

        orch.handle_block_data(test_block_data(parent, block_hash, 1))
            .await;
        drain_spawned_tasks().await;
        assert_eq!(mock.new_payload_hashes(), vec![block_hash]);
        assert!(orch.pending_block_data.contains_key(&block_hash));
        assert_eq!(
            orch.recent_block_data
                .iter()
                .filter(|entry| entry.block_hash == block_hash)
                .count(),
            1,
            "the forged envelope is gone from the recent ring too"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn syncing_payload_is_never_added_to_bad_block_cache() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x41);
        let block_hash = B256::repeat_byte(0x42);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Syncing,
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());

        for _ in 0..2 {
            let broadcast = bincode::deserialize(&test_block_data(parent, block_hash, 1))
                .expect("test broadcast decodes");
            assert!(orch.import_and_notify(broadcast).await);
        }

        assert_eq!(mock.new_payload_hashes(), vec![block_hash, block_hash]);
        assert!(
            !orch.bad_blocks.should_skip(block_hash, "test"),
            "Syncing is retryable and must not poison the cache"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mismatched_sync_envelope_cannot_poison_declared_hash() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let parent = B256::repeat_byte(0x51);
        let declared_hash = B256::repeat_byte(0x52);
        let payload_hash = B256::repeat_byte(0x53);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Invalid {
                validation_error: "invalid".to_owned(),
            },
            PayloadStatusEnum::Valid,
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock.clone());

        let submitted = orch
            .import_and_notify(BlockDataBroadcast {
                block_hash: declared_hash,
                view: 1,
                payload_json: serde_json::to_vec(&test_execution_data(parent, payload_hash))
                    .unwrap(),
                timestamp: 0,
                execution_output: None,
                leader_ready_unix_ms: 0,
                native_header_rlp: None,
            })
            .await;

        assert!(!submitted);
        assert!(mock.new_payload_hashes().is_empty());
        assert!(
            !orch.bad_blocks.should_skip(declared_hash, "test"),
            "untrusted envelope mismatches must be dropped, not cached"
        );
    }

    /// T4 rescue edge: eager `new_payload=Valid` arriving during a failed FCU
    /// only justifies retrying FCU. If that retry is still `Accepted`, the
    /// committed/build head must remain at the last canonical Valid block.
    #[tokio::test(flavor = "current_thread")]
    async fn accepted_retry_fcu_after_eager_valid_does_not_advance_head() {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let head = B256::repeat_byte(0x11);
        let block = B256::repeat_byte(0x22);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Accepted,
        ));
        let el: Arc<dyn ExecutionLayer> = mock.clone();
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(el);
        orch.head_block_hash = head;
        orch.execution_validated_head_view = 1;
        orch.eager_import_done_tx
            .send((block, 0, head, 2, false, None))
            .await
            .expect("eager completion channel remains open");

        orch.finalize_committed_block(2, block, QuorumCertificate::genesis())
            .await;

        assert_eq!(orch.head_block_hash, head);
        assert_eq!(orch.execution_validated_head_view, 1);
        assert_eq!(
            mock.fcu_heads(),
            vec![block, block],
            "the eager completion triggers exactly one FCU retry"
        );
    }

    /// T1: startup validates the persisted view/hash mapping before calling the
    /// builder. The builder restores only the proven view and never replaces
    /// the canonical head already derived from reth.
    #[test]
    fn with_recovered_execution_validated_head_preserves_reth_hash() {
        let head = B256::repeat_byte(0x60);

        let (engine, output_rx) = make_test_engine();
        let (network, _c, _p) = make_test_network();
        let (_t, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.head_block_hash = head;
        let orch = orch.with_recovered_execution_validated_head(42);
        assert_eq!(orch.execution_validated_head_view, 42);
        assert_eq!(orch.head_block_hash, head);
    }

    /// T5 (F4): the bounded eager-validation set can evict a true confirmation
    /// under speculative churn, but the finalize path drains the eager
    /// completion channel and rescues it — the head still advances. This proves
    /// the recoverability the re-audit relies on to rate the eviction bounded.
    #[tokio::test(flavor = "current_thread")]
    async fn eager_validation_evicted_by_churn_is_rescued_at_finalize() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let previous_head = B256::repeat_byte(0x34);
        let committed_hash = B256::repeat_byte(0xF0);
        // FCU returns Syncing first, forcing the finalize path to drain the
        // eager completion channel — the rescue route for an evicted entry.
        let mock_el = Arc::new(MockExecutionLayer::with_fcu_statuses(
            PayloadStatusEnum::Valid,
            [PayloadStatusEnum::Syncing, PayloadStatusEnum::Valid],
        ));
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
        orch.el = Some(mock_el);
        orch.head_block_hash = previous_head;
        orch.async_finalize_fcu = false;

        // Saturate the bounded eager set (cap 32) with unrelated churn so the
        // committed block's own eager entry is NOT present — the eviction case.
        for i in 0..32u8 {
            orch.eager_execution_validated
                .push_back(B256::repeat_byte(0x80 + i));
        }
        assert!(
            !orch.eager_execution_validated.contains(&committed_hash),
            "the committed block's eager entry has been evicted by churn"
        );

        // Its eager import still completed and is waiting on the channel.
        orch.eager_import_done_tx
            .send((committed_hash, 1, previous_head, 1, false, None))
            .await
            .expect("queue eager completion");

        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: committed_hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;

        assert_eq!(
            orch.head_block_hash, committed_hash,
            "the evicted-but-imported block is rescued and the head advances"
        );
        assert_eq!(orch.execution_validated_head_view, 1);
        let rescued =
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(key, _, _, value)| {
                    (key.key().name() == "n42_eager_import_rescued_total").then_some(value)
                });
        assert_eq!(rescued, Some(DebugValue::Counter(1)));
    }
    /// Block-like bytes for codec tests: runs of repeated values mixed with
    /// noise, so zstd sees both matches and literals.
    fn codec_sample(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let run = (state % 64) as usize + 1;
            let byte = (state >> 32) as u8;
            if state & 1 == 0 {
                out.extend(std::iter::repeat_n(byte, run.min(len - out.len())));
            } else {
                for offset in 0..run.min(len - out.len()) {
                    out.push(
                        byte.wrapping_mul(31)
                            .wrapping_add(offset as u8 ^ (state as u8)),
                    );
                }
            }
        }
        out
    }

    #[test]
    fn pooled_zstd_matches_one_shot() {
        let level = payload_zstd_level();
        for len in [0usize, 1, 100, 4_096, 131_072, 1 << 20, 3 << 20] {
            let payload = codec_sample(len, len as u64);
            let one_shot = zstd::bulk::compress(&payload, level).unwrap();
            // Twice: the second call exercises the reused context.
            for round in 0..2 {
                let pooled = compress_payload(&payload);
                assert_eq!(pooled, one_shot, "len {len} round {round}");
                assert_eq!(
                    decompress_payload(&pooled).unwrap(),
                    payload,
                    "len {len} round {round}"
                );
            }
            assert_eq!(
                zstd_decompress_pooled(&one_shot, MAX_DECOMPRESSED_BLOCK_COMPONENT_SIZE).unwrap(),
                zstd::bulk::decompress(&one_shot, MAX_DECOMPRESSED_BLOCK_COMPONENT_SIZE).unwrap()
            );
        }
        // A different level on the same thread must not leak the previous one.
        let payload = codec_sample(1 << 20, 99);
        assert_eq!(
            zstd_compress_pooled(&payload, 1).unwrap(),
            zstd::bulk::compress(&payload, 1).unwrap()
        );
        assert_eq!(
            zstd_compress_pooled(&payload, level).unwrap(),
            zstd::bulk::compress(&payload, level).unwrap()
        );
    }

    #[test]
    fn corrupt_zstd_frame_is_rejected_without_poisoning_later_decodes() {
        let payload = codec_sample(1 << 20, 212);
        let encoded = compress_payload(&payload);
        let mut corrupt = encoded.clone();
        corrupt.truncate(corrupt.len() / 2);

        assert!(decompress_payload(&corrupt).is_err());
        assert_eq!(decompress_payload(&encoded).unwrap(), payload);
    }

    /// Timing only. `cargo test -p n42-consensus-service zstd_pool_bench --release -- --ignored --nocapture`
    #[test]
    #[ignore = "measurement, not a correctness gate"]
    fn zstd_pool_bench() {
        let level = payload_zstd_level();
        for (label, len) in [
            ("16 KiB", 16usize << 10),
            ("1 MiB", 1usize << 20),
            ("12 MiB", 12usize << 20),
        ] {
            let payload = codec_sample(len, len as u64);
            let iterations: u32 = if len > (4 << 20) {
                10
            } else if len >= (1 << 20) {
                50
            } else {
                2_000
            };
            let compressed = zstd::bulk::compress(&payload, level).unwrap();

            let started = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(zstd::bulk::compress(&payload, level).unwrap());
            }
            let old_compress = started.elapsed() / iterations;
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(zstd_compress_pooled(&payload, level).unwrap());
            }
            let new_compress = started.elapsed() / iterations;

            let started = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(
                    zstd::bulk::decompress(&compressed, MAX_DECOMPRESSED_BLOCK_COMPONENT_SIZE)
                        .unwrap(),
                );
            }
            let old_decompress = started.elapsed() / iterations;
            let started = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(
                    zstd_decompress_pooled(&compressed, MAX_DECOMPRESSED_BLOCK_COMPONENT_SIZE)
                        .unwrap(),
                );
            }
            let new_decompress = started.elapsed() / iterations;
            println!(
                "zstd level {level} {label} ({} -> {} bytes, {iterations} iterations):\n  compress   {old_compress:?} -> {new_compress:?}\n  decompress {old_decompress:?} -> {new_decompress:?}",
                payload.len(),
                compressed.len()
            );
        }
    }

    /// Range catch-up end to end on the orchestrator: a bound block far above
    /// the head starts the range client instead of the reverse walk; the
    /// fetched range executes in order up to the staged block, which the
    /// existing staged path then releases. Every height is imported once.
    async fn range_catchup_orchestrator(
        mode: crate::range_catchup::AnchorMode,
    ) -> (
        ConsensusService,
        MockConsensusNetwork,
        Arc<MockExecutionLayer>,
        n42_network::PeerId,
        Vec<(B256, Vec<u8>)>,
    ) {
        let (engine, output_rx) = make_test_engine();
        let network = MockConsensusNetwork::default();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        let mut orch =
            ConsensusService::new(engine, Arc::new(network.clone()), net_event_rx, output_rx)
                .with_h2_v4_participant(test_h2_identity());
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.range_catchup = crate::range_catchup::RangeCatchup::new(
            crate::range_catchup::RangeCatchupConfig::default(),
            mode,
        );
        let genesis = B256::repeat_byte(0x10);
        orch.head_block_hash = genesis;
        orch.head_block_number = 0;
        let mut chain = Vec::new();
        let mut parent = genesis;
        for number in 1..=50u64 {
            let (hash, rlp) = test_gov5_block_rlp(parent, number, number);
            chain.push((hash, rlp));
            parent = hash;
        }
        let peer = n42_network::PeerId::random();
        orch.note_range_peer_status(peer, 50);
        (orch, network, mock, peer, chain)
    }

    /// A range reply through the decode lane, as the select loop does.
    async fn deliver_range_reply(
        orch: &mut ConsensusService,
        peer: n42_network::PeerId,
        start: u64,
        rlps: Vec<Vec<u8>>,
    ) {
        orch.handle_range_reply(peer, start, n42_network::Gov5RangeOutcome::Blocks(rlps))
            .await;
        let (source, start, reply) = orch.range_decoded.rx.recv().await.expect("decoded reply");
        orch.on_range_reply_decoded(source, start, reply).await;
    }

    /// A Gov5 block carrying `transactions` transfers (fixed test
    /// signatures, which recover to some sender), the last one signed so
    /// that no sender recovers from it when `bad_signature`.
    fn test_gov5_block_rlp_with_signed_txs(
        parent_hash: B256,
        number: u64,
        view: u64,
        transactions: usize,
        bad_signature: bool,
    ) -> (B256, Vec<u8>) {
        let mut extra_data = Vec::with_capacity(12);
        extra_data.extend_from_slice(b"N42H");
        extra_data.extend_from_slice(&view.to_le_bytes());
        let txs: Vec<TxEnvelope> = (0..transactions as u64)
            .map(|nonce| {
                let tx = alloy_consensus::TxEip1559 {
                    chain_id: 1144,
                    nonce: number * 100_000 + nonce,
                    gas_limit: 21_000,
                    max_fee_per_gas: 1_000_000_000,
                    max_priority_fee_per_gas: 1,
                    to: alloy_primitives::TxKind::Call(Address::with_last_byte(7)),
                    value: U256::from(1),
                    ..Default::default()
                };
                let signature = if bad_signature && nonce + 1 == transactions as u64 {
                    alloy_primitives::Signature::new(U256::ZERO, U256::ZERO, false)
                } else {
                    alloy_primitives::Signature::test_signature()
                };
                TxEnvelope::Eip1559(alloy_consensus::Signed::new_unhashed(tx, signature))
            })
            .collect();
        let block = Block::<TxEnvelope> {
            header: Header {
                parent_hash,
                ommers_hash: B256::ZERO,
                transactions_root: calculate_transaction_root(&txs),
                number,
                gas_limit: 2_000_000_000,
                base_fee_per_gas: Some(0),
                extra_data: extra_data.into(),
                ..Default::default()
            },
            body: BlockBody {
                transactions: txs,
                ..Default::default()
            },
        };
        let block_hash = block.header.hash_slow();
        let execution = ExecutionData::from_block_unchecked(block_hash, &block);
        let rlp =
            n42_network::encode_gov5_block_rlp(&execution).expect("test Gov5 block must encode");
        (block_hash, rlp)
    }

    /// An engine that validates one payload at a time for `delay`, in the
    /// order it receives them, and records the calls.
    #[derive(Default)]
    struct TimedEngine {
        delay: Duration,
        busy: tokio::sync::Mutex<()>,
        /// `(hash, status)` answered for every new_payload, in order.
        payloads: Mutex<Vec<B256>>,
        /// The hash answered Invalid (once).
        invalid: Mutex<Option<B256>>,
        fcu_heads: Mutex<Vec<B256>>,
        /// Highest number of new_payload calls under way at once.
        concurrent: std::sync::atomic::AtomicUsize,
        max_concurrent: std::sync::atomic::AtomicUsize,
        /// Recovers every sender as the engine's payload conversion does
        /// (the same converter, cache and counters); a block whose sender
        /// does not recover is Invalid.
        recover: Option<n42_execution::N42EvmConfig>,
        /// With `recover`: recovery runs alongside the delay (the engine
        /// overlaps it with execution) instead of before it.
        recover_overlapped: bool,
        /// Offered to the range import as the layer's sender warm-up.
        warmup: Option<Arc<n42_execution::SenderWarmup>>,
        /// `(cache, transaction hashes per block number - 1, window)`: as
        /// block `n` reaches the engine, counts the cached senders of
        /// blocks `n + window` and above.
        window_probe: Option<(n42_execution::SenderRecoveryCache, Vec<Vec<B256>>, u64)>,
        window_violations: std::sync::atomic::AtomicUsize,
    }

    impl TimedEngine {
        fn probe_window(&self, number: u64) {
            let Some((cache, hashes, window)) = &self.window_probe else {
                return;
            };
            let beyond = hashes
                .iter()
                .enumerate()
                .filter(|(index, _)| *index as u64 + 1 >= number + window)
                .flat_map(|(_, hashes)| hashes)
                .filter(|hash| cache.get(hash).is_some())
                .count();
            self.window_violations
                .fetch_add(beyond, std::sync::atomic::Ordering::SeqCst);
        }

        /// The engine's sender recovery of `payload`: `false` when one
        /// sender does not recover.
        async fn recover_senders(&self, payload: &ExecutionData) -> bool {
            let Some(config) = self.recover.clone() else {
                return true;
            };
            let payload = payload.clone();
            let recovery = tokio::task::spawn_blocking(move || {
                config.recover_payload_transactions(&payload).is_ok()
            });
            if self.recover_overlapped && !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            recovery.await.unwrap_or(false)
        }
    }

    #[async_trait::async_trait]
    impl ExecutionLayer for TimedEngine {
        async fn new_payload(
            &self,
            payload: ExecutionData,
        ) -> Result<PayloadStatus, crate::el::ElError> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.concurrent.fetch_add(1, SeqCst) + 1;
            self.max_concurrent.fetch_max(now, SeqCst);
            let _busy = self.busy.lock().await;
            let hash = payload.payload.block_hash();
            self.payloads.lock().unwrap().push(hash);
            self.probe_window(payload.payload.block_number());
            let recovered = self.recover_senders(&payload).await;
            if !self.delay.is_zero() && !(self.recover.is_some() && self.recover_overlapped) {
                tokio::time::sleep(self.delay).await;
            }
            self.concurrent.fetch_sub(1, SeqCst);
            if !recovered {
                return Ok(PayloadStatus::from_status(PayloadStatusEnum::Invalid {
                    validation_error: "sender recovery failed".into(),
                }));
            }
            let mut invalid = self.invalid.lock().unwrap();
            if *invalid == Some(hash) {
                *invalid = None;
                return Ok(PayloadStatus::from_status(PayloadStatusEnum::Invalid {
                    validation_error: "test".into(),
                }));
            }
            Ok(PayloadStatus::from_status(PayloadStatusEnum::Valid))
        }

        async fn fork_choice_updated(
            &self,
            state: ForkchoiceState,
        ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
            self.fcu_heads.lock().unwrap().push(state.head_block_hash);
            Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
        }

        async fn fork_choice_updated_with_attrs(
            &self,
            _state: ForkchoiceState,
            _attrs: PayloadAttributes,
        ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
            Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
        }

        async fn resolve_payload(
            &self,
            _id: PayloadId,
            _kind: crate::el::ResolveKind,
        ) -> Option<Result<crate::el::BuiltBlock, crate::el::ElError>> {
            None
        }

        fn sender_warmup(&self) -> Option<Arc<n42_execution::SenderWarmup>> {
            self.warmup.clone()
        }
    }

    /// A fresh node (head at genesis) and a chain of `blocks` blocks of
    /// `transactions` transfers each; the top block is staged as the
    /// gossiped block that starts the range client.
    async fn range_pipeline_orchestrator(
        blocks: u64,
        transactions: usize,
        engine: Arc<TimedEngine>,
        depth: usize,
    ) -> (
        ConsensusService,
        MockConsensusNetwork,
        n42_network::PeerId,
        Vec<(B256, Vec<u8>)>,
    ) {
        range_pipeline_orchestrator_with(blocks, transactions, engine, depth, None).await
    }

    /// [`range_pipeline_orchestrator`] with one transaction of block
    /// `bad_at` signed so that no sender recovers from it.
    async fn range_pipeline_orchestrator_with(
        blocks: u64,
        transactions: usize,
        engine: Arc<TimedEngine>,
        depth: usize,
        bad_at: Option<u64>,
    ) -> (
        ConsensusService,
        MockConsensusNetwork,
        n42_network::PeerId,
        Vec<(B256, Vec<u8>)>,
    ) {
        let (consensus, output_rx) = make_test_engine();
        let network = MockConsensusNetwork::default();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(
            consensus,
            Arc::new(network.clone()),
            net_event_rx,
            output_rx,
        )
        .with_h2_v4_participant(test_h2_identity());
        orch.el = Some(engine);
        orch.async_finalize_fcu = false;
        orch.range_pipeline_depth = depth;
        orch.range_catchup = crate::range_catchup::RangeCatchup::new(
            crate::range_catchup::RangeCatchupConfig::default(),
            crate::range_catchup::AnchorMode::Observe,
        );
        let genesis = B256::repeat_byte(0x10);
        orch.head_block_hash = genesis;
        orch.head_block_number = 0;
        let mut chain = Vec::new();
        let mut parent = genesis;
        for number in 1..=blocks {
            let (hash, rlp) = test_gov5_block_rlp_with_signed_txs(
                parent,
                number,
                number,
                transactions,
                bad_at == Some(number),
            );
            chain.push((hash, rlp));
            parent = hash;
        }
        let peer = n42_network::PeerId::random();
        orch.note_range_peer_status(peer, blocks);
        let (top_hash, top_rlp) = chain.last().cloned().expect("a chain");
        orch.remember_h2_v4_block_view(top_hash, blocks);
        // The node holds a verified CommitQC for the top (a Decide that
        // arrived before its block): the whole chain below may become head.
        note_test_commit(&mut orch, blocks, top_hash);
        orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
        assert!(orch.range_catchup.is_active());
        (orch, network, peer, chain)
    }

    /// N1(b): records that the engine committed `block_hash` at `view` under
    /// a verified CommitQC, as a Decide that arrived before its block does.
    fn note_test_commit(orch: &mut ConsensusService, view: u64, block_hash: B256) {
        orch.async_commit_states.insert(
            view,
            AsyncCommitState {
                view,
                block_hash,
                commit_qc: test_commit_qc(view, block_hash),
                stage: AsyncCommitStage::Committed,
                finalize_in_flight: false,
                committed_at: Instant::now(),
            },
        );
    }

    /// Serves every range request from `chain` and drives the client until
    /// the head reaches `target` (or `rounds` run out).
    async fn run_range_catchup(
        orch: &mut ConsensusService,
        network: &MockConsensusNetwork,
        peer: n42_network::PeerId,
        chain: &[(B256, Vec<u8>)],
        target: u64,
        rounds: usize,
    ) {
        let mut served = 0;
        for _ in 0..rounds {
            orch.drive_range_catchup().await;
            let requests = network.range_requests.lock().unwrap().clone();
            for (_, start, count) in requests[served..].iter().copied() {
                let rlps = chain[(start - 1) as usize..(start - 1 + count) as usize]
                    .iter()
                    .map(|(_, rlp)| rlp.clone())
                    .collect();
                deliver_range_reply(orch, peer, start, rlps).await;
            }
            served = requests.len();
            if orch.head_block_number >= target {
                return;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pipelined_range_import_matches_the_serial_import_with_one_fcu_per_batch() {
        let mut outcomes = Vec::new();
        for depth in [0usize, 4] {
            let engine = Arc::new(TimedEngine::default());
            let (mut orch, network, peer, chain) =
                range_pipeline_orchestrator(300, 2, engine.clone(), depth).await;
            run_range_catchup(&mut orch, &network, peer, &chain, 300, 200).await;
            let expected: Vec<B256> = chain.iter().map(|(hash, _)| *hash).collect();
            assert_eq!(orch.head_block_number, 300, "depth {depth}");
            assert_eq!(orch.head_block_hash, expected[299], "depth {depth}");
            assert_eq!(
                *engine.payloads.lock().unwrap(),
                expected,
                "depth {depth}: each height once, in order"
            );
            let fcus = engine.fcu_heads.lock().unwrap().clone();
            assert_eq!(fcus.last(), Some(&expected[299]), "depth {depth}");
            assert_eq!(
                engine
                    .max_concurrent
                    .load(std::sync::atomic::Ordering::SeqCst),
                1,
                "the engine sees one payload at a time"
            );
            outcomes.push((orch.execution_validated_head_view, fcus.len()));
        }
        assert_eq!(
            outcomes[0].0, outcomes[1].0,
            "same execution-validated view"
        );
        assert_eq!(outcomes[0].1, 300, "serial: one update per block");
        assert!(
            outcomes[1].1 <= 300 / 32 + 2,
            "pipelined: one update per batch, got {}",
            outcomes[1].1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_invalid_block_mid_batch_stops_the_batch_without_an_update_past_it() {
        let engine = Arc::new(TimedEngine::default());
        let (mut orch, network, peer, chain) =
            range_pipeline_orchestrator(100, 1, engine.clone(), 4).await;
        // Block 10 of the first batch (1..=32) is refused once.
        *engine.invalid.lock().unwrap() = Some(chain[9].0);
        orch.drive_range_catchup().await;
        let requests = network.range_requests.lock().unwrap().clone();
        for (_, start, count) in requests {
            let rlps = chain[(start - 1) as usize..(start - 1 + count) as usize]
                .iter()
                .map(|(_, rlp)| rlp.clone())
                .collect();
            deliver_range_reply(&mut orch, peer, start, rlps).await;
        }
        let first: Vec<B256> = chain[..10].iter().map(|(hash, _)| *hash).collect();
        assert_eq!(
            *engine.payloads.lock().unwrap(),
            first,
            "nothing after the refused block is submitted"
        );
        assert_eq!(
            *engine.fcu_heads.lock().unwrap(),
            vec![chain[8].0],
            "one update, to the block before the refused one"
        );
        assert_eq!(orch.head_block_number, 9);
        assert_eq!(orch.head_block_hash, chain[8].0);
        assert!(orch.range_catchup.is_active(), "one failure is retried");

        // The retry imports the rest, each remaining height once.
        run_range_catchup(&mut orch, &network, peer, &chain, 100, 200).await;
        assert_eq!(orch.head_block_number, 100);
        let payloads = engine.payloads.lock().unwrap().clone();
        let expected: Vec<B256> = chain[..10]
            .iter()
            .chain(chain[9..].iter())
            .map(|(hash, _)| *hash)
            .collect();
        assert_eq!(payloads, expected, "the refused block again, then the rest");
    }

    /// The transaction hashes of each block of `chain`, by number - 1.
    fn chain_tx_hashes(chain: &[(B256, Vec<u8>)]) -> Vec<Vec<B256>> {
        use alloy_consensus::transaction::TxHashRef as _;
        chain
            .iter()
            .map(|(_, rlp)| {
                n42_network::decode_block_rlp_for(rlp, false)
                    .expect("test block decodes")
                    .transactions
                    .iter()
                    .map(|tx| *tx.tx_hash())
                    .collect()
            })
            .collect()
    }

    /// An engine that recovers every sender through `cache`, with a
    /// warm-up over the same cache.
    fn recovering_engine(
        cache: &n42_execution::SenderRecoveryCache,
        delay: Duration,
        overlapped: bool,
    ) -> TimedEngine {
        TimedEngine {
            delay,
            recover: Some(
                n42_execution::N42EvmConfig::new(n42_chainspec::n42_dev_chainspec())
                    .with_sender_recovery_cache(cache.clone()),
            ),
            recover_overlapped: overlapped,
            warmup: Some(Arc::new(
                n42_execution::SenderWarmup::new(Some(cache.clone()), 2).expect("warm-up pool"),
            )),
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sender_warmup_keeps_the_import_identical_to_the_serial_one() {
        let mut outcomes = Vec::new();
        for (depth, ahead) in [(0usize, 0usize), (4, 0), (4, 16)] {
            let cache = n42_execution::SenderRecoveryCache::new(1 << 12);
            // Slow enough for the warm-up to get ahead of the engine.
            let engine = Arc::new(recovering_engine(&cache, Duration::from_millis(2), false));
            let (mut orch, network, peer, chain) =
                range_pipeline_orchestrator(120, 8, engine.clone(), depth).await;
            orch.range_sender_ahead = ahead;
            run_range_catchup(&mut orch, &network, peer, &chain, 120, 200).await;
            let expected: Vec<B256> = chain.iter().map(|(hash, _)| *hash).collect();
            assert_eq!(orch.head_block_number, 120, "depth {depth} ahead {ahead}");
            assert_eq!(orch.head_block_hash, expected[119]);
            assert_eq!(
                *engine.payloads.lock().unwrap(),
                expected,
                "depth {depth} ahead {ahead}: each height once, in order"
            );
            let (warmed, failed) = orch.catchup_timings.warmed();
            assert_eq!(failed, 0);
            if ahead == 0 {
                assert_eq!(warmed, 0, "no warm-up without a window");
            } else {
                // The engine may get to a batch's first block before the
                // warm-up does; every later one is warmed.
                assert!(warmed >= 120 * 8 / 2, "warmed {warmed}");
            }
            // What the cache holds (it is direct-mapped: a few entries
            // displace each other) is each transaction's own sender.
            let mut held = 0;
            for (_, rlp) in &chain {
                for tx in n42_network::decode_block_rlp_for(rlp, false)
                    .expect("decodes")
                    .transactions
                {
                    use alloy_consensus::transaction::TxHashRef as _;
                    use alloy_consensus::transaction::SignerRecoverable as _;
                    if let Some(sender) = cache.get(tx.tx_hash()) {
                        assert_eq!(Some(sender), tx.recover_signer().ok());
                        held += 1;
                    }
                }
            }
            assert!(held > 120 * 8 / 2, "held {held}");
            outcomes.push((orch.execution_validated_head_view, orch.head_block_hash));
        }
        assert!(outcomes.windows(2).all(|pair| pair[0] == pair[1]), "{outcomes:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_bad_signature_mid_range_is_refused_at_the_same_block_with_the_warmup() {
        use alloy_consensus::transaction::TxHashRef as _;
        for (depth, ahead) in [(0usize, 0usize), (4, 0), (4, 16)] {
            let cache = n42_execution::SenderRecoveryCache::new(1 << 12);
            // Slow enough for the warm-up to get ahead of the engine.
            let engine = Arc::new(recovering_engine(&cache, Duration::from_millis(2), false));
            let (mut orch, network, peer, chain) = range_pipeline_orchestrator_with(
                100,
                4,
                engine.clone(),
                depth,
                Some(10),
            )
            .await;
            orch.range_sender_ahead = ahead;
            let bad = *n42_network::decode_block_rlp_for(&chain[9].1, false)
                .expect("decodes")
                .transactions
                .last()
                .expect("a transaction")
                .tx_hash();
            orch.drive_range_catchup().await;
            let requests = network.range_requests.lock().unwrap().clone();
            for (_, start, count) in requests {
                let rlps = chain[(start - 1) as usize..(start - 1 + count) as usize]
                    .iter()
                    .map(|(_, rlp)| rlp.clone())
                    .collect();
                deliver_range_reply(&mut orch, peer, start, rlps).await;
            }
            let first: Vec<B256> = chain[..10].iter().map(|(hash, _)| *hash).collect();
            assert_eq!(
                *engine.payloads.lock().unwrap(),
                first,
                "depth {depth} ahead {ahead}: refused at block 10, nothing after it submitted"
            );
            assert_eq!(orch.head_block_number, 9, "depth {depth} ahead {ahead}");
            assert_eq!(orch.head_block_hash, chain[8].0);
            assert_eq!(cache.get(&bad), None, "a failed recovery is never cached");
            if ahead > 0 {
                let (warmed, failed) = orch.catchup_timings.warmed();
                assert!(failed >= 1, "the warm-up met the bad signature");
                assert!(warmed > 0);
            }

            // Every retry is refused at the same block.
            run_range_catchup(&mut orch, &network, peer, &chain, 100, 20).await;
            assert_eq!(orch.head_block_number, 9, "depth {depth} ahead {ahead}");
            let payloads = engine.payloads.lock().unwrap().clone();
            assert!(
                payloads.iter().all(|hash| first.contains(hash)),
                "nothing past block 10 reached the engine"
            );
            assert_eq!(cache.get(&bad), None);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_sender_warmup_stays_inside_its_window() {
        let mut violations = Vec::new();
        for ahead in [4usize, 32] {
            let cache = n42_execution::SenderRecoveryCache::new(1 << 12);
            let mut engine = TimedEngine {
                // The warm-up is much faster than the engine: unbounded,
                // it would run to the end of the batch.
                delay: Duration::from_millis(3),
                warmup: Some(Arc::new(
                    n42_execution::SenderWarmup::new(Some(cache.clone()), 2).expect("pool"),
                )),
                ..Default::default()
            };
            let (_, _, _, chain) =
                range_pipeline_orchestrator(96, 4, Arc::new(TimedEngine::default()), 4).await;
            engine.window_probe = Some((cache.clone(), chain_tx_hashes(&chain), 4));
            let engine = Arc::new(engine);
            let (mut orch, network, peer, chain) =
                range_pipeline_orchestrator(96, 4, engine.clone(), 4).await;
            orch.range_sender_ahead = ahead;
            run_range_catchup(&mut orch, &network, peer, &chain, 96, 200).await;
            assert_eq!(orch.head_block_number, 96);
            assert!(orch.catchup_timings.warmed().0 > 0);
            violations.push(
                engine
                    .window_violations
                    .load(std::sync::atomic::Ordering::SeqCst),
            );
        }
        assert_eq!(
            violations[0], 0,
            "window 4: nothing of block n + 4 or above is cached as block n reaches the engine"
        );
        assert!(
            violations[1] > 0,
            "window 32 runs further ahead, so the probe does see it: {violations:?}"
        );
    }

    /// After a start-up rewind below reth's persisted head (#59), the blocks
    /// reth already holds as persisted canonical take no forkchoice update
    /// on either path; the first block above them does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn range_import_skips_the_update_for_reth_persisted_blocks_on_both_paths() {
        for depth in [0usize, 4] {
            let engine = Arc::new(TimedEngine::default());
            let (mut orch, network, peer, chain) =
                range_pipeline_orchestrator(100, 1, engine.clone(), depth).await;
            // Blocks 1..=40: a whole first batch and part of the second.
            let suffix: HashMap<B256, u64> = chain[..40]
                .iter()
                .enumerate()
                .map(|(index, (hash, _))| (*hash, index as u64 + 1))
                .collect();
            orch = orch.with_persisted_canonical_suffix(suffix);
            run_range_catchup(&mut orch, &network, peer, &chain, 100, 200).await;
            assert_eq!(orch.head_block_number, 100, "depth {depth}");
            assert_eq!(orch.head_block_hash, chain[99].0, "depth {depth}");
            let fcus = engine.fcu_heads.lock().unwrap().clone();
            assert!(
                fcus.iter().all(|head| chain[..40].iter().all(|(hash, _)| hash != head)),
                "depth {depth}: no update to a persisted block"
            );
            assert_eq!(fcus.last(), Some(&chain[99].0), "depth {depth}");
            assert!(orch.persisted_canonical_suffix.is_empty(), "depth {depth}");
            let expected: Vec<B256> = chain.iter().map(|(hash, _)| *hash).collect();
            assert_eq!(*engine.payloads.lock().unwrap(), expected, "depth {depth}");
        }
    }

    /// Range catch-up wall time per block on this host: serial, pipelined,
    /// and pipelined with the sender warm-up, with real 1,200-transfer
    /// blocks and an engine that takes a fixed time per payload
    /// (`N42_RANGE_BENCH_ENGINE_MS`, default 17, the S1 `new_payload`
    /// mean). `N42_RANGE_BENCH_RECOVER=serial|overlap` makes the engine
    /// recover every sender through the shared cache as its payload
    /// conversion does, before the fixed time (`serial`) or alongside it
    /// (`overlap`); `off` (default) leaves senders alone.
    /// `N42_RANGE_BENCH_SENDER_AHEAD` (default 16) is the warm-up window.
    /// Prints each run's stage breakdown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "bench"]
    async fn range_catchup_ms_per_block_bench() {
        let env = |name: &str| std::env::var(name).ok();
        let engine_ms: u64 = env("N42_RANGE_BENCH_ENGINE_MS")
            .and_then(|value| value.parse().ok())
            .unwrap_or(17);
        let blocks: u64 = env("N42_RANGE_BENCH_BLOCKS")
            .and_then(|value| value.parse().ok())
            .unwrap_or(300);
        let recover = env("N42_RANGE_BENCH_RECOVER").unwrap_or_else(|| "off".into());
        let ahead: usize = env("N42_RANGE_BENCH_SENDER_AHEAD")
            .and_then(|value| value.parse().ok())
            .unwrap_or(16);
        let threads = n42_execution::SenderWarmup::threads_from_env();
        for (depth, ahead) in [(0usize, 0usize), (4, 0), (4, ahead)] {
            let cache = n42_execution::SenderRecoveryCache::default();
            let delay = Duration::from_millis(engine_ms);
            let mut engine = match recover.as_str() {
                "serial" => recovering_engine(&cache, delay, false),
                "overlap" => recovering_engine(&cache, delay, true),
                _ => TimedEngine {
                    delay,
                    ..Default::default()
                },
            };
            engine.warmup = Some(Arc::new(
                n42_execution::SenderWarmup::new(Some(cache.clone()), threads).expect("pool"),
            ));
            let engine = Arc::new(engine);
            let (mut orch, network, peer, chain) =
                range_pipeline_orchestrator(blocks, 1_200, engine.clone(), depth).await;
            orch.range_sender_ahead = ahead;
            run_range_catchup(&mut orch, &network, peer, &chain, blocks - 1, 1_000).await;
            let (wall, attributed) = orch.catchup_timings.wall_and_attributed_ms();
            let imported = engine.payloads.lock().unwrap().len();
            let stages = range_import::Stage::ALL
                .iter()
                .map(|stage| {
                    format!(
                        "{}={:.2}",
                        stage.as_str(),
                        orch.catchup_timings.total_ms(*stage) / imported as f64
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            let (hits, misses) = orch.catchup_timings.engine_senders();
            let (warmed, warm_failed) = orch.catchup_timings.warmed();
            println!(
                "depth {depth}, ahead {ahead} (threads {threads}), engine {engine_ms} ms, \
                 recover {recover}: {imported} blocks, {:.2} ms/block wall, {:.2} attributed | \
                 per block: {stages} | updates {} | engine senders hit {hits} miss {misses} | \
                 warmed {warmed} failed {warm_failed}",
                wall / imported as f64,
                attributed / imported as f64,
                engine.fcu_heads.lock().unwrap().len()
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn range_catchup_replaces_the_reverse_walk_and_imports_each_height_once() {
        let (mut orch, network, mock, peer, chain) =
            range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
        let (top_hash, top_rlp) = chain[49].clone();
        orch.remember_h2_v4_block_view(top_hash, 50);
        note_test_commit(&mut orch, 50, top_hash);
        orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
        assert!(
            orch.range_catchup.is_active(),
            "a 50-block gap starts the range client"
        );
        assert!(
            orch.h2_v4_fetch_requested_at.is_empty(),
            "the reverse walk does not fetch the parent by hash"
        );

        orch.drive_range_catchup().await;
        let requests = network.range_requests.lock().unwrap().clone();
        assert_eq!(
            requests,
            vec![(peer, 1, 49)],
            "fetch up to below the staged block"
        );

        let rlps = chain[..49].iter().map(|(_, rlp)| rlp.clone()).collect();
        deliver_range_reply(&mut orch, peer, 1, rlps).await;
        for _ in 0..4 {
            orch.drive_range_catchup().await;
        }
        assert_eq!(orch.head_block_number, 50);
        assert_eq!(orch.head_block_hash, top_hash);
        let imported = mock.new_payload_hashes();
        let expected: Vec<B256> = chain.iter().map(|(hash, _)| *hash).collect();
        assert_eq!(imported, expected, "each height once, in order");
        for _ in 0..3 {
            orch.drive_range_catchup().await;
        }
        assert!(
            !orch.range_catchup.is_active(),
            "caught up: the client switches off"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enforce_holds_a_qc_less_range_until_a_commit_anchor_arrives() {
        let (mut orch, network, mock, peer, chain) =
            range_catchup_orchestrator(crate::range_catchup::AnchorMode::Enforce).await;
        let (top_hash, top_rlp) = chain[49].clone();
        orch.remember_h2_v4_block_view(top_hash, 50);
        orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
        orch.drive_range_catchup().await;
        assert_eq!(network.range_requests.lock().unwrap().len(), 1);
        let rlps = chain[..49].iter().map(|(_, rlp)| rlp.clone()).collect();
        deliver_range_reply(&mut orch, peer, 1, rlps).await;
        orch.drive_range_catchup().await;
        assert!(
            mock.new_payload_hashes().is_empty(),
            "a PrepareQC-style binding is not an anchor in enforce mode"
        );
        // A Decide for the staged block anchors the whole fetched range.
        orch.range_catchup.note_strict_anchor(top_hash);
        note_test_commit(&mut orch, 50, top_hash);
        for _ in 0..4 {
            orch.drive_range_catchup().await;
        }
        assert_eq!(orch.head_block_number, 50);
        assert_eq!(mock.new_payload_hashes().len(), 50);
    }

    /// Second review, R1: a stopped client keeps no decoded reply, neither
    /// one already queued nor one whose decode was still running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_client_retains_no_decoded_reply() {
        let (mut orch, _network, _mock, peer, chain) =
            range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
        let (top_hash, top_rlp) = chain[49].clone();
        orch.remember_h2_v4_block_view(top_hash, 50);
        orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
        assert!(orch.range_catchup.is_active());
        let rlps: Vec<Vec<u8>> = chain[..49].iter().map(|(_, rlp)| rlp.clone()).collect();
        // One result already queued, one decode started right before the stop.
        orch.range_decoded.decode(peer, 1, rlps.clone(), false);
        let queued = loop {
            if let Ok(item) = orch.range_decoded.rx.try_recv() {
                break item;
            }
            tokio::task::yield_now().await;
        };
        orch.range_decoded.tx.send(queued).unwrap();
        orch.range_decoded.decode(peer, 1, rlps, false);
        orch.on_range_catchup_stopped(crate::range_catchup::Deactivation::Stalled)
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            orch.range_decoded.rx.try_recv().is_err(),
            "nothing of the stopped round is held"
        );
    }

    /// Review item 5: under a leader tenure consecutive blocks share a
    /// header view. Such a block imports without a forkchoice update, which
    /// the first version counted as a failure (three stopped the client).
    #[tokio::test(flavor = "current_thread")]
    async fn repeated_header_views_import_without_stopping_the_client() {
        let (mut orch, network, mock, peer, _) =
            range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
        let mut chain = Vec::new();
        let mut parent = orch.head_block_hash;
        for number in 1..=50u64 {
            // Tenure of four: views 1,1,1,1,2,2,2,2,...; the staged top
            // block carries a view of its own.
            let view = if number == 50 {
                100
            } else {
                (number - 1) / 4 + 1
            };
            let (hash, rlp) = test_gov5_block_rlp(parent, number, view);
            chain.push((hash, rlp));
            parent = hash;
        }
        let (top_hash, top_rlp) = chain[49].clone();
        orch.remember_h2_v4_block_view(top_hash, 100);
        note_test_commit(&mut orch, 100, top_hash);
        orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
        assert!(orch.range_catchup.is_active());
        orch.drive_range_catchup().await;
        assert_eq!(
            network.range_requests.lock().unwrap().clone(),
            vec![(peer, 1, 49)]
        );
        let rlps = chain[..49].iter().map(|(_, rlp)| rlp.clone()).collect();
        deliver_range_reply(&mut orch, peer, 1, rlps).await;
        for _ in 0..6 {
            orch.drive_range_catchup().await;
        }
        assert_eq!(orch.head_block_number, 50);
        assert_eq!(orch.head_block_hash, top_hash);
        let expected: Vec<B256> = chain.iter().map(|(hash, _)| *hash).collect();
        assert_eq!(
            mock.new_payload_hashes(),
            expected,
            "each height once, in order"
        );
    }

    /// Review item 7: a follower whose background import queue is busy
    /// holds those blocks already; the range client stays idle.
    #[tokio::test(flavor = "current_thread")]
    async fn a_busy_background_import_keeps_the_range_client_idle() {
        let (mut orch, network, _mock, peer, chain) =
            range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
        orch.bg_import_in_flight = true;
        let (top_hash, top_rlp) = chain[49].clone();
        orch.remember_h2_v4_block_view(top_hash, 50);
        orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
        assert!(!orch.range_catchup.is_active());
        assert!(orch.h2_v4_fetch_requested_at.contains_key(&chain[48].0));
        orch.drive_range_catchup().await;
        assert!(network.range_requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_small_gap_keeps_the_reverse_walk_and_the_range_client_idle() {
        let (mut orch, network, _mock, peer, chain) =
            range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
        let (hash, rlp) = chain[9].clone();
        orch.remember_h2_v4_block_view(hash, 10);
        orch.handle_h2_v4_gov5_block(peer, rlp, None).await;
        assert!(!orch.range_catchup.is_active());
        assert!(orch.h2_v4_fetch_requested_at.contains_key(&chain[8].0));
        orch.drive_range_catchup().await;
        assert!(network.range_requests.lock().unwrap().is_empty());
    }

    /// The live mixed run of 2026-11-26 (v3 restarted with an empty datadir,
    /// chain head 59): the servers serve committed blocks only and their
    /// committed heads trail the staged top block by two, so a range stops
    /// two short of it. The client must not hold that tail: it hands it to
    /// the reverse walk (or fetches it once a peer has committed it), and
    /// the node reaches the live head, where it can vote again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_fresh_node_whose_peers_trail_the_target_by_two_reaches_the_live_head() {
        let (mut orch, network, mock, peer, chain) =
            range_catchup_orchestrator(crate::range_catchup::AnchorMode::Enforce).await;
        let others = [n42_network::PeerId::random(), n42_network::PeerId::random()];
        for other in others {
            orch.note_range_peer_status(other, 50);
        }
        // The live path holds block 50 (its Decide authenticated it).
        let (top_hash, top_rlp) = chain[49].clone();
        orch.remember_h2_v4_block_view(top_hash, 50);
        note_test_commit(&mut orch, 50, top_hash);
        orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
        assert!(
            orch.range_catchup.is_active(),
            "a 50-block gap starts the range client"
        );
        orch.drive_range_catchup().await;
        let first: Vec<_> = network.range_requests.lock().unwrap().drain(..).collect();
        assert_eq!(first.len(), 1);
        let (server, start, count) = first[0];
        assert_eq!((start, count), (1, 49));

        // The server's committed head is 48: it serves 1..=48 and stops
        // (END CANONICAL_END). A commit QC the node verified names 48.
        let rlps = chain[..48].iter().map(|(_, rlp)| rlp.clone()).collect();
        deliver_range_reply(&mut orch, server, 1, rlps).await;
        orch.range_catchup.note_strict_anchor(chain[47].0);
        for _ in 0..4 {
            orch.drive_range_catchup().await;
        }
        assert_eq!(orch.head_block_number, 48);

        // Block 49 is not committed on any server yet: each answers with
        // nothing (zero blocks, CANONICAL_END), as gov5 and n42-rs do.
        let mut rounds = 0;
        while orch.range_catchup.is_active() && rounds < 10 {
            rounds += 1;
            let asked: Vec<_> = network.range_requests.lock().unwrap().drain(..).collect();
            for (peer, start, _) in asked {
                assert_eq!(start, 49, "only the missing tail is asked for");
                orch.handle_range_reply(
                    peer,
                    start,
                    n42_network::Gov5RangeOutcome::Unavailable {
                        canonical_end: true,
                        retry_after: None,
                    },
                )
                .await;
            }
            orch.drive_range_catchup().await;
        }
        assert!(
            !orch.range_catchup.is_active(),
            "the client does not hold a two-block tail ({rounds} polls)"
        );
        // Handed to the reverse walk: block 49 is fetched by hash (its hash
        // is block 50's parent).
        assert!(
            orch.h2_v4_fetch_requested_at.contains_key(&chain[48].0),
            "the reverse walk asks for the missing parent"
        );
        let (parent_hash, parent_rlp) = chain[48].clone();
        orch.handle_h2_v4_gov5_block(peer, parent_rlp, Some(parent_hash))
            .await;
        assert_eq!(orch.head_block_number, 50, "at the live head");
        assert_eq!(orch.head_block_hash, top_hash);
        let expected: Vec<B256> = chain.iter().map(|(hash, _)| *hash).collect();
        assert_eq!(
            mock.new_payload_hashes(),
            expected,
            "each height once, in order"
        );
        assert!(orch.h2_v4_catchup_blocks.is_empty());
    }

    /// What the code under test writes to the log.
    mod log_lines;

    /// Profile 1: the V1 header vectors through the real import entry points.
    mod profile1;

    /// AM35: the block journal through the vote path and restart replay.
    mod am35_block_journal;

    /// E7a: the journalled timeout view survives a restart.
    mod e7a_timeout_vote_log;

    /// The native Round-1 vote waits for the eager import's parent.
    mod native_vote_extends_justify;

    use super::rejoin::AM42_MIN_CATCHUP_EPISODE;

    /// AM42: catch-up exit, start entry, leader behind.
    mod am42_rejoin;

    /// AM42 transport: the delivered set, live settings and the sender.
    mod am42_consensus_msg;

    /// AM5: the Profile-1 snapshot check against the genesis set.
    mod p1_fixed_set;

    /// AM43 interim: operator floor or abstain.
    mod am43_vote_floor;

    /// V14-1: the vote floor from signed view reports.
    mod v14_view_report;

    /// TC gap: `/rpc/view_cert/1` server, client triggers and receipt.
    mod view_cert;

    /// Own completions and timers are not held back by a full network lane.
    mod own_events_first;

    /// No CommitVote below the Round-1 watermark after a stale restart.
    mod r2_after_r1_restart;

    /// devlog-283 second review: real engine + real resolver, rebuilt node.
    mod committed_head_engine;

    /// Adopting a verified QC advances the view (CP1 anchor at start, a
    /// fetched commit QC); a peer's Status head starts range catch-up.
    mod qc_adopt;

    /// AM50 (PR #170 second review, LOW-C): a lock unverified at restore
    /// is no range anchor and seeds no ancestry fetch.
    mod am50_restore_marks;

    /// No build, seal or publication where the engine may not propose; the
    /// view is reserved durably before the build.
    mod p1_no_seal_before_propose;

    /// A staged direct successor of the head does not bound range catch-up.
    mod range_short_replies_live_commits;
    mod range_staged_head_successor;

    /// Liveness F1: a sibling staged at the height of a missing parent.
    mod catchup_sibling;

    /// A block this node could not execute because it does not hold a hash
    /// BLOCKHASH asked for: no verdict, no vote, no halt, imported later.
    mod blockhash;

    /// CP1 next-block amendment: block P+1 from the bundle is executed at
    /// start through the catch-up import, then its stored copy is removed.
    mod cp1_next_block;

    /// The first block after a snapshot start gets its Round-1 vote in its
    /// own view, also through the catch-up importer.
    mod first_block_vote;
}

#[cfg(test)]
mod rejected_message_log_tests {
    use super::rejected_message_log_due;

    #[test]
    fn a_rejected_message_is_logged_once_per_interval() {
        assert_eq!(rejected_message_log_due("test_kind"), Some(0));
        assert_eq!(rejected_message_log_due("test_kind"), None);
        assert_eq!(rejected_message_log_due("test_kind"), None);
        assert_eq!(rejected_message_log_due("test_other_kind"), Some(0));
    }
}
