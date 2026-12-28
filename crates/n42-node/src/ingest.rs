//! Binary TCP ingest server for high-speed transaction submission.
//!
//! Accepts EIP-2718 encoded transactions with pre-recovered sender over TCP,
//! avoiding both JSON-RPC overhead and repeated ECDSA sender recovery.
//! Transactions are placed into the pool as pre-validated, using a trusted
//! local benchmark/test harness path.
//!
//! **SECURITY WARNING**: The sender address is trusted without ECDSA verification.
//! This server MUST NOT be exposed on production networks. It is intended only
//! for local benchmarking and controlled testnet environments.
//!
//! Protocol (legacy default + optional extensions):
//!   Client → Server: [u32 LE num_txs] [u16 LE tx_len, tx_bytes, 20-byte sender] × num_txs
//!   Client → Server: [u32::MAX] to wait for fresh credit without sending a full batch
//!   Server → Client (legacy default): [u32 LE accepted_count] [u32 LE pool_pending]
//!   Server → Client (when `N42_INGEST_EXTENDED_ACK=1`): [u32 LE accepted_count]
//!                               [u32 LE pool_pending] [u32 LE consumed_count]
//!   Server → Client (when `N42_INGEST_CREDIT_PROBE=1`): [u32 LE accepted_count]
//!                               [u32 LE pool_pending] [u32 LE consumed_count]
//!                               [u32 LE credit_available]
//!   num_txs = 0 → close connection gracefully.
//!
//! Native frame (0x50 route; `num_txs | NATIVE_FRAME`):
//!   Client → Server: [u32 LE num_txs | 0x4000_0000] [u32 LE tx_len, tx_bytes] × num_txs
//!                    [u8 n (0..=16)] [32-byte gateway key, 64-byte Ed25519 signature] × n
//!   Server → Client: the same ack as a batch.
//!   A native frame carries only 0x50 transactions and no claimed senders. It is
//!   authenticated by [`AdmittedFrame::authenticate`]: when at least
//!   `N42_FRAME_ATTEST_MIN` of the `N42_FRAME_GATEWAYS` keys signed the frame
//!   root, the senders come from the transactions' own public keys without a
//!   signature check; otherwise every signature is batch-verified here. A frame
//!   is admitted whole or not at all, since its root covers all of it. Unlike a
//!   batch, a native frame never trusts the wire for a sender.

use crate::native_pool::N42PooledTransaction;
use crate::now_unix_ms;
use alloy_consensus::{Transaction, transaction::Recovered};
use alloy_primitives::Bytes;
use alloy_primitives::{Address, U256};
use n42_tx_types::{
    AltSigSenderCache, FRAME_ATTESTATION_LEN, FrameAttestation, FrameGateways,
    MAX_FRAME_ATTESTATIONS, N42TxEnvelope,
    admission::{AdmittedFrame, FrameAuthentication, FrameLimits},
};
use reth_transaction_pool::{
    AddedTransactionOutcome, CoinbaseTipOrdering, Pool, PoolResult, PoolTransaction,
    TransactionOrigin, TransactionPool, TransactionValidationOutcome, TransactionValidator,
    ValidPoolTransaction,
    blobstore::BlobStore,
    identifier::{SenderId, TransactionId},
    validate::ValidTransaction,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

const CREDIT_WAIT_SENTINEL: u32 = u32::MAX;
/// Upper bound on the `num_txs` field of a batch header.
///
/// The header is a peer-supplied `u32`, and the batch used to be buffered with
/// `Vec::with_capacity(num_txs)` before a single transaction had been read — so
/// a 4-byte frame claiming `u32::MAX - 1` transactions asked the allocator for
/// hundreds of gigabytes and killed the node. The real client batches 500 at a
/// time, so this ceiling is far above any legitimate sender and only exists to
/// keep a malformed or hostile header from turning into an allocation.
const MAX_INGEST_BATCH_TXS: usize = 65_536;
/// Upper bound on the bytes one batch may buffer before pool admission.
///
/// The count ceiling alone still admits 65,536 transactions of the u16-length
/// maximum (~64 KiB each), letting one connection buffer ~4 GiB into `raw_txs`
/// before the pool sees any of it. The real client's 500-tx batches of typical
/// transfers are well under a megabyte, so 64 MiB is far above any legitimate
/// batch while keeping a hostile stream from becoming a memory bomb.
const MAX_INGEST_BATCH_BYTES: usize = 64 * 1024 * 1024;
/// Framing bytes accompanying each transaction: u16 length + 20-byte sender.
const INGEST_TX_FRAME_OVERHEAD: usize = 22;
const DEFAULT_INGEST_HIGH_WATER: usize = 90_000;
const DEFAULT_INGEST_TARGET_PENDING: usize = 82_000;
const DEFAULT_INGEST_VIRTUAL_BLOCK_CREDIT_MS: u64 = 0;
const DEFAULT_POOL_MAX_TXS: usize = 100_000;

/// Header bit marking a native (0x50, optionally gateway-attested) frame.
///
/// Free because [`MAX_INGEST_BATCH_TXS`] bounds the count far below it; a server
/// that predates it classifies the header as oversized and closes the
/// connection instead of misreading the stream.
const NATIVE_FRAME: u32 = 0x4000_0000;
/// Framing bytes accompanying each native-frame transaction: u32 length.
const NATIVE_TX_FRAME_OVERHEAD: usize = 4;

const _: () = assert!(MAX_INGEST_BATCH_TXS < NATIVE_FRAME as usize);

/// Header bit marking a plain batch this node holds for blocks that refer to
/// it, without pooling it (track B data ahead, `N42_TB_BATCH_AHEAD=1`).
const HOLD_BATCH: u32 = 0x2000_0000;
const _: () = assert!(MAX_INGEST_BATCH_TXS < HOLD_BATCH as usize);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IngestFrameHeader {
    Close,
    CreditProbe,
    Batch(usize),
    Native(usize),
    /// A plain batch to hold (see [`HOLD_BATCH`]).
    HoldBatch(usize),
    Oversized,
}

/// Classify a wire header before it is used for any allocation or accounting.
fn classify_ingest_header(header: u32) -> IngestFrameHeader {
    match header {
        0 => IngestFrameHeader::Close,
        CREDIT_WAIT_SENTINEL => IngestFrameHeader::CreditProbe,
        header if header & NATIVE_FRAME != 0 => match (header & !NATIVE_FRAME) as usize {
            0 => IngestFrameHeader::Oversized,
            count if count > MAX_INGEST_BATCH_TXS => IngestFrameHeader::Oversized,
            count => IngestFrameHeader::Native(count),
        },
        header if header & HOLD_BATCH != 0 => match (header & !HOLD_BATCH) as usize {
            0 => IngestFrameHeader::Oversized,
            count if count > MAX_INGEST_BATCH_TXS => IngestFrameHeader::Oversized,
            count => IngestFrameHeader::HoldBatch(count),
        },
        count if count as usize > MAX_INGEST_BATCH_TXS => IngestFrameHeader::Oversized,
        count => IngestFrameHeader::Batch(count as usize),
    }
}

/// Compute a probe grant without mutating the process-wide lease.
/// Returns (dynamic high-water, dynamic credit limit, granted credit).
fn credit_probe_allowance(
    base_high_water: usize,
    pending: usize,
    pool_limit: usize,
    virtual_available: usize,
) -> (usize, usize, usize) {
    let base_credit = base_high_water.saturating_sub(pending);
    let extra_headroom = pool_limit.saturating_sub(base_high_water);
    let virtual_available = virtual_available.min(extra_headroom);
    let dynamic_high_water = base_high_water.saturating_add(virtual_available);
    if pending >= dynamic_high_water {
        return (dynamic_high_water, dynamic_high_water, 0);
    }

    let virtual_grant = dynamic_high_water
        .saturating_sub(pending)
        .saturating_sub(base_credit);
    let reserved_virtual = virtual_grant.min(virtual_available);
    (
        dynamic_high_water,
        dynamic_high_water,
        base_credit.saturating_add(reserved_virtual),
    )
}

#[derive(Clone, Copy, Default)]
struct VirtualBlockCreditState {
    available_txs: usize,
    until_ms: u64,
}

static VIRTUAL_BLOCK_CREDIT: LazyLock<RwLock<VirtualBlockCreditState>> =
    LazyLock::new(|| RwLock::new(VirtualBlockCreditState::default()));

/// Trait for trusted direct pool submission used by the ingest path.
pub trait DirectPoolIngest: Send + Sync + 'static {
    /// Insert pre-validated transactions directly into the pool.
    /// Skips TransactionValidationTaskExecutor entirely.
    fn add_prevalidated(
        &self,
        txs: Vec<N42PooledTransaction>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>>;

    /// Returns the current number of transactions in the pending sub-pool.
    fn pending_count(&self) -> usize;

    /// The senders' state nonces, for the direct-frames path's nonce book
    /// (`None` when this pool cannot read state).
    fn state_nonces_of(&self, _senders: &[Address]) -> Option<HashMap<Address, u64>> {
        None
    }
}

/// The senders' account nonces in the latest canonical state (a missing
/// account is nonce 0). An error refuses the whole batch: ingest never files
/// a transaction against a guessed nonce.
pub trait StateNonces: Send + Sync + 'static {
    fn state_nonces(&self, senders: &[Address]) -> Result<HashMap<Address, u64>, String>;
}

impl<F> StateNonces for F
where
    F: reth_storage_api::StateProviderFactory + Send + Sync + 'static,
{
    fn state_nonces(&self, senders: &[Address]) -> Result<HashMap<Address, u64>, String> {
        let state = self.latest().map_err(|error| error.to_string())?;
        senders
            .iter()
            .map(|sender| {
                state
                    .account_nonce(sender)
                    .map(|nonce| (*sender, nonce.unwrap_or(0)))
                    .map_err(|error| error.to_string())
            })
            .collect()
    }
}

