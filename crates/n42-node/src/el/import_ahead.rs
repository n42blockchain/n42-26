//! The coming block's transfer batches run on the output of the block under
//! import, while the engine still validates that output (D2: perf,
//! `N42_IMPORT_AHEAD=1` on top of `N42_BODY_AHEAD=1`, default off).
//!
//! The coming block itself arrives only after its parent's round. What this
//! node holds of it earlier is the transaction list its leader sent ahead
//! ([`super::RecoverAhead`]). Once the parent's own execution is done here,
//! that list is run over a read-only copy of the accounts the execution left,
//! laid over the state of the parent's parent. Nothing of the run is filed
//! anywhere: it is held in memory until the block's import asks for it.
//!
//! The import takes the run only if
//! - the block's transactions are the list's, byte for byte (checked by
//!   [`super::RecoverAhead::take`]),
//! - the block's parent is the block whose accounts were read,
//! - the engine answered VALID to that block's first submission, so to the
//!   very output the run read, and
//! - the run fits the block's real environment
//!   (`n42_execution::parallel_build::ImportRun`).
//!
//! In every other case the run is dropped and the block's batches run as they
//! do without the switch. The engine checks the block's output against its
//! header either way.

use super::{follower_import::OpenState, recover_ahead::Prepared};
use alloy_consensus::Header;
use alloy_primitives::{B256, Bytes};
use alloy_rpc_types_engine::ExecutionData;
use n42_execution::{
    N42EvmConfig,
    ahead::{FiledAccounts, OverFiled},
    parallel_build::{self, ImportRun},
    parallel_common,
};
use n42_tx_types::Receipt;
use reth_evm::{ConfigureEvm as _, EvmEnvFor, database::StateProviderDatabase};
use reth_execution_types::BlockExecutionOutput;
use reth_storage_api::StateProvider as _;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

/// Threads running a list (`N42_IMPORT_AHEAD_THREADS`).
const DEFAULT_THREADS: usize = 8;

/// Whether lists are run ahead (`N42_IMPORT_AHEAD=1`).
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_IMPORT_AHEAD").is_ok_and(|v| v == "1"))
}

/// The pool of the runs, apart from the import's own and below it in
/// priority: the import under way keeps its cores.
fn pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::env::var("N42_IMPORT_AHEAD_THREADS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_THREADS);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads.clamp(1, 32))
            .thread_name(|index| format!("import-ahead-{index}"))
            .start_handler(|_| super::recover_ahead::lower_priority())
            .build()
            .inspect_err(|error| {
                tracing::warn!(target: "n42::el", %error, "no import-ahead pool; blocks run on arrival");
            })
            .ok()
    })
    .as_ref()
}

/// A block executed here whose output is with the engine: what its child's
/// run reads, and what the engine said of it.
pub(super) struct FiledParent {
    hash: B256,
    grandparent: B256,
    accounts: Arc<FiledAccounts>,
    /// The environment its child is expected to have.
    child_env: EvmEnvFor<N42EvmConfig>,
    /// Its transactions' count, first and last: a list like it is its own,
    /// not its child's.
    marks: (usize, Option<Bytes>, Option<Bytes>),
    /// Whether the engine took this very output as valid.
    accepted: AtomicBool,
}

impl FiledParent {
    /// `payload`'s accounts as `output` leaves them.
    pub(super) fn new(
        config: &N42EvmConfig,
        payload: &ExecutionData,
        output: &BlockExecutionOutput<Receipt>,
    ) -> Option<Self> {
        let transactions = payload.payload.transactions();
        Some(Self {
            hash: payload.block_hash(),
            grandparent: payload.parent_hash(),
            child_env: child_env(config, payload)?,
            accounts: Arc::new(FiledAccounts::of(
                &output.state,
                parallel_common::build_pool(),
            )),
            marks: (
                transactions.len(),
                transactions.first().cloned(),
                transactions.last().cloned(),
            ),
            accepted: AtomicBool::new(false),
        })
    }

    pub(super) fn hash(&self) -> B256 {
        self.hash
    }

    /// Records the engine's VALID to the first submission.
    pub(super) fn accept(&self) {
        self.accepted.store(true, Ordering::Release);
    }

    fn is_own_list(&self, raw: &[Bytes]) -> bool {
        self.marks.0 == raw.len()
            && self.marks.1.as_ref() == raw.first()
            && self.marks.2.as_ref() == raw.last()
    }
}

