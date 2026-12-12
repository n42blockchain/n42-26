//! Perf branch (`N42_PREFIX_AHEAD=1` with `N42_FRAME_FRONTIER=1`, off by
//! default): the next block's parallel-prefix candidates are taken from the
//! frame queue while this block is still executing.
//!
//! Taking a full block's candidates (~190k) is ~23 ms of one thread, nearly
//! all of it touching each transaction once. A block this node builds that
//! takes a full prefix ends its walk at a known place; the block built on it
//! (when its parent took exactly that prefix) walks on from there. So once a
//! full prefix is collected, a helper thread collects the next one from that
//! place, with the same checks, and the child's build takes the result
//! instead of walking those transactions itself.
//!
//! The result is keyed by the place it starts at and by the parameters its
//! checks used. A child whose walk starts elsewhere never sees it; one whose
//! parameters differ gets its transactions back in walk order, as if it had
//! walked them.

use std::{cell::RefCell, sync::Mutex, thread::JoinHandle};

use alloy_primitives::{Address, B256};
use reth_transaction_pool::{PoolTransaction, ValidPoolTransaction};

use crate::frame_queue::{FrameQueue, QueuePosition, QueuedTx};

/// What a prefix candidate's checks depend on besides the transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Params {
    pub gas_limit: u64,
    pub block_size_limit: Option<usize>,
    pub withdrawals_rlp_length: usize,
    pub beneficiary: Address,
    pub max_txs: usize,
}

/// A prefix collected ahead of its build.
pub(crate) struct Collected {
    pub params: Params,
    /// Candidates in walk order.
    pub candidates: Vec<QueuedTx>,
    /// (sender, recipient) per candidate.
    pub keys: Vec<(Address, Address)>,
    /// Encoded length per candidate (0 without a size limit).
    pub lengths: Vec<usize>,
    pub reserved_gas: u64,
    pub reserved_rlp: usize,
    /// The transaction that ended the prefix (not a plain transfer, or not
    /// fitting); it goes first to the ordinary loop.
    pub stopped: Option<QueuedTx>,
    /// Everything the walk handed out, with places, for the walk record.
    pub handed: Vec<(B256, QueuePosition)>,
    /// `N42_PARTITION_AHEAD=1`: the candidates' sender partition, made here
    /// off the build's path.
    pub groups: Option<Vec<Vec<usize>>>,
    /// `N42_CONVERT_AHEAD=1`: each candidate as the block carries it, in
    /// the run's slots, made here off the build's path.
    pub converted: Option<Vec<std::sync::OnceLock<alloy_consensus::transaction::Recovered<n42_tx_types::N42TxEnvelope>>>>,
}

impl Collected {
    /// The place after the last transaction handed out.
    pub(crate) fn end(&self, start: QueuePosition) -> QueuePosition {
        self.handed
            .last()
            .map_or(start, |(_, (sequence, position))| (*sequence, position + 1))
    }

    /// Every transaction the walk handed out, in order.
    pub(crate) fn into_handed_transactions(self) -> Vec<QueuedTx> {
        let mut all = self.candidates;
        all.extend(self.stopped);
        all
    }
}

/// The prefix checks of one candidate: its recipient, whether it is a plain
/// transfer, its encoded length. `None` for a contract creation.
pub(crate) fn check<T>(
    pool_tx: &ValidPoolTransaction<T>,
    beneficiary: Address,
    sized: bool,
) -> Option<(Address, bool, usize)>
where
    T: PoolTransaction<Consensus = n42_tx_types::N42TxEnvelope>,
{
    let to = pool_tx.to()?;
    // 0x50 executes as an EIP-1559 call from its key's address
    // (`n42_tx_types::execution`), so a plain 0x50 transfer is one too.
    let plain = (pool_tx.tx_type() <= 2 || pool_tx.tx_type() == n42_tx_types::ALT_SIG_TX_TYPE_ID)
        && pool_tx.transaction.input().is_empty()
        && pool_tx
            .transaction
            .access_list()
            .is_none_or(|list| list.is_empty())
        && pool_tx.sender() != to
        && pool_tx.sender() != beneficiary
        && to != beneficiary;
    let length = if sized {
        alloy_rlp::Encodable::length(pool_tx.transaction.consensus_ref().inner())
    } else {
        0
    };
    Some((to, plain, length))
}

/// Whether a candidate with `gas` and `length` fits after what is reserved.
pub(crate) fn fits(
    params: &Params,
    reserved_gas: u64,
    reserved_rlp: usize,
    gas: u64,
    length: usize,
) -> bool {
    gas <= params.gas_limit.saturating_sub(reserved_gas)
        && reserved_rlp
            .saturating_add(length)
            .saturating_add(params.withdrawals_rlp_length)
            .saturating_add(1024)
            <= params.block_size_limit.unwrap_or(usize::MAX)
}

pub(crate) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_PREFIX_AHEAD").is_ok_and(|v| v == "1"))
}