/// A reth pool that files pre-validated transactions against given state
/// nonces (the ingest path's only way into the pool).
pub trait PrevalidatedPool: Send + Sync + 'static {
    /// Files `txs` with each sender's state nonce from `nonces`.
    ///
    /// Pool wedge fix (12-16): reth decides pending vs queued from the state
    /// nonce. With the real one, a transaction above a hole goes to queued
    /// (where queued limits and lifetime clear it), never to pending; the
    /// old filing (`state_nonce = tx nonce`) put it in pending, where no
    /// block ever re-evaluates a sender it cannot include. A sender missing
    /// from `nonces`, or a nonce below the state nonce, is refused here
    /// (reth's `insert_tx` asserts `state_nonce <= nonce`).
    fn add_prevalidated_with_nonces(
        &self,
        txs: Vec<N42PooledTransaction>,
        nonces: &HashMap<Address, u64>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>>;

    fn pending_count(&self) -> usize;
}

/// The ingest pool: a reth pool plus the state the nonces are read from.
#[derive(Clone)]
pub struct StateNoncePool<P, N> {
    pool: P,
    nonces: Arc<N>,
}

impl<P, N> StateNoncePool<P, N> {
    pub fn new(pool: P, nonces: N) -> Self {
        Self {
            pool,
            nonces: Arc::new(nonces),
        }
    }
}

/// Connections inside `add_prevalidated` right now (perf breakdown).
static ADMITTING: AtomicUsize = AtomicUsize::new(0);

/// Unix seconds of the last "state nonces unreadable" ERROR line.
static NONCE_READ_ERROR_LOGGED_AT: AtomicU64 = AtomicU64::new(0);

impl<P, N> DirectPoolIngest for StateNoncePool<P, N>
where
    P: PrevalidatedPool + Clone,
    N: StateNonces,
{
    fn add_prevalidated(
        &self,
        txs: Vec<N42PooledTransaction>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>> {
        let mut senders: Vec<Address> = txs.iter().map(|tx| tx.sender()).collect();
        senders.sort_unstable();
        senders.dedup();
        // Perf breakdown (TB21): how many connections are admitting at once, the
        // state-nonce read and the pool insert, timed apart.
        let admitting = ADMITTING.fetch_add(1, Ordering::Relaxed) + 1;
        metrics::histogram!("n42_ingest_admitting_connections").record(admitting as f64);
        let nonces_start = Instant::now();
        let nonces = match self.nonces.state_nonces(&senders) {
            Ok(nonces) => nonces,
            Err(error) => {
                metrics::counter!("n42_ingest_state_nonce_errors_total").increment(1);
                let now = now_unix_ms() / 1000;
                let last = NONCE_READ_ERROR_LOGGED_AT.load(Ordering::Relaxed);
                if now >= last.saturating_add(60)
                    && NONCE_READ_ERROR_LOGGED_AT
                        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    error!(
                        target: "n42::ingest",
                        %error,
                        senders = senders.len(),
                        transactions = txs.len(),
                        "state nonces unreadable: the ingest batch is refused (at most one line a minute)"
                    );
                }
                // Refused, never filed against a guessed nonce.
                HashMap::new()
            }
        };
        metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "state_nonces")
            .record(nonces_start.elapsed().as_secs_f64() * 1_000.0);
        let insert_start = Instant::now();
        let results = self.pool.add_prevalidated_with_nonces(txs, &nonces);
        metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "pool_insert")
            .record(insert_start.elapsed().as_secs_f64() * 1_000.0);
        ADMITTING.fetch_sub(1, Ordering::Relaxed);
        results
    }

    fn pending_count(&self) -> usize {
        self.pool.pending_count()
    }

    fn state_nonces_of(&self, senders: &[Address]) -> Option<HashMap<Address, u64>> {
        self.nonces.state_nonces(senders).ok()
    }
}

/// The reth pool's filing.
impl<V, S> PrevalidatedPool for Pool<V, CoinbaseTipOrdering<N42PooledTransaction>, S>
where
    V: TransactionValidator<Transaction = N42PooledTransaction> + 'static,
    S: BlobStore + Clone + 'static,
{
    fn add_prevalidated_with_nonces(
        &self,
        txs: Vec<N42PooledTransaction>,
        nonces: &HashMap<Address, u64>,
    ) -> Vec<PoolResult<AddedTransactionOutcome>> {
        let outcomes = txs.into_iter().map(|tx| {
            // Trusted, but an overflowing up-front cost is invalid on every
            // chain (`n42_execution::upfront_cost`): refused, not pooled.
            if let Err(error) = crate::native_pool::check_upfront_cost(&tx) {
                return TransactionValidationOutcome::Invalid(tx, error);
            }
            // Profile 1: the admission refusals (`crate::p1_admission`) on
            // this path too.
            if let Err(error) = crate::p1_admission::installed().check(&tx) {
                return TransactionValidationOutcome::Invalid(tx, error);
            }
            // The sender's real state nonce: reth files a transaction above
            // a hole as queued, not pending (pool wedge fix, 12-16).
            let nonce = tx.transaction().nonce();
            let Some(&state_nonce) = nonces.get(&tx.sender()) else {
                return TransactionValidationOutcome::Error(
                    *tx.hash(),
                    "ingest: the sender's state nonce could not be read".into(),
                );
            };
            if nonce < state_nonce {
                return TransactionValidationOutcome::Invalid(
                    tx,
                    reth_transaction_pool::error::InvalidPoolTransactionError::Consensus(
                        reth_primitives_traits::transaction::error::InvalidTransactionError::NonceNotConsistent {
                            tx: nonce,
                            state: state_nonce,
                        },
                    ),
                );
            }
            TransactionValidationOutcome::Valid {
                balance: U256::MAX,
                state_nonce,
                bytecode_hash: None,
                transaction: ValidTransaction::Valid(tx),
                propagate: false,
                authorities: None,
            }
        });
        self.inner()
            .add_transactions(TransactionOrigin::External, outcomes)
    }

    fn pending_count(&self) -> usize {
        let queued = if crate::frame_queue::frame_queue_enabled() {
            crate::frame_queue::FrameQueue::global().pending()
        } else {
            0
        };
        self.pool_size().pending + queued
    }
}

/// Global counters for monitoring.
pub struct IngestStats {
    pub received: AtomicU64,
    pub accepted: AtomicU64,
    pub decode_errors: AtomicU64,
    pub pool_errors: AtomicU64,
    pub soft_gated: AtomicU64,
    pub credit_waits: AtomicU64,
    pub credit_wait_ms: AtomicU64,
    pub partial_batches: AtomicU64,
    pub deferred: AtomicU64,
}

impl Default for IngestStats {
    fn default() -> Self {
        Self {
            received: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            pool_errors: AtomicU64::new(0),
            soft_gated: AtomicU64::new(0),
            credit_waits: AtomicU64::new(0),
            credit_wait_ms: AtomicU64::new(0),
            partial_batches: AtomicU64::new(0),
            deferred: AtomicU64::new(0),
        }
    }
}

impl IngestStats {
    pub fn new() -> Self {
        Self::default()
    }
}

fn configured_block_cap() -> Option<usize> {
    std::env::var("N42_MAX_TXS_PER_BLOCK")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|cap| *cap > 0)
}

fn adaptive_pool_limit_txs() -> usize {
    std::env::var("N42_POOL_MAX_TXS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|cap| *cap > 0)
        .unwrap_or_else(|| {
            configured_block_cap()
                .map(|cap| DEFAULT_POOL_MAX_TXS.max(cap.saturating_mul(3)))
                .unwrap_or(DEFAULT_POOL_MAX_TXS)
        })
}

fn ingest_virtual_block_credit_ttl_ms() -> u64 {
    static TTL_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *TTL_MS.get_or_init(|| {
        std::env::var("N42_INGEST_VIRTUAL_BLOCK_CREDIT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_INGEST_VIRTUAL_BLOCK_CREDIT_MS)
    })
}

fn ingest_virtual_block_credit_cap() -> usize {
    static CAP_TXS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP_TXS.get_or_init(|| {
        std::env::var("N42_INGEST_VIRTUAL_BLOCK_CREDIT_TXS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|cap| *cap > 0)
            .unwrap_or_else(|| configured_block_cap().unwrap_or_default())
    })
}

fn reset_expired_virtual_block_credit(state: &mut VirtualBlockCreditState, now_ms: u64) {
    if state.until_ms == 0 || now_ms > state.until_ms {
        state.available_txs = 0;
        state.until_ms = 0;
    }
}

pub(crate) fn note_virtual_block_credit(tx_count: usize, source: &'static str) {
    let ttl_ms = ingest_virtual_block_credit_ttl_ms();
    if ttl_ms == 0 || tx_count == 0 {
        return;
    }

    let credit_txs = tx_count.min(ingest_virtual_block_credit_cap());
    if credit_txs == 0 {
        return;
    }

    let now_ms = now_unix_ms();
    let until_ms = now_ms.saturating_add(ttl_ms);
    if let Ok(mut state) = VIRTUAL_BLOCK_CREDIT.write() {
        reset_expired_virtual_block_credit(&mut state, now_ms);
        state.available_txs = state.available_txs.max(credit_txs);
        state.until_ms = state.until_ms.max(until_ms);
    }
    info!(
        target: "n42::ingest",
        source,
        credit_txs,
        ttl_ms,
        until_ms,
        "virtual block credit armed"
    );
}

fn active_virtual_block_credit(base_high_water: usize) -> usize {
    if ingest_virtual_block_credit_ttl_ms() == 0 {
        return 0;
    }
    let Ok(state) = VIRTUAL_BLOCK_CREDIT.read() else {
        return 0;
    };
    if now_unix_ms() > state.until_ms {
        return 0;
    }

    let pool_limit = adaptive_pool_limit_txs();
    let extra_headroom = pool_limit.saturating_sub(base_high_water);
    let credit_txs = state.available_txs;
    credit_txs.min(extra_headroom)
}

fn effective_high_water(base_high_water: usize, credit_probe_enabled: bool) -> usize {
    if credit_probe_enabled {
        base_high_water.saturating_add(active_virtual_block_credit(base_high_water))
    } else {
        base_high_water
    }
}

fn effective_credit_limit(
    base_high_water: usize,
    target_pending: usize,
    credit_probe_enabled: bool,
) -> usize {
    if credit_probe_enabled {
        effective_high_water(base_high_water, true)
    } else {
        target_pending
    }
}

fn ingest_extended_ack_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("N42_INGEST_EXTENDED_ACK").ok().as_deref(),
            Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("YES")
        )
    })
}