/// The environment `payload`'s child is expected to have: its base fee by the
/// chain's rule, the gas limit and beneficiary its parent's. Only what the
/// direct path reads matters, and the block's import compares that before it
/// takes the run: a wrong guess (another leader's beneficiary) drops it.
fn child_env(config: &N42EvmConfig, payload: &ExecutionData) -> Option<EvmEnvFor<N42EvmConfig>> {
    let v1 = payload.payload.as_v1();
    let parent = Header {
        parent_hash: v1.parent_hash,
        number: v1.block_number,
        timestamp: v1.timestamp,
        gas_limit: v1.gas_limit,
        gas_used: v1.gas_used,
        base_fee_per_gas: Some(v1.base_fee_per_gas.saturating_to()),
        beneficiary: v1.fee_recipient,
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        ..Default::default()
    };
    let next = reth_evm::NextBlockEnvAttributes {
        timestamp: v1.timestamp.saturating_add(1),
        suggested_fee_recipient: v1.fee_recipient,
        prev_randao: v1.prev_randao,
        gas_limit: v1.gas_limit,
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals: None,
        extra_data: Default::default(),
        slot_number: None,
    };
    config.next_evm_env(&parent, &next).ok()
}

/// A run under way or done. Dropping it cancels it.
pub(super) struct RunAhead {
    parent: Arc<FiledParent>,
    cancelled: Arc<AtomicBool>,
    result: mpsc::Receiver<ImportRun>,
}

impl Drop for RunAhead {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn count(outcome: &'static str) {
    metrics::counter!("n42_import_ahead_total", "outcome" => outcome).increment(1);
}

impl RunAhead {
    /// Starts `list` on `parent`'s accounts, unless it is `parent`'s own.
    pub(super) fn start(
        config: &N42EvmConfig,
        open: &Arc<OpenState>,
        parent: &Arc<FiledParent>,
        list: &Arc<Prepared>,
    ) -> Option<Self> {
        if parent.is_own_list(&list.raw) {
            return None;
        }
        let pool = pool()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let (send, result) = mpsc::sync_channel(1);
        let job = {
            let (config, open) = (config.clone(), Arc::clone(open));
            let (parent, list) = (Arc::clone(parent), Arc::clone(list));
            let cancelled = Arc::clone(&cancelled);
            move || {
                let started = std::time::Instant::now();
                let strayed = Arc::new(AtomicBool::new(false));
                let view = || {
                    // A run nobody waits for any more ends at its next batch.
                    if cancelled.load(Ordering::Relaxed) {
                        return None;
                    }
                    Some(OverFiled::new(
                        Arc::clone(&parent.accounts),
                        StateProviderDatabase::new(
                            open(parent.grandparent)?.into_evm_state_provider(),
                        ),
                        Arc::clone(&strayed),
                    ))
                };
                let run = parallel_common::with_run_pool(pool, || {
                    parallel_build::run_import_ahead(
                        &config,
                        &parent.child_env,
                        &list.transactions,
                        &list.senders,
                        &view,
                        &strayed,
                    )
                });
                match run {
                    Ok(run) => {
                        let ms = started.elapsed().as_secs_f64() * 1_000.0;
                        metrics::histogram!("n42_import_ahead_run_ms").record(ms);
                        count("made");
                        tracing::info!(target: "n42::el", parent = %parent.hash, txs = list.raw.len(), run_ms = ms,
                            "N42_IMPORT_AHEAD: transactions run on their parent's output");
                        // Nobody waits: the run is dropped here.
                        let _ = send.send(run);
                    }
                    Err(refused) => {
                        count(if cancelled.load(Ordering::Relaxed) {
                            "cancelled"
                        } else {
                            "refused"
                        });
                        tracing::debug!(target: "n42::el", parent = %parent.hash, %refused, "import-ahead run not made");
                    }
                }
            }
        };
        std::thread::Builder::new()
            .name("import-ahead".into())
            .spawn(job)
            .ok()?;
        Some(Self {
            parent: Arc::clone(parent),
            cancelled,
            result,
        })
    }