type Pending = (QueuePosition, JoinHandle<Collected>);

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

/// Starts collecting the prefix that starts at `start`, replacing one not
/// taken.
pub(crate) fn spawn(queue: &'static FrameQueue, start: QueuePosition, params: Params) {
    let job = std::thread::Builder::new()
        .name("prefix-ahead".into())
        .spawn(move || collect(queue, start, params));
    match job {
        Ok(job) => {
            *PENDING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((start, job));
        }
        Err(error) => {
            tracing::debug!(target: "n42::payload", %error, "prefix-ahead thread not started");
        }
    }
}

/// The prefix collected from `start`, if one was started there.
pub(crate) fn take(start: QueuePosition) -> Option<Collected> {
    let pending = PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take_if(|(at, _)| *at == start)?;
    let waited = std::time::Instant::now();
    let collected = pending.1.join().ok()?;
    metrics::histogram!("n42_prefix_ahead_join_ms").record(waited.elapsed().as_secs_f64() * 1000.0);
    Some(collected)
}

fn collect(queue: &'static FrameQueue, start: QueuePosition, params: Params) -> Collected {
    let started = std::time::Instant::now();
    let mut collected = Collected {
        params,
        candidates: Vec::with_capacity(params.max_txs),
        keys: Vec::with_capacity(params.max_txs),
        lengths: Vec::with_capacity(params.max_txs),
        reserved_gas: 0,
        reserved_rlp: 0,
        stopped: None,
        handed: Vec::with_capacity(params.max_txs),
        groups: None,
        converted: None,
    };
    let sized = params.block_size_limit.is_some();
    let mut cursor = start;
    'walk: while collected.candidates.len() < params.max_txs {
        let (transactions, next) = queue.walk(cursor);
        if next == cursor {
            break;
        }
        cursor = next;
        for (at, tx) in transactions {
            collected.handed.push((*tx.hash(), at));
            let Some((to, plain, length)) = check(&tx, params.beneficiary, sized) else {
                collected.stopped = Some(tx);
                break 'walk;
            };
            if !plain
                || !fits(
                    &params,
                    collected.reserved_gas,
                    collected.reserved_rlp,
                    tx.gas_limit(),
                    length,
                )
            {
                collected.stopped = Some(tx);
                break 'walk;
            }
            collected.reserved_gas += tx.gas_limit();
            collected.reserved_rlp += length;
            collected.keys.push((tx.sender(), to));
            collected.lengths.push(length);
            collected.candidates.push(tx);
            if collected.candidates.len() >= params.max_txs {
                break 'walk;
            }
        }
    }
    if partition_ahead_enabled() {
        collected.groups =
            n42_execution::parallel_common::partition_by_sender(&collected.keys, params.beneficiary).ok();
    }
    if convert_ahead_enabled() {
        use rayon::prelude::*;
        collected.converted = Some(
            collected
                .candidates
                .par_iter()
                .with_min_len(2048)
                .map(|tx| std::sync::OnceLock::from(tx.to_consensus()))
                .collect(),
        );
    }
    metrics::histogram!("n42_prefix_ahead_collect_ms")
        .record(started.elapsed().as_secs_f64() * 1000.0);
    collected
}

/// Whether a prefix collected ahead also converts its candidates to the
/// form the block carries (`N42_CONVERT_AHEAD=1`, off by default): the
/// run's conversion then finds them made.
pub(crate) fn convert_ahead_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_CONVERT_AHEAD").is_ok_and(|v| v == "1"))
}

/// Whether a prefix collected ahead is also partitioned by sender ahead
/// (`N42_PARTITION_AHEAD=1`, off by default).
pub(crate) fn partition_ahead_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_PARTITION_AHEAD").is_ok_and(|v| v == "1"))
}

thread_local! {
    /// The collected prefix the current build on this thread starts from.
    static CURRENT: RefCell<Option<Collected>> = const { RefCell::new(None) };
    /// The place after the last transaction a frame walk on this thread
    /// handed out.
    static LAST_HANDED: std::cell::Cell<Option<QueuePosition>> = const { std::cell::Cell::new(None) };
}

/// Hands `collected` to the build that runs next on this thread.
pub(crate) fn set_current(collected: Option<Collected>) {
    CURRENT.with(|current| *current.borrow_mut() = collected);
}

/// The collected prefix handed to this thread's build, if any.
pub(crate) fn take_current() -> Option<Collected> {
    CURRENT.with(|current| current.borrow_mut().take())
}

/// Records the place after the last transaction a walk handed out.
pub(crate) fn note_handed(at: QueuePosition) {
    LAST_HANDED.with(|last| last.set(Some((at.0, at.1 + 1))));
}

/// Forgets the last handed place (a build is starting).
pub(crate) fn reset_handed() {
    LAST_HANDED.with(|last| last.set(None));
}

/// The place after the last transaction a walk on this thread handed out.
pub(crate) fn last_handed() -> Option<QueuePosition> {
    LAST_HANDED.with(std::cell::Cell::get)
}