fn reserve_credit_probe_allowance(base_high_water: usize, pending: usize) -> (usize, usize, usize) {
    let base_credit = base_high_water.saturating_sub(pending);
    if ingest_virtual_block_credit_ttl_ms() == 0 {
        return (base_high_water, base_high_water, base_credit);
    }

    let pool_limit = adaptive_pool_limit_txs();
    let extra_headroom = pool_limit.saturating_sub(base_high_water);
    let now_ms = now_unix_ms();
    let Ok(mut state) = VIRTUAL_BLOCK_CREDIT.write() else {
        return (base_high_water, base_high_water, base_credit);
    };
    reset_expired_virtual_block_credit(&mut state, now_ms);

    let virtual_available = state.available_txs.min(extra_headroom);
    let (dynamic_high_water, dynamic_credit_limit, credit) =
        credit_probe_allowance(base_high_water, pending, pool_limit, virtual_available);
    if credit == 0 {
        return (dynamic_high_water, dynamic_credit_limit, 0);
    }
    let reserved_virtual = credit.saturating_sub(base_credit);
    state.available_txs = state.available_txs.saturating_sub(reserved_virtual);
    if state.available_txs == 0 {
        state.until_ms = 0;
    }

    (dynamic_high_water, dynamic_credit_limit, credit)
}

/// Start the binary TCP ingest server.
///
/// `N42_INGEST_BATCH_VERIFY=1` (perf, default off): the batch path recovers
/// every sender from its signature instead of taking the wire's 20 bytes,
/// and drops a transaction whose signature names another sender.
pub fn batch_signatures_verified() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_INGEST_BATCH_VERIFY").is_ok_and(|v| v == "1"))
}

/// X1 (perf, default off): with `N42_SECP_X8=1` the batch-verify path recovers
/// Ethereum senders with rs's batched AVX-512 IFMA kernel (`n42-secp256k1-x8`,
/// EIP-2 rule applied, unhandled lanes on libsecp256k1) instead of one
/// `recover_signer` per transaction. 0x50 senders are unchanged.
pub fn secp_x8_enabled() -> bool {
    n42_secp256k1_x8::knob_enabled()
}

/// The sender of each transaction as `recover_signer` defines it, `None` where
/// it does not recover: Ethereum signatures through the x8 batch kernel, 0x50
/// through its own `recover_signer`.
pub fn recover_signers_x8(txs: &[N42TxEnvelope]) -> Vec<Option<Address>> {
    use alloy_consensus::transaction::SignerRecoverable;
    let mut out = vec![None; txs.len()];
    let mut inputs = Vec::with_capacity(txs.len());
    let mut slots = Vec::with_capacity(txs.len());
    for (i, tx) in txs.iter().enumerate() {
        match tx {
            N42TxEnvelope::Eth(eth) => {
                let sig = eth.signature();
                inputs.push(n42_secp256k1_x8::RecoverInput::new(
                    eth.signature_hash().0,
                    sig.r().to_be_bytes::<32>(),
                    sig.s().to_be_bytes::<32>(),
                    u8::from(sig.v()),
                ));
                slots.push(i);
            }
            N42TxEnvelope::AltSig(_) => out[i] = tx.recover_signer().ok(),
        }
    }
    for (slot, res) in slots
        .into_iter()
        .zip(n42_secp256k1_x8::recover_addresses_eip2(&inputs))
    {
        out[slot] = res.ok();
    }
    out
}

/// Batch transactions whose signature this node recovered at ingest.
pub static BATCH_VERIFIED_TXS: AtomicU64 = AtomicU64::new(0);

/// Reads port from `N42_INGEST_PORT` env var (default: 19900).
/// Legacy fallback: `N42_INJECT_PORT`.
/// Each node in testnet gets port = base + node_index.
///
/// # Exposure
///
/// This listener takes the sender address from the wire and hands the
/// transaction to the pool through [`DirectPoolIngest::add_prevalidated`] — no
/// ECDSA recovery, no pool admission checks. That is the whole point of the
/// port (it exists so a local load generator is not the bottleneck), but it
/// also means anyone who can reach it can submit a transaction spending from
/// **any** account. It therefore binds loopback by default. Set
/// `N42_INGEST_BIND` to an explicit address to widen that, and only on a
/// network you control.
///
/// Native frames ([`NATIVE_FRAME`]) are authenticated for `chain_id` and are
/// accepted only on a chain whose genesis enables 0x50 transactions.
pub async fn run_ingest_server<P>(pool: P, chain_id: u64)
where
    P: DirectPoolIngest + Clone,
{
    if crate::direct_frames::enabled()
        && let Err(error) = crate::direct_frames::check_allowed(
            chain_id,
            crate::direct_frames::Requirements {
                frame_queue: crate::frame_queue::frame_queue_enabled(),
                batch_ahead: crate::batch_ahead::enabled(),
                signatures_verified: batch_signatures_verified(),
                profile: n42_chainspec::profile1::n42_profile().is_some(),
            },
        )
    {
        error!(target: "n42::ingest", %error, "refusing to start");
        std::process::exit(2);
    }
    if let Err(error) = crate::recover_pool::init(chain_id) {
        error!(target: "n42::ingest", %error, "refusing to start");
        std::process::exit(2);
    }
    let native = match NativeIngest::from_env(chain_id) {
        Ok(native) => Arc::new(native),
        Err(error) => {
            error!(target: "n42::ingest", %error, "invalid native frame gateway configuration; ingest server not started");
            return;
        }
    };
    let port: u16 = std::env::var("N42_INGEST_PORT")
        .or_else(|_| std::env::var("N42_INJECT_PORT"))
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(19900);

    // Loopback by default: binding 0.0.0.0 published an unauthenticated,
    // signature-free "spend from any account" endpoint on every interface of
    // every node that had the ingest port enabled.
    let bind_host = std::env::var("N42_INGEST_BIND").unwrap_or_else(|_| "127.0.0.1".to_string());
    if bind_host != "127.0.0.1" && bind_host != "::1" && bind_host != "localhost" {
        warn!(
            target: "n42::ingest",
            bind = %bind_host,
            "ingest server bound off-loopback: it accepts a wire-supplied sender with no \
             signature check, so anyone who can reach this address can spend from any account"
        );
    }

    let listener = match TcpListener::bind((bind_host.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => {
            warn!(target: "n42::ingest", bind = %bind_host, port, error = %e, "failed to bind ingest server");
            return;
        }
    };

    let stats = Arc::new(IngestStats::new());
    let high_water = ingest_high_water();
    let target_pending = ingest_target_pending(high_water);

    info!(
        target: "n42::ingest",
        port,
        high_water,
        target_pending,
        pool_limit_txs = adaptive_pool_limit_txs(),
        block_cap = configured_block_cap(),
        native_frames = native.enabled,
        frame_gateways = native.gateways.as_ref().map_or(0, |g| g.keys().len()),
        frame_attest_min = native.gateways.as_ref().map_or(0, |g| g.min()),
        "binary TCP ingest server listening"
    );

    // Stats reporter
    let stats_clone = stats.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            interval.tick().await;
            let received = stats_clone.received.load(Ordering::Relaxed);
            if received > 0 {
                let (recover_busy_ms, recover_threads) = crate::recover_pool::busy();
                info!(
                    target: "n42::ingest",
                    received,
                    accepted = stats_clone.accepted.load(Ordering::Relaxed),
                    decode_err = stats_clone.decode_errors.load(Ordering::Relaxed),
                    pool_err = stats_clone.pool_errors.load(Ordering::Relaxed),
                    soft_gated = stats_clone.soft_gated.load(Ordering::Relaxed),
                    credit_waits = stats_clone.credit_waits.load(Ordering::Relaxed),
                    credit_wait_ms = stats_clone.credit_wait_ms.load(Ordering::Relaxed),
                    partial_batches = stats_clone.partial_batches.load(Ordering::Relaxed),
                    deferred = stats_clone.deferred.load(Ordering::Relaxed),
                    batch_sig_verified = BATCH_VERIFIED_TXS.load(Ordering::Relaxed),
                    recover_busy_ms,
                    recover_threads,
                    "ingest stats"
                );
                if crate::direct_frames::enabled() {
                    info!(target: "n42::ingest", "N42_TB_DIRECT_FRAMES: {}", crate::direct_frames::totals());
                }
                if frame_timing::enabled() {
                    let [frames, read, spawn_wait, auth, store, wrap, push, admit] =
                        frame_timing::take();
                    let per = |us: u64| us / frames.max(1);
                    info!(
                        target: "n42::ingest",
                        frames,
                        read_us = per(read),
                        spawn_wait_us = per(spawn_wait),
                        auth_us = per(auth),
                        store_us = per(store),
                        wrap_us = per(wrap),
                        push_us = per(push),
                        admit_us = per(admit),
                        "N42_INGEST_TIMING per frame"
                    );
                }
            }
        }
    });

    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                info!(target: "n42::ingest", %addr, "client connected");
                let pool = pool.clone();
                let stats = stats.clone();
                let native = native.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_client(stream, pool, &stats, &native).await {
                        debug!(target: "n42::ingest", %addr, error = %e, "client disconnected");
                    }
                });
            }
            Err(e) => {
                error!(target: "n42::ingest", error = %e, "accept failed");
            }
        }
    }
}

/// Pool high-water mark: reject ingest batches when pending count exceeds this.
/// Prevents pool eviction which causes nonce gaps and permanently stuck txs.
fn ingest_high_water() -> usize {
    static HIGH_WATER: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *HIGH_WATER.get_or_init(|| {
        std::env::var("N42_INGEST_HIGH_WATER")
            .or_else(|_| std::env::var("N42_INJECT_HIGH_WATER"))
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| {
                configured_block_cap()
                    .map(|cap| {
                        let pool_limit = adaptive_pool_limit_txs();
                        let headroom = (cap / 3).max(8_000);
                        DEFAULT_INGEST_HIGH_WATER
                            .max(cap.saturating_mul(8) / 3)
                            .min(pool_limit.saturating_sub(headroom))
                    })
                    .unwrap_or(DEFAULT_INGEST_HIGH_WATER)
            })
    })
}