    /// Ends the run at its next batch.
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// The run for a block on `parent`, once it is done. The caller has seen
    /// `parent`'s import settle. `None` drops it: another parent, a parent
    /// the engine did not take with this very output, or no run made.
    pub(super) fn finish(self, parent: B256) -> Option<ImportRun> {
        if self.parent.hash != parent {
            count("other_parent");
            return None;
        }
        if !self.parent.accepted.load(Ordering::Acquire) {
            count("parent_not_accepted");
            return None;
        }
        self.result.recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::super::RecoverAhead;
    use super::*;
    use alloy_consensus::{SignableTransaction, TxLegacy};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, Signature, TxKind, U256};
    use alloy_rpc_types_engine::{ExecutionPayload, ExecutionPayloadSidecar, ExecutionPayloadV1};
    use evm2::{
        block::bundle_state::{AccountStatus, BundleAccount},
        evm::AccountInfo,
    };
    use n42_tx_types::N42TxEnvelope;
    use reth_ethereum_primitives::{Transaction, TransactionSigned};
    use reth_provider::test_utils::MockEthProvider;
    use reth_storage_api::StateProviderFactory as _;
    use std::time::{Duration, Instant};

    const PARENT: B256 = B256::repeat_byte(0xaa);
    const GRANDPARENT: B256 = B256::repeat_byte(0x99);
    const FUNDS: u64 = 1_000_000_000_000_000_000;

    fn config() -> N42EvmConfig {
        N42EvmConfig::new(n42_chainspec::n42_dev_chainspec())
    }

    /// Transfers, each from an account of its own, all with `nonce`.
    fn transfers(nonce: u64, count: u64) -> Vec<Bytes> {
        (1u64..)
            .filter_map(|i| {
                let tx = TxLegacy {
                    nonce,
                    gas_price: 100_000_000_000,
                    gas_limit: 21_000,
                    to: TxKind::Call(Address::left_padding_from(&(0x5_0000 + i).to_be_bytes())),
                    value: U256::from(1),
                    ..Default::default()
                };
                let signature = Signature::new(U256::from(i + 1), U256::from(7), false);
                signature
                    .recover_address_from_prehash(&tx.signature_hash())
                    .ok()?;
                let signed = TransactionSigned::new_unhashed(Transaction::Legacy(tx), signature);
                Some(Bytes::from(N42TxEnvelope::Eth(signed).encoded_2718()))
            })
            .take(count as usize)
            .collect()
    }

    fn parent_payload(transactions: Vec<Bytes>) -> ExecutionData {
        ExecutionData {
            payload: ExecutionPayload::V1(ExecutionPayloadV1 {
                parent_hash: GRANDPARENT,
                fee_recipient: Address::repeat_byte(0xbe),
                state_root: B256::ZERO,
                receipts_root: B256::ZERO,
                logs_bloom: Default::default(),
                prev_randao: B256::ZERO,
                block_number: 9,
                gas_limit: 480_000_000,
                gas_used: 21_000,
                timestamp: 1_700_000_000,
                extra_data: Bytes::new(),
                base_fee_per_gas: U256::from(7),
                block_hash: PARENT,
                transactions,
            }),
            sidecar: ExecutionPayloadSidecar::none(),
        }
    }

    /// An output in which every sender of `list` has funds and nonce 1; the
    /// grandparent's state holds none of them.
    fn parent_output(list: &[Bytes]) -> BlockExecutionOutput<Receipt> {
        let (_, senders) = config().recover_raw_transactions(list).unwrap();
        let mut output = BlockExecutionOutput::<Receipt>::default();
        for sender in senders {
            let info = AccountInfo {
                nonce: 1,
                ..AccountInfo::empty().with_balance(U256::from(FUNDS))
            };
            output.state.state.insert(
                sender,
                BundleAccount::new(
                    None,
                    Some(info),
                    Default::default(),
                    AccountStatus::InMemoryChange,
                ),
            );
        }
        output
    }

    fn preparer() -> RecoverAhead {
        let provider = MockEthProvider::default();
        RecoverAhead::new(config(), 2)
            .unwrap()
            .with_runs(Arc::new(move |hash| {
                (hash == GRANDPARENT)
                    .then(|| provider.state_by_block_hash(hash).ok())
                    .flatten()
            }))
    }