/// Target pending window for partial-fill credit. Keeps some headroom below the hard gate.
fn ingest_target_pending(high_water: usize) -> usize {
    static TARGET_PENDING: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *TARGET_PENDING.get_or_init(|| {
        let default_target = configured_block_cap()
            .map(|cap| high_water.saturating_sub((cap / 6).max(8_000)))
            .unwrap_or_else(|| high_water.saturating_sub(8_000))
            .max(DEFAULT_INGEST_TARGET_PENDING.min(high_water));
        std::env::var("N42_INGEST_TARGET_PENDING")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default_target)
            .min(high_water)
    })
}

/// Poll interval used by the ingest server while holding a buffered batch
/// until the txpool has reopened enough credit to consume it.
fn ingest_credit_poll_interval() -> Duration {
    static CREDIT_POLL_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Duration::from_millis(
        (*CREDIT_POLL_MS.get_or_init(|| {
            std::env::var("N42_INGEST_CREDIT_POLL_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10)
        }))
        .max(1),
    )
}

fn ingest_credit_probe_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("N42_INGEST_CREDIT_PROBE").ok().as_deref(),
            Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("YES")
        )
    })
}

fn credit_available(target_pending: usize, pending: usize) -> usize {
    target_pending.saturating_sub(pending)
}

/// Adds to a phase of `n42_ingest_batch_duration_ms`.
pub(crate) fn record_phase(phase: &'static str, took: std::time::Duration) {
    metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => phase)
        .record(took.as_secs_f64() * 1_000.0);
}

async fn write_ack(
    stream: &mut TcpStream,
    accepted: usize,
    pool_pending: usize,
    consumed: usize,
    credit_available: usize,
    extended_ack_enabled: bool,
    credit_probe_enabled: bool,
) -> eyre::Result<()> {
    if credit_probe_enabled {
        let mut ack = [0u8; 16];
        ack[0..4].copy_from_slice(&(accepted.min(u32::MAX as usize) as u32).to_le_bytes());
        ack[4..8].copy_from_slice(&(pool_pending.min(u32::MAX as usize) as u32).to_le_bytes());
        ack[8..12].copy_from_slice(&(consumed.min(u32::MAX as usize) as u32).to_le_bytes());
        ack[12..16]
            .copy_from_slice(&(credit_available.min(u32::MAX as usize) as u32).to_le_bytes());
        stream.write_all(&ack).await?;
    } else if extended_ack_enabled {
        let mut ack = [0u8; 12];
        ack[0..4].copy_from_slice(&(accepted.min(u32::MAX as usize) as u32).to_le_bytes());
        ack[4..8].copy_from_slice(&(pool_pending.min(u32::MAX as usize) as u32).to_le_bytes());
        ack[8..12].copy_from_slice(&(consumed.min(u32::MAX as usize) as u32).to_le_bytes());
        stream.write_all(&ack).await?;
    } else {
        let mut ack = [0u8; 8];
        ack[0..4].copy_from_slice(&(accepted.min(u32::MAX as usize) as u32).to_le_bytes());
        ack[4..8].copy_from_slice(&(pool_pending.min(u32::MAX as usize) as u32).to_le_bytes());
        stream.write_all(&ack).await?;
    }
    Ok(())
}

async fn wait_for_credit_probe<P>(
    pool: &P,
    stats: &Arc<IngestStats>,
    base_high_water: usize,
    target_pending: usize,
    hard_gate_logged: &mut bool,
    soft_gate_logged: &mut bool,
) -> (usize, usize)
where
    P: DirectPoolIngest,
{
    let poll_interval = ingest_credit_poll_interval();
    let wait_start = Instant::now();
    let mut pending = pool.pending_count();
    let mut waited_for_credit = false;

    loop {
        let dynamic_high_water = effective_high_water(base_high_water, true);

        if pending >= dynamic_high_water {
            if !*hard_gate_logged {
                info!(
                    target: "n42::ingest",
                    pending,
                    high_water = dynamic_high_water,
                    base_high_water,
                    virtual_headroom = dynamic_high_water.saturating_sub(base_high_water),
                    "pool gate: waiting on credit probe until pending falls below high water"
                );
                *hard_gate_logged = true;
            }
        } else {
            *hard_gate_logged = false;
            let (dynamic_high_water, dynamic_credit_limit, credit) =
                reserve_credit_probe_allowance(base_high_water, pending);
            if credit > 0 {
                if waited_for_credit {
                    let waited_ms = wait_start.elapsed().as_millis() as u64;
                    stats.credit_waits.fetch_add(1, Ordering::Relaxed);
                    stats.credit_wait_ms.fetch_add(waited_ms, Ordering::Relaxed);
                    info!(
                        target: "n42::ingest",
                        pending_before = pending,
                        credit_available = credit,
                        credit_limit = dynamic_credit_limit,
                        high_water = dynamic_high_water,
                        base_high_water,
                        virtual_headroom = dynamic_high_water.saturating_sub(base_high_water),
                        waited_ms,
                        "pool credit reopened: replying to credit probe"
                    );
                }
                *soft_gate_logged = false;
                return (pending, credit);
            }

            if !*soft_gate_logged {
                info!(
                    target: "n42::ingest",
                    pending,
                    target_pending,
                    base_high_water,
                    virtual_headroom = dynamic_high_water.saturating_sub(base_high_water),
                    "pool target reached: waiting on credit probe"
                );
                *soft_gate_logged = true;
            }
        }

        if !waited_for_credit {
            stats.soft_gated.fetch_add(1, Ordering::Relaxed);
            waited_for_credit = true;
        }

        tokio::time::sleep(poll_interval).await;
        pending = pool.pending_count();
    }
}