    /// Offers `list` and waits until it is prepared.
    fn offer(ahead: &RecoverAhead, list: &[Bytes]) {
        let offered = list.to_vec();
        ahead.offer(Box::new(move || Some(offered)));
        let started = Instant::now();
        while !ahead.holds_list() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "nothing prepared"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A list and its parent filed here, in either order.
    fn started(list: &[Bytes], list_first: bool) -> RecoverAhead {
        let ahead = preparer();
        let (payload, output) = (parent_payload(transfers(0, 3)), parent_output(list));
        if list_first {
            offer(&ahead, list);
            ahead.file_parent(&payload, &output);
        } else {
            ahead.file_parent(&payload, &output);
            offer(&ahead, list);
        }
        ahead
    }

    fn take(ahead: &RecoverAhead, list: &[Bytes]) -> Option<RunAhead> {
        ahead.take(list).expect("the list is the block's").run
    }

    #[test]
    fn a_list_runs_on_its_parents_output_whichever_comes_first() {
        let list = transfers(1, 40);
        for list_first in [true, false] {
            let ahead = started(&list, list_first);
            ahead.parent_answered(PARENT, true);
            let run = take(&ahead, &list).expect("started");
            assert!(run.finish(PARENT).is_some(), "list first: {list_first}");
        }
    }

    #[test]
    fn a_run_is_dropped_unless_the_engine_took_that_output() {
        let list = transfers(1, 20);
        // No answer yet.
        let ahead = started(&list, true);
        assert!(
            take(&ahead, &list)
                .expect("started")
                .finish(PARENT)
                .is_none()
        );
        // Another block's answer is not this one's.
        let ahead = started(&list, true);
        ahead.parent_answered(B256::repeat_byte(1), true);
        assert!(
            take(&ahead, &list)
                .expect("started")
                .finish(PARENT)
                .is_none()
        );
        // Refused: also when the engine then takes the block on its own.
        let ahead = started(&list, true);
        ahead.parent_answered(PARENT, false);
        ahead.parent_answered(PARENT, true);
        assert!(
            take(&ahead, &list).is_none(),
            "nothing left of a refused parent"
        );
        // Refused after the block's import took the run.
        let ahead = started(&list, true);
        let run = take(&ahead, &list).expect("started");
        ahead.parent_answered(PARENT, false);
        assert!(run.finish(PARENT).is_none());
    }

    #[test]
    fn a_run_is_dropped_for_a_block_on_another_parent() {
        let list = transfers(1, 20);
        let ahead = started(&list, true);
        ahead.parent_answered(PARENT, true);
        let run = take(&ahead, &list).expect("started");
        assert!(run.finish(B256::repeat_byte(0xab)).is_none());
    }

    #[test]
    fn a_run_goes_with_its_list_and_with_its_parent() {
        let list = transfers(1, 20);
        let cancelled = |ahead: &RecoverAhead| ahead.run_cancelled().expect("a run is held");
        // The view changed.
        let ahead = started(&list, true);
        let flag = cancelled(&ahead);
        ahead.clear();
        assert!(flag.load(Ordering::Relaxed));
        assert!(ahead.take(&list).is_none());
        // Another list came.
        let ahead = started(&list, true);
        let flag = cancelled(&ahead);
        offer(&ahead, &transfers(1, 21));
        assert!(flag.load(Ordering::Relaxed));
        assert!(ahead.take(&list).is_none());
        // Another block was executed here.
        let ahead = started(&list, true);
        let flag = cancelled(&ahead);
        let mut sibling = parent_payload(transfers(0, 4));
        if let ExecutionPayload::V1(v1) = &mut sibling.payload {
            v1.block_hash = B256::repeat_byte(0xac);
        }
        ahead.file_parent(&sibling, &parent_output(&list));
        assert!(flag.load(Ordering::Relaxed));
        ahead.parent_answered(PARENT, true);
        ahead.parent_answered(B256::repeat_byte(0xac), true);
        assert!(
            take(&ahead, &list)
                .expect("run on the sibling")
                .finish(PARENT)
                .is_none()
        );
    }

    #[test]
    fn a_block_of_other_transactions_gets_no_run() {
        let list = transfers(1, 20);
        let ahead = started(&list, true);
        ahead.parent_answered(PARENT, true);
        let mut other = list.clone();
        other.swap(4, 5);
        assert!(ahead.take(&other).is_none());
    }

    #[test]
    fn a_list_is_not_run_on_its_own_block() {
        let list = transfers(1, 20);
        let ahead = preparer();
        ahead.file_parent(&parent_payload(list.clone()), &parent_output(&list));
        offer(&ahead, &list);
        assert!(take(&ahead, &list).is_none());
    }

    #[test]
    fn a_run_without_the_grandparents_state_is_not_made() {
        let list = transfers(1, 20);
        let ahead = RecoverAhead::new(config(), 2)
            .unwrap()
            .with_runs(Arc::new(|_| None));
        offer(&ahead, &list);
        ahead.file_parent(&parent_payload(transfers(0, 3)), &parent_output(&list));
        ahead.parent_answered(PARENT, true);
        assert!(
            take(&ahead, &list)
                .expect("started")
                .finish(PARENT)
                .is_none()
        );
    }
}