async fn handle_client<P>(
    mut stream: TcpStream,
    pool: P,
    stats: &Arc<IngestStats>,
    native: &Arc<NativeIngest>,
) -> eyre::Result<()>
where
    P: DirectPoolIngest,
{
    // Set TCP_NODELAY for low latency
    stream.set_nodelay(true)?;
    let peer = stream
        .peer_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_default();

    // Reuse one contiguous batch buffer and transaction offsets per connection.
    // A credit-gated batch still has to be drained to preserve wire framing.
    let mut batch_data = Vec::new();
    let mut raw_txs = Vec::new();
    let base_high_water = ingest_high_water();
    let target_pending = ingest_target_pending(base_high_water);
    let credit_probe_enabled = ingest_credit_probe_enabled();
    let extended_ack_enabled = credit_probe_enabled || ingest_extended_ack_enabled();
    let mut hard_gate_logged = false;
    let mut soft_gate_logged = false;
    let mut leased_credit_remaining = 0usize;
    // Perf breakdown (TB21): per-connection sums in microseconds, logged at close.
    let mut conn_batches = 0u64;
    let (mut conn_wait_us, mut conn_work_us, mut conn_ack_us) = (0u64, 0u64, 0u64);

    loop {
        // Read batch header: u32 LE num_txs
        let mut header = [0u8; 4];
        let wait_start = Instant::now();
        if stream.read_exact(&mut header).await.is_err() {
            break; // Connection closed
        }
        let header_wait = wait_start.elapsed();
        metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "header_wait")
            .record(header_wait.as_secs_f64() * 1_000.0);
        conn_wait_us += header_wait.as_micros() as u64;
        let work_start = Instant::now();
        let header_value = u32::from_le_bytes(header);
        let frame_header = classify_ingest_header(header_value);
        if frame_header == IngestFrameHeader::Close {
            break; // Graceful close
        }
        if frame_header == IngestFrameHeader::CreditProbe {
            if !credit_probe_enabled {
                let pending = pool.pending_count();
                warn!(
                    target: "n42::ingest",
                    pending,
                    "received credit probe sentinel while credit probe mode is disabled"
                );
                write_ack(&mut stream, 0, pending, 0, 0, extended_ack_enabled, false).await?;
                continue;
            }
            let (pending, credit) = wait_for_credit_probe(
                &pool,
                stats,
                base_high_water,
                target_pending,
                &mut hard_gate_logged,
                &mut soft_gate_logged,
            )
            .await;
            leased_credit_remaining = credit;
            write_ack(
                &mut stream,
                0,
                pending,
                0,
                credit,
                extended_ack_enabled,
                credit_probe_enabled,
            )
            .await?;
            continue;
        }
        if let IngestFrameHeader::Native(num_txs) = frame_header {
            stats.received.fetch_add(num_txs as u64, Ordering::Relaxed);
            let read_start = Instant::now();
            let Some(frame) = read_native_frame(&mut stream, num_txs).await? else {
                return Ok(());
            };
            if frame_timing::enabled() {
                frame_timing::add(&frame_timing::READ_US, read_start);
                frame_timing::FRAMES.fetch_add(1, Ordering::Relaxed);
            }
            let pending_before = pool.pending_count();
            let dynamic_high_water = effective_high_water(base_high_water, credit_probe_enabled);
            // A frame's root covers all of it, so it is admitted whole or deferred whole.
            let room = if credit_probe_enabled {
                leased_credit_remaining >= num_txs
            } else {
                pending_before < dynamic_high_water
            };
            if !room {
                metrics::counter!("n42_ingest_batches_total", "outcome" => "native_gate")
                    .increment(1);
                stats.deferred.fetch_add(num_txs as u64, Ordering::Relaxed);
                // A block that refers to its frames can be built by a leader
                // whose queue had room for this one. Keep the frame for that
                // block even though it is not queued here: a node that cannot
                // put the block together stops importing, its queue never
                // drains, and the gate never opens again.
                // The extended ack reports a frame now held as consumed
                // (with none accepted): sending it again would only hold it
                // again until this node's queue has room.
                let held = if crate::frame_queue::frame_queue_enabled()
                    && n42_tx_types::frame_ref_blocks_enabled()
                {
                    admit_native_frame(&pool, stats, native, frame, true).await
                } else {
                    0
                };
                write_ack(
                    &mut stream,
                    0,
                    pending_before,
                    held,
                    leased_credit_remaining,
                    extended_ack_enabled,
                    credit_probe_enabled,
                )
                .await?;
                continue;
            }
            let accepted = admit_native_frame(&pool, stats, native, frame, false).await;
            if credit_probe_enabled {
                leased_credit_remaining = leased_credit_remaining.saturating_sub(num_txs);
            }
            write_ack(
                &mut stream,
                accepted,
                pool.pending_count(),
                num_txs,
                leased_credit_remaining,
                extended_ack_enabled,
                credit_probe_enabled,
            )
            .await?;
            continue;
        }
        let (num_txs, hold) = match frame_header {
            IngestFrameHeader::Batch(num_txs) => (num_txs, false),
            IngestFrameHeader::HoldBatch(num_txs) if crate::batch_ahead::enabled() => {
                (num_txs, true)
            }
            _ => (0, false),
        };
        if num_txs == 0 {
            warn!(
                target: "n42::ingest",
                num_txs = header_value,
                max = MAX_INGEST_BATCH_TXS,
                "batch header claims more transactions than allowed; dropping connection"
            );
            break;
        };

        stats.received.fetch_add(num_txs as u64, Ordering::Relaxed);

        // Read the batch into memory first. This lets the sender use credit probes
        // without requiring a second decode pass when only a prefix is admissible.
        let read_start = Instant::now();
        raw_txs.clear();
        raw_txs.reserve(num_txs);
        batch_data.clear();
        let mut batch_bytes = 0usize;

        for _ in 0..num_txs {
            // Read tx length: u16 LE
            let mut len_buf = [0u8; 2];
            stream.read_exact(&mut len_buf).await?;
            let tx_len = u16::from_le_bytes(len_buf) as usize;

            // Byte ceiling, checked before this transaction is buffered: the
            // count ceiling above cannot stop 65k × 64 KiB of real bytes.
            batch_bytes += tx_len + INGEST_TX_FRAME_OVERHEAD;
            if batch_bytes > MAX_INGEST_BATCH_BYTES {
                warn!(
                    target: "n42::ingest",
                    batch_bytes,
                    max = MAX_INGEST_BATCH_BYTES,
                    buffered_txs = raw_txs.len(),
                    "batch exceeds byte ceiling; dropping connection"
                );
                return Ok(());
            }

            // Read directly into the batch arena; no per-transaction allocation
            // or copy from a temporary socket buffer. The byte cap above also
            // bounds the reusable arena for this connection.
            let start = batch_data.len();
            let end = start + tx_len;
            batch_data.resize(end, 0);
            stream.read_exact(&mut batch_data[start..end]).await?;

            // Read pre-recovered sender address (20 bytes)
            let mut sender_buf = [0u8; 20];
            stream.read_exact(&mut sender_buf).await?;
            let sender = Address::from(sender_buf);
            raw_txs.push((start..end, sender));
        }

        metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "socket_read")
            .record(read_start.elapsed().as_secs_f64() * 1_000.0);
        metrics::histogram!("n42_ingest_batch_bytes").record(batch_bytes as f64);
        metrics::histogram!("n42_ingest_batch_transactions").record(num_txs as f64);

        if hold {
            // Track B data ahead: recovered and kept, never pooled.
            let held = tokio::task::block_in_place(|| {
                crate::batch_ahead::hold_batch(&batch_data, &raw_txs, &peer)
            });
            write_ack(
                &mut stream,
                held,
                pool.pending_count(),
                num_txs,
                leased_credit_remaining,
                extended_ack_enabled,
                credit_probe_enabled,
            )
            .await?;
            continue;
        }

        let pending_before = pool.pending_count();
        metrics::histogram!("n42_ingest_pending_at_admission").record(pending_before as f64);
        let dynamic_high_water = effective_high_water(base_high_water, credit_probe_enabled);
        let dynamic_credit_limit =
            effective_credit_limit(base_high_water, target_pending, credit_probe_enabled);
        let take_limit = if credit_probe_enabled {
            leased_credit_remaining.min(num_txs)
        } else if !extended_ack_enabled {
            num_txs
        } else if pending_before >= dynamic_high_water {
            0
        } else {
            credit_available(dynamic_credit_limit, pending_before).min(num_txs)
        };

        if pending_before >= dynamic_high_water
            && (!credit_probe_enabled || leased_credit_remaining == 0)
        {
            metrics::counter!("n42_ingest_batches_total", "outcome" => "hard_gate").increment(1);
            if !hard_gate_logged {
                info!(
                    target: "n42::ingest",
                    pending = pending_before,
                    high_water = dynamic_high_water,
                    base_high_water,
                    virtual_headroom = dynamic_high_water.saturating_sub(base_high_water),
                    num_txs,
                    "pool gate: rejecting ingest batch (pool near limit)"
                );
                hard_gate_logged = true;
            }
            write_ack(
                &mut stream,
                0,
                pending_before,
                0,
                0,
                extended_ack_enabled,
                credit_probe_enabled,
            )
            .await?;
            continue;
        }
        hard_gate_logged = false;

        if extended_ack_enabled && take_limit == 0 {
            metrics::counter!("n42_ingest_batches_total", "outcome" => "soft_gate").increment(1);
            stats.soft_gated.fetch_add(1, Ordering::Relaxed);
            if !soft_gate_logged {
                info!(
                    target: "n42::ingest",
                    pending = pending_before,
                    target_pending = dynamic_credit_limit,
                    base_high_water,
                    virtual_headroom = dynamic_high_water.saturating_sub(base_high_water),
                    num_txs,
                    "pool target reached: sender should wait on credit probe"
                );
                soft_gate_logged = true;
            }
            write_ack(
                &mut stream,
                0,
                pending_before,
                0,
                0,
                extended_ack_enabled,
                credit_probe_enabled,
            )
            .await?;
            continue;
        }
        soft_gate_logged = false;

        // Decode only the prefix that the current credit window can consume.
        let decode_start = Instant::now();
        let mut pooled_txs = Vec::with_capacity(take_limit);
        let mut batch_decode_errors = 0u64;
        if batch_signatures_verified() {
            // Perf switch (coordinator 12-15, comparable secp256k1 leg): recover
            // every sender from its signature, in parallel, and drop a
            // transaction whose wire sender differs. Nothing is taken from the
            // wire's word.
            use alloy_consensus::transaction::SignerRecoverable;
            use rayon::prelude::*;
            let verify_start = Instant::now();
            let x8 = secp_x8_enabled();
            let decoded: Vec<Option<N42PooledTransaction>> = tokio::task::block_in_place(|| {
                crate::recover_pool::run(|| {
                    if x8 {
                        return raw_txs[..take_limit.min(raw_txs.len())]
                            .par_chunks(n42_secp256k1_x8::KERNEL_BATCH)
                            .flat_map_iter(|chunk| {
                                crate::recover_pool::timed(|| {
                                    let txs: Vec<Option<N42TxEnvelope>> = chunk
                                        .iter()
                                        .map(|(range, _)| {
                                            alloy_eips::eip2718::Decodable2718::decode_2718(
                                                &mut &batch_data[range.clone()][..],
                                            )
                                            .ok()
                                        })
                                        .collect();
                                    let ok: Vec<N42TxEnvelope> =
                                        txs.iter().flatten().cloned().collect();
                                    let mut signers = recover_signers_x8(&ok).into_iter();
                                    chunk
                                        .iter()
                                        .zip(txs)
                                        .map(|((_, sender), tx)| {
                                            let tx = tx?;
                                            let signer = signers.next().flatten()?;
                                            if signer != *sender {
                                                return None;
                                            }
                                            N42PooledTransaction::try_from_consensus(
                                                Recovered::new_unchecked(tx, signer),
                                            )
                                            .ok()
                                        })
                                        .collect::<Vec<_>>()
                                })
                            })
                            .collect();
                    }
                    raw_txs[..take_limit.min(raw_txs.len())]
                        .par_iter()
                        .map(|(range, sender)| {
                            let tx: N42TxEnvelope =
                                alloy_eips::eip2718::Decodable2718::decode_2718(
                                    &mut &batch_data[range.clone()][..],
                                )
                                .ok()?;
                            let signer = tx.recover_signer().ok()?;
                            if signer != *sender {
                                return None;
                            }
                            N42PooledTransaction::try_from_consensus(Recovered::new_unchecked(
                                tx, signer,
                            ))
                            .ok()
                        })
                        .collect()
                })
            });
            // Track B data ahead: a whole batch whose every sender this node
            // recovered is kept as a frame, for blocks that refer to it.
            if crate::batch_ahead::enabled()
                && !crate::direct_frames::enabled()
                && take_limit == raw_txs.len()
                && decoded.iter().all(Option::is_some)
            {
                crate::batch_ahead::keep_admitted(&batch_data, &raw_txs, &decoded);
            }
            for tx in decoded {
                match tx {
                    Some(tx) => pooled_txs.push(tx),
                    None => batch_decode_errors += 1,
                }
            }
            metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "batch_verify")
                .record(verify_start.elapsed().as_secs_f64() * 1_000.0);
            BATCH_VERIFIED_TXS.fetch_add(take_limit as u64, Ordering::Relaxed);
        }
        for (range, sender) in raw_txs.iter().take(if batch_signatures_verified() {
            0
        } else {
            take_limit
        }) {
            let tx_bytes = &batch_data[range.clone()];
            let tx: N42TxEnvelope =
                match alloy_eips::eip2718::Decodable2718::decode_2718(&mut &tx_bytes[..]) {
                    Ok(tx) => tx,
                    Err(_) => {
                        batch_decode_errors += 1;
                        continue;
                    }
                };

            let recovered = Recovered::new_unchecked(tx, *sender);
            match N42PooledTransaction::try_from_consensus(recovered) {
                Ok(pooled) => pooled_txs.push(pooled),
                Err(_) => batch_decode_errors += 1,
            }
        }

        if batch_decode_errors > 0 {
            stats
                .decode_errors
                .fetch_add(batch_decode_errors, Ordering::Relaxed);
        }

        metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "decode")
            .record(decode_start.elapsed().as_secs_f64() * 1_000.0);

        // Track B "direct frames" (perf): the whole batch is checked, kept as a
        // frame and queued for the builder, never pooled; any failure refuses
        // the whole batch (ack 0) and the client sends it again later.
        if crate::direct_frames::enabled() {
            use crate::direct_frames as direct;
            let start = Instant::now();
            let mut accepted = 0usize;
            let whole = batch_decode_errors == 0 && pooled_txs.len() == num_txs;
            if !whole
                || raw_txs
                    .iter()
                    .any(|(range, _)| range.len() > direct::max_tx_bytes())
            {
                direct::REFUSED_OTHER.fetch_add(1, Ordering::Relaxed);
            } else if crate::frame_queue::FrameQueue::global().pending() + num_txs
                > direct::max_queued_txs()
            {
                direct::REFUSED_FULL.fetch_add(1, Ordering::Relaxed);
            } else {
                let pairs: Vec<(Address, u64)> = pooled_txs
                    .iter()
                    .map(|tx| (tx.sender(), tx.nonce()))
                    .collect();
                let nonce_start = Instant::now();
                let in_order =
                    direct::check_and_advance(&pairs, |senders| pool.state_nonces_of(senders));
                record_phase("nonce", nonce_start.elapsed());
                if !in_order {
                    direct::REFUSED_NONCE.fetch_add(1, Ordering::Relaxed);
                } else {
                    let (hashes, senders): (Vec<_>, Vec<_>) = pooled_txs
                        .iter()
                        .map(|tx| (*tx.hash(), tx.sender()))
                        .unzip();
                    let root = n42_tx_types::frame_root(&hashes);
                    let transactions = raw_txs
                        .iter()
                        .map(|(range, _)| Bytes::copy_from_slice(&batch_data[range.clone()]))
                        .collect();
                    let located = n42_tx_types::FrameStore::global().insert_located(
                        root,
                        transactions,
                        hashes,
                        senders,
                    );
                    if let Some(located) = located {
                        record_phase("store_wait", located.waited);
                        record_phase("store_hold", located.held);
                        let located = push_located_enabled().then_some(located);
                        let push_start = Instant::now();
                        accepted = direct::queue(root, pooled_txs, located);
                        record_phase("push", push_start.elapsed());
                    } else {
                        // The book has advanced past a batch that is not queued:
                        // later batches of these senders will be refused.
                        direct::REFUSED_OTHER.fetch_add(1, Ordering::Relaxed);
                        warn!(target: "n42::ingest", %peer, "N42_TB_DIRECT_FRAMES: duplicate frame after the nonce check");
                    }
                }
            }
            metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "direct_queue")
                .record(start.elapsed().as_secs_f64() * 1_000.0);
            stats.accepted.fetch_add(accepted as u64, Ordering::Relaxed);
            let consumed = if accepted > 0 { num_txs } else { 0 };
            if consumed < num_txs {
                stats
                    .deferred
                    .fetch_add((num_txs - consumed) as u64, Ordering::Relaxed);
            }
            let ack_start = Instant::now();
            conn_work_us += work_start.elapsed().as_micros() as u64;
            write_ack(
                &mut stream,
                accepted,
                pool.pending_count(),
                consumed,
                leased_credit_remaining,
                extended_ack_enabled,
                credit_probe_enabled,
            )
            .await?;
            conn_ack_us += ack_start.elapsed().as_micros() as u64;
            conn_batches += 1;
            continue;
        }

        // Trusted direct pool submission path.
        let admission_start = Instant::now();
        let batch_size = pooled_txs.len();
        let results = pool.add_prevalidated(pooled_txs);
        metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "pool_admission")
            .record(admission_start.elapsed().as_secs_f64() * 1_000.0);
        metrics::counter!("n42_ingest_batches_total", "outcome" => "submitted").increment(1);
        let accepted = results.iter().filter(|r| r.is_ok()).count();
        let pool_errors = batch_size - accepted;
        let consumed = take_limit;
        metrics::counter!("n42_ingest_transactions_total", "outcome" => "accepted")
            .increment(accepted as u64);
        metrics::counter!("n42_ingest_transactions_total", "outcome" => "decode_error")
            .increment(batch_decode_errors);
        metrics::counter!("n42_ingest_transactions_total", "outcome" => "pool_error")
            .increment(pool_errors as u64);
        metrics::counter!("n42_ingest_transactions_total", "outcome" => "deferred")
            .increment((num_txs - consumed) as u64);

        stats.accepted.fetch_add(accepted as u64, Ordering::Relaxed);
        if pool_errors > 0 {
            stats
                .pool_errors
                .fetch_add(pool_errors as u64, Ordering::Relaxed);
        }
        if consumed < num_txs {
            stats.partial_batches.fetch_add(1, Ordering::Relaxed);
            stats
                .deferred
                .fetch_add((num_txs - consumed) as u64, Ordering::Relaxed);
        }
        if credit_probe_enabled {
            leased_credit_remaining = leased_credit_remaining.saturating_sub(consumed);
        }

        let new_pending = pool.pending_count();
        let ack_start = Instant::now();
        conn_work_us += work_start.elapsed().as_micros() as u64;
        write_ack(
            &mut stream,
            accepted,
            new_pending,
            consumed,
            leased_credit_remaining,
            extended_ack_enabled,
            credit_probe_enabled,
        )
        .await?;
        metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "ack_write")
            .record(ack_start.elapsed().as_secs_f64() * 1_000.0);
        conn_ack_us += ack_start.elapsed().as_micros() as u64;
        conn_batches += 1;
    }

    if conn_batches > 0 {
        info!(
            target: "n42::ingest",
            %peer,
            batches = conn_batches,
            header_wait_ms = conn_wait_us / 1000,
            work_ms = conn_work_us / 1000,
            ack_ms = conn_ack_us / 1000,
            "ingest connection pooled-batch breakdown"
        );
    }
    Ok(())
}

/// Native frame admission settings, fixed for the server's lifetime.
struct NativeIngest {
    /// The genesis enables 0x50 transactions; frames are refused otherwise.
    enabled: bool,
    chain_id: u64,
    /// `N42_FRAME_GATEWAYS` / `N42_FRAME_ATTEST_MIN`; `None` verifies every frame.
    gateways: Option<FrameGateways>,
}

impl NativeIngest {
    fn from_env(chain_id: u64) -> Result<Self, String> {
        Ok(Self {
            enabled: n42_tx_types::alt_sig_enabled(),
            chain_id,
            gateways: FrameGateways::from_env()?,
        })
    }
}

/// Whether a frame's queue push takes the places from the frame's store
/// insert instead of looking them up under the queue lock
/// (`N42_PUSH_LOCATED=1`, off by default).
fn push_located_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_PUSH_LOCATED").is_ok_and(|v| v == "1"))
}

/// Bench-only stage timing of native frame admission (`N42_INGEST_TIMING=1`),
/// summed in microseconds and logged with the ingest stats.
mod frame_timing {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    pub(super) static FRAMES: AtomicU64 = AtomicU64::new(0);
    pub(super) static READ_US: AtomicU64 = AtomicU64::new(0);
    pub(super) static SPAWN_WAIT_US: AtomicU64 = AtomicU64::new(0);
    pub(super) static AUTH_US: AtomicU64 = AtomicU64::new(0);
    pub(super) static STORE_US: AtomicU64 = AtomicU64::new(0);
    pub(super) static WRAP_US: AtomicU64 = AtomicU64::new(0);
    pub(super) static PUSH_US: AtomicU64 = AtomicU64::new(0);
    pub(super) static ADMIT_US: AtomicU64 = AtomicU64::new(0);

    pub(super) fn enabled() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("N42_INGEST_TIMING").as_deref() == Ok("1"))
    }

    pub(super) fn add(counter: &AtomicU64, since: tokio::time::Instant) {
        counter.fetch_add(since.elapsed().as_micros() as u64, Relaxed);
    }

    /// Takes and resets every sum: (frames, read, spawn wait, auth, store, wrap, push, admit).
    pub(super) fn take() -> [u64; 8] {
        [
            &FRAMES,
            &READ_US,
            &SPAWN_WAIT_US,
            &AUTH_US,
            &STORE_US,
            &WRAP_US,
            &PUSH_US,
            &ADMIT_US,
        ]
        .map(|counter| counter.swap(0, Relaxed))
    }
}

/// A native frame as read off the wire, before authentication.
struct NativeFrameWire {
    transactions: Vec<Bytes>,
    attestations: Vec<FrameAttestation>,
}

/// Reads one native frame body. `Ok(None)` means the frame broke a bound and the
/// connection should be closed.
async fn read_native_frame(
    stream: &mut TcpStream,
    num_txs: usize,
) -> eyre::Result<Option<NativeFrameWire>> {
    let read_start = Instant::now();
    let mut transactions = Vec::with_capacity(num_txs);
    let mut frame_bytes = 0usize;
    for _ in 0..num_txs {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await?;
        let tx_len = u32::from_le_bytes(len_buf) as usize;
        frame_bytes = frame_bytes.saturating_add(tx_len + NATIVE_TX_FRAME_OVERHEAD);
        if frame_bytes > MAX_INGEST_BATCH_BYTES {
            warn!(
                target: "n42::ingest",
                frame_bytes,
                max = MAX_INGEST_BATCH_BYTES,
                "native frame exceeds byte ceiling; dropping connection"
            );
            return Ok(None);
        }
        let mut tx = vec![0u8; tx_len];
        stream.read_exact(&mut tx).await?;
        transactions.push(Bytes::from(tx));
    }
    let mut count = [0u8; 1];
    stream.read_exact(&mut count).await?;
    if count[0] as usize > MAX_FRAME_ATTESTATIONS {
        warn!(
            target: "n42::ingest",
            attestations = count[0],
            max = MAX_FRAME_ATTESTATIONS,
            "native frame carries too many attestations; dropping connection"
        );
        return Ok(None);
    }
    let mut attestations = Vec::with_capacity(count[0] as usize);
    for _ in 0..count[0] {
        let mut raw = [0u8; FRAME_ATTESTATION_LEN];
        stream.read_exact(&mut raw).await?;
        attestations.push(FrameAttestation::from_bytes(&raw));
    }
    metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "native_socket_read")
        .record(read_start.elapsed().as_secs_f64() * 1_000.0);
    Ok(Some(NativeFrameWire {
        transactions,
        attestations,
    }))
}

/// Authenticates one native frame and hands its transactions to the pool.
/// Returns the number the pool accepted; a frame that fails authentication
/// is rejected whole and counted as decode errors.
/// Roots of frames held for block rebuilding while the gate was closed. The
/// sender offers such a frame again, and that time it is queued.
static HELD_FRAMES: std::sync::LazyLock<std::sync::Mutex<alloy_primitives::map::B256HashSet>> =
    std::sync::LazyLock::new(Default::default);

/// Most held roots remembered; past it the oldest knowledge is dropped and
/// those frames are simply not queued when offered again.
const MAX_HELD_FRAMES: usize = 1 << 16;

/// Authenticates a native frame and admits it. With `hold_only` the frame is
/// kept for blocks that refer to it but is not offered to this node's builder;
/// the result is then the frame's size if the store holds it (none of it is
/// accepted: the caller reports it as consumed), else 0.
async fn admit_native_frame<P>(
    pool: &P,
    stats: &IngestStats,
    native: &Arc<NativeIngest>,
    frame: NativeFrameWire,
    hold_only: bool,
) -> usize
where
    P: DirectPoolIngest,
{
    let num_txs = frame.transactions.len();
    if !native.enabled {
        metrics::counter!("n42_ingest_native_frames_total", "outcome" => "disabled").increment(1);
        stats
            .decode_errors
            .fetch_add(num_txs as u64, Ordering::Relaxed);
        warn!(target: "n42::ingest", "native frame refused: genesis does not enable 0x50 transactions");
        return 0;
    }
    let auth_start = Instant::now();
    let auth_native = native.clone();
    let timing = frame_timing::enabled();
    let admitted = tokio::task::spawn_blocking(move || {
        if timing {
            frame_timing::add(&frame_timing::SPAWN_WAIT_US, auth_start);
        }
        let verify_start = Instant::now();
        let mut stored = false;
        let mut located = None;
        let admitted = AdmittedFrame::authenticate(
            auth_native.chain_id,
            &frame.transactions,
            &frame.attestations,
            auth_native.gateways.as_ref(),
            FrameLimits {
                max_transactions: MAX_INGEST_BATCH_TXS,
                max_encoded_bytes: MAX_INGEST_BATCH_BYTES,
            },
        )?;
        // Keep the authenticated frame's exact bytes so a block built from it
        // can be sent, and put back together, by reference.
        if timing {
            frame_timing::add(&frame_timing::AUTH_US, verify_start);
        }
        let store_start = Instant::now();
        if n42_tx_types::frame_ref_blocks_enabled() {
            let (hashes, senders) = admitted
                .transactions()
                .iter()
                .map(|tx| (*tx.transaction().hash(), tx.sender()))
                .unzip();
            located = n42_tx_types::FrameStore::global().insert_located(
                admitted.root(),
                frame.transactions,
                hashes,
                senders,
            );
            stored = located.is_some();
        }
        if timing {
            frame_timing::add(&frame_timing::STORE_US, store_start);
        }
        Ok((admitted, stored, located))
    })
    .await;
    let (frame, stored, located) = match admitted {
        Ok(Ok(admitted)) => admitted,
        Ok(Err::<_, n42_tx_types::admission::FrameAdmissionError>(error)) => {
            metrics::counter!("n42_ingest_native_frames_total", "outcome" => "rejected")
                .increment(1);
            stats
                .decode_errors
                .fetch_add(num_txs as u64, Ordering::Relaxed);
            debug!(target: "n42::ingest", %error, "native frame rejected");
            return 0;
        }
        Err(error) => {
            stats
                .decode_errors
                .fetch_add(num_txs as u64, Ordering::Relaxed);
            error!(target: "n42::ingest", %error, "native frame authentication task failed");
            return 0;
        }
    };
    let outcome = match frame.authentication() {
        FrameAuthentication::TrustedGateways => "attested",
        FrameAuthentication::TransactionSignatures => "verified",
    };
    metrics::histogram!("n42_ingest_batch_duration_ms", "phase" => "native_authenticate", "auth" => outcome)
        .record(auth_start.elapsed().as_secs_f64() * 1_000.0);
    if hold_only {
        let held = stored
            || n42_tx_types::FrameStore::global()
                .get(&frame.root())
                .is_some();
        if stored {
            let mut held = HELD_FRAMES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if held.len() >= MAX_HELD_FRAMES {
                held.clear();
            }
            held.insert(frame.root());
        }
        metrics::counter!("n42_ingest_native_frames_total", "outcome" => "held").increment(1);
        return if held { num_txs } else { 0 };
    }
    metrics::counter!("n42_ingest_native_frames_total", "outcome" => outcome).increment(1);
    let held_before = HELD_FRAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&frame.root());

    // The sender is now authenticated: record it so this node's own payload
    // building and import do not verify the signature again.
    let wrap_start = Instant::now();
    let cache = AltSigSenderCache::global();
    let mut pooled = Vec::with_capacity(num_txs);
    for admitted in frame.transactions() {
        let tx = admitted.transaction();
        cache.insert(*tx.hash(), admitted.sender());
        let recovered =
            Recovered::new_unchecked(N42TxEnvelope::AltSig(tx.clone()), admitted.sender());
        match N42PooledTransaction::try_from_consensus(recovered) {
            Ok(tx) => pooled.push(tx),
            Err(_) => {
                stats.decode_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let batch_size = pooled.len();
    if timing {
        frame_timing::add(&frame_timing::WRAP_US, wrap_start);
    }
    let push_start = Instant::now();
    let accepted = if crate::frame_queue::frame_queue_enabled() {
        // The frame waits for the builder outside the pool. One the store
        // already held was queued when it first arrived, unless it arrived
        // while the gate was closed.
        if stored || held_before {
            let now = std::time::Instant::now();
            let queued = pooled
                .into_iter()
                .map(|transaction| {
                    let sender = transaction.sender();
                    let nonce = transaction.nonce();
                    // The pool's sender numbering is not involved; the id
                    // only has to tell senders apart.
                    let sender_id = u64::from_be_bytes(
                        sender.0[12..20]
                            .try_into()
                            .expect("an address has 20 bytes"),
                    );
                    Arc::new(ValidPoolTransaction {
                        transaction,
                        transaction_id: TransactionId::new(SenderId::from(sender_id), nonce),
                        propagate: false,
                        timestamp: now,
                        origin: TransactionOrigin::External,
                        authority_ids: None,
                    })
                })
                .collect();
            let queue = crate::frame_queue::FrameQueue::global();
            match located {
                // Places from this frame's own insert: no store lookup under
                // the queue lock.
                Some(located) if push_located_enabled() => {
                    queue.push_located(
                        n42_tx_types::FrameStore::global(),
                        frame.root(),
                        queued,
                        located,
                    );
                }
                _ => {
                    queue.push(n42_tx_types::FrameStore::global(), frame.root(), queued);
                }
            }
        }
        batch_size
    } else {
        pool.add_prevalidated(pooled)
            .iter()
            .filter(|r| r.is_ok())
            .count()
    };
    if timing {
        frame_timing::add(&frame_timing::PUSH_US, push_start);
        frame_timing::add(&frame_timing::ADMIT_US, auth_start);
    }
    stats.accepted.fetch_add(accepted as u64, Ordering::Relaxed);
    if accepted < batch_size {
        stats
            .pool_errors
            .fetch_add((batch_size - accepted) as u64, Ordering::Relaxed);
    }
    metrics::counter!("n42_ingest_transactions_total", "outcome" => "accepted")
        .increment(accepted as u64);
    accepted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_virtual_credit_cannot_be_reused() {
        for (until_ms, now_ms) in [(0, 0), (99, 100)] {
            let mut state = VirtualBlockCreditState {
                available_txs: 42,
                until_ms,
            };
            reset_expired_virtual_block_credit(&mut state, now_ms);
            assert_eq!(state.available_txs, 0);
            assert_eq!(state.until_ms, 0);
        }
    }

    #[test]
    fn virtual_credit_remains_available_through_its_deadline() {
        let mut state = VirtualBlockCreditState {
            available_txs: 42,
            until_ms: 100,
        };
        for now_ms in [99, 100] {
            reset_expired_virtual_block_credit(&mut state, now_ms);
            assert_eq!(state.available_txs, 42);
            assert_eq!(state.until_ms, 100);
        }
    }

    #[test]
    fn pool_credit_saturates_when_pending_reaches_or_exceeds_the_limit() {
        for (limit, pending, expected) in [
            (10, 0, 10),
            (10, 9, 1),
            (10, 10, 0),
            (10, 11, 0),
            (0, usize::MAX, 0),
        ] {
            assert_eq!(credit_available(limit, pending), expected);
        }
    }

    #[test]
    fn legacy_credit_mode_preserves_the_soft_pending_target() {
        assert_eq!(effective_high_water(90_000, false), 90_000);
        assert_eq!(effective_credit_limit(90_000, 82_000, false), 82_000);
    }

    #[test]
    fn ingest_header_classification_preserves_control_frames_and_caps_batches() {
        assert_eq!(classify_ingest_header(0), IngestFrameHeader::Close);
        assert_eq!(
            classify_ingest_header(CREDIT_WAIT_SENTINEL),
            IngestFrameHeader::CreditProbe
        );
        assert_eq!(
            classify_ingest_header(MAX_INGEST_BATCH_TXS as u32),
            IngestFrameHeader::Batch(MAX_INGEST_BATCH_TXS)
        );
        assert_eq!(
            classify_ingest_header(MAX_INGEST_BATCH_TXS as u32 + 1),
            IngestFrameHeader::Oversized
        );
    }

    #[test]
    fn credit_probe_grant_is_bounded_by_pool_headroom_and_pending() {
        // Base pool credit is always available below the base high-water mark.
        assert_eq!(credit_probe_allowance(10, 4, 20, 6), (16, 16, 12));
        // Above the base mark, only the unused virtual lease is granted.
        assert_eq!(credit_probe_allowance(10, 13, 20, 6), (16, 16, 3));
        // The virtual lease cannot raise the dynamic mark beyond the pool cap.
        assert_eq!(credit_probe_allowance(10, 9, 12, 50), (12, 12, 3));
        // At or beyond the dynamic high-water mark no credit is granted.
        assert_eq!(credit_probe_allowance(10, 12, 12, 50), (12, 12, 0));
        assert_eq!(credit_probe_allowance(10, 13, 12, 50), (12, 12, 0));
    }

    /// Pool stub: the oversized-header test never reaches a pool call, so the
    /// methods only have to exist.
    #[derive(Clone)]
    struct NoopPool;

    impl DirectPoolIngest for NoopPool {
        fn add_prevalidated(
            &self,
            txs: Vec<N42PooledTransaction>,
        ) -> Vec<PoolResult<AddedTransactionOutcome>> {
            assert!(txs.is_empty(), "test never submits transactions");
            Vec::new()
        }

        fn pending_count(&self) -> usize {
            0
        }
    }

    /// A batch header is a peer-supplied `u32`. It used to be handed straight to
    /// `Vec::with_capacity`, so a 4-byte frame claiming ~4.29e9 transactions
    /// asked the allocator for hundreds of gigabytes before a single byte of
    /// transaction data had been read. The header must be rejected on its face.
    #[tokio::test]
    async fn oversized_batch_header_is_rejected_before_allocating() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(IngestStats::new());
        let server_stats = stats.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_client(stream, NoopPool, &server_stats, &native_ingest(None)).await
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        // One below the credit-probe sentinel, so it is parsed as a tx count.
        client
            .write_all(&(CREDIT_WAIT_SENTINEL - 1).to_le_bytes())
            .await
            .unwrap();
        client.flush().await.unwrap();

        // The server must drop the connection rather than try to buffer the batch.
        let result = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("handler hung on an oversized header")
            .expect("handler task panicked");
        assert!(result.is_ok(), "handler should close cleanly: {result:?}");

        // Rejected before the counter is bumped, so nothing was accounted as received.
        assert_eq!(stats.received.load(Ordering::Relaxed), 0);
    }

    /// The count ceiling alone cannot stop a batch of maximum-length
    /// transactions from buffering gigabytes into `raw_txs`. Once cumulative
    /// frame bytes cross the byte ceiling the connection must be dropped.
    #[tokio::test]
    async fn batch_over_byte_ceiling_drops_the_connection() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(IngestStats::new());
        let server_stats = stats.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_client(stream, NoopPool, &server_stats, &native_ingest(None)).await
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let frame_bytes = u16::MAX as usize + INGEST_TX_FRAME_OVERHEAD;
        let num_txs = (MAX_INGEST_BATCH_BYTES / frame_bytes + 1) as u32;
        client.write_all(&num_txs.to_le_bytes()).await.unwrap();

        let mut frame = vec![0u8; 2 + u16::MAX as usize + 20];
        frame[..2].copy_from_slice(&u16::MAX.to_le_bytes());
        for _ in 0..num_txs {
            // The server closes mid-batch once the ceiling trips, so a write
            // error here is the expected outcome, not a test failure.
            if client.write_all(&frame).await.is_err() {
                break;
            }
        }
        let _ = client.flush().await;

        let result = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("handler hung on an over-ceiling batch")
            .expect("handler task panicked");
        assert!(result.is_ok(), "handler should close cleanly: {result:?}");
    }

    fn native_ingest(gateways: Option<FrameGateways>) -> Arc<NativeIngest> {
        Arc::new(NativeIngest {
            enabled: true,
            chain_id: NATIVE_CHAIN_ID,
            gateways,
        })
    }

    const NATIVE_CHAIN_ID: u64 = 4242;

    #[test]
    fn native_header_is_classified_apart_from_batches_and_control_frames() {
        assert_eq!(
            classify_ingest_header(NATIVE_FRAME | 3),
            IngestFrameHeader::Native(3)
        );
        assert_eq!(
            classify_ingest_header(NATIVE_FRAME),
            IngestFrameHeader::Oversized
        );
        assert_eq!(
            classify_ingest_header(NATIVE_FRAME | (MAX_INGEST_BATCH_TXS as u32 + 1)),
            IngestFrameHeader::Oversized
        );
        // The credit-probe sentinel has the native bit set and keeps its meaning.
        assert_eq!(
            classify_ingest_header(CREDIT_WAIT_SENTINEL),
            IngestFrameHeader::CreditProbe
        );
    }

    /// Pool stub that keeps what it is given.
    #[derive(Clone, Default)]
    struct RecordingPool(Arc<std::sync::Mutex<Vec<N42PooledTransaction>>>);

    impl DirectPoolIngest for RecordingPool {
        fn add_prevalidated(
            &self,
            txs: Vec<N42PooledTransaction>,
        ) -> Vec<PoolResult<AddedTransactionOutcome>> {
            let outcomes = txs
                .iter()
                .map(|tx| {
                    Ok(AddedTransactionOutcome {
                        hash: *tx.hash(),
                        state: reth_transaction_pool::pool::AddedTransactionState::Pending,
                    })
                })
                .collect();
            self.0.lock().unwrap().extend(txs);
            outcomes
        }

        fn pending_count(&self) -> usize {
            self.0.lock().unwrap().len()
        }
    }

    fn native_frame(seed: u8, count: u64) -> (Vec<Bytes>, Vec<alloy_primitives::B256>) {
        let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let pubkey = Bytes::copy_from_slice(key.verifying_key().as_bytes());
        (0..count)
            .map(|nonce| {
                let tx = n42_tx_types::TxAltSig {
                    chain_id: NATIVE_CHAIN_ID,
                    nonce,
                    max_priority_fee_per_gas: 1,
                    max_fee_per_gas: 2,
                    gas_limit: 21_000,
                    to: Address::repeat_byte(0x22),
                    value: U256::from(1),
                    input: Bytes::new(),
                    access_list: Default::default(),
                    alg_type: n42_tx_types::ALG_ED25519,
                    pubkey: pubkey.clone(),
                }
                .sign_ed25519(&key);
                let encoded = alloy_eips::eip2718::Encodable2718::encoded_2718(&tx);
                (Bytes::from(encoded), *tx.hash())
            })
            .unzip()
    }

    #[tokio::test]
    async fn attested_native_frame_is_pooled_with_senders_from_public_keys() {
        let gateway = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let gateways = FrameGateways::new(vec![gateway.verifying_key()], 1);
        let (transactions, hashes) = native_frame(7, 4);
        let root = n42_tx_types::frame_root(&hashes);
        let attestations = vec![FrameAttestation::sign(&gateway, NATIVE_CHAIN_ID, root)];
        let pool = RecordingPool::default();
        let stats = IngestStats::new();
        let accepted = admit_native_frame(
            &pool,
            &stats,
            &native_ingest(Some(gateways)),
            NativeFrameWire {
                transactions,
                attestations,
            },
            false,
        )
        .await;
        assert_eq!(accepted, 4);
        let pooled = pool.0.lock().unwrap();
        let expected = n42_tx_types::alt_sig::sender_of(
            n42_tx_types::ALG_ED25519,
            ed25519_dalek::SigningKey::from_bytes(&[7; 32])
                .verifying_key()
                .as_bytes(),
        );
        assert!(pooled.iter().all(|tx| tx.sender() == expected));
        assert!(
            hashes
                .iter()
                .all(|hash| AltSigSenderCache::global().get(hash) == Some(expected))
        );
    }

    #[tokio::test]
    async fn unattested_native_frame_with_a_bad_signature_is_rejected_whole() {
        let (mut transactions, _) = native_frame(8, 3);
        // Flip the last signature byte of the second transaction.
        let mut bad = transactions[1].to_vec();
        *bad.last_mut().unwrap() ^= 1;
        transactions[1] = Bytes::from(bad);
        let pool = RecordingPool::default();
        let stats = IngestStats::new();
        let accepted = admit_native_frame(
            &pool,
            &stats,
            &native_ingest(None),
            NativeFrameWire {
                transactions,
                attestations: Vec::new(),
            },
            false,
        )
        .await;
        assert_eq!(accepted, 0);
        assert!(pool.0.lock().unwrap().is_empty());
        assert_eq!(stats.decode_errors.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn native_frame_with_a_foreign_gateway_attestation_is_verified_instead() {
        let trusted = ed25519_dalek::SigningKey::from_bytes(&[10; 32]);
        let stranger = ed25519_dalek::SigningKey::from_bytes(&[11; 32]);
        let gateways = FrameGateways::new(vec![trusted.verifying_key()], 1);
        let (transactions, hashes) = native_frame(12, 2);
        let root = n42_tx_types::frame_root(&hashes);
        let attestations = vec![FrameAttestation::sign(&stranger, NATIVE_CHAIN_ID, root)];
        let pool = RecordingPool::default();
        let accepted = admit_native_frame(
            &pool,
            &IngestStats::new(),
            &native_ingest(Some(gateways)),
            NativeFrameWire {
                transactions,
                attestations,
            },
            false,
        )
        .await;
        // Valid signatures: admitted through verification, not through the stranger.
        assert_eq!(accepted, 2);
    }

    #[tokio::test]
    async fn native_frame_is_refused_when_genesis_disables_0x50() {
        let (transactions, _) = native_frame(13, 1);
        let pool = RecordingPool::default();
        let native = Arc::new(NativeIngest {
            enabled: false,
            chain_id: NATIVE_CHAIN_ID,
            gateways: None,
        });
        let accepted = admit_native_frame(
            &pool,
            &IngestStats::new(),
            &native,
            NativeFrameWire {
                transactions,
                attestations: Vec::new(),
            },
            false,
        )
        .await;
        assert_eq!(accepted, 0);
    }
}
