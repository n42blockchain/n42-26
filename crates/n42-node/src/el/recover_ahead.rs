//! The coming block's transactions decoded, and their senders recovered,
//! before the block arrives (D1a: perf, `N42_BODY_AHEAD=1`, default off).
//!
//! The coming leader names the transactions of a block it has built but may
//! not propose yet. This node prepares them on a small pool of its own at a
//! low priority, so the import under way keeps the shared pool. What is
//! prepared is a hint: a block's import takes it only when its transactions
//! are the block's, byte for byte, and otherwise recovers the block as
//! usual. The senders come from the same recovery the import runs. One list
//! is held at a time.

use super::{
    follower_import::OpenState,
    import_ahead::{FiledParent, RunAhead},
};
use alloy_primitives::{Address, B256, Bytes};
use alloy_rpc_types_engine::ExecutionData;
use n42_consensus_service::el::TransactionsAhead;
use n42_execution::N42EvmConfig;
use n42_tx_types::{N42TxEnvelope, Receipt};
use rayon::prelude::*;
use reth_execution_types::BlockExecutionOutput;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Threads preparing a list (`N42_BODY_AHEAD_THREADS`).
const DEFAULT_THREADS: usize = 4;
/// Niceness of those threads.
const NICE: i32 = 10;

/// A list with its transactions decoded and their senders.
pub(super) struct Prepared {
    pub(super) raw: Vec<Bytes>,
    pub(super) transactions: Vec<N42TxEnvelope>,
    pub(super) senders: Vec<Address>,
}

/// What an import takes: the block's prepared list and, when its batches
/// were started ahead, their run.
pub(super) struct Taken {
    pub(super) list: Arc<Prepared>,
    pub(super) run: Option<RunAhead>,
}

#[derive(Default)]
struct Slot {
    /// Counts the lists offered and dropped: work begun for an older one
    /// files nothing.
    generation: u64,
    prepared: Option<Arc<Prepared>>,
    /// The last block executed here ahead of the engine, for its child's run
    /// (`N42_IMPORT_AHEAD=1`).
    parent: Option<Arc<FiledParent>>,
    /// `prepared`'s run on `parent`.
    run: Option<RunAhead>,
}

impl Slot {
    /// Takes the run out and stops it at once: freeing it may wait for the
    /// pool, its threads must not work on meanwhile.
    fn cancel_run(&mut self) -> Option<RunAhead> {
        self.run.take().inspect(RunAhead::cancel)
    }
}

/// Holds at most one prepared transaction list.
#[derive(Clone)]
pub struct RecoverAhead {
    config: N42EvmConfig,
    pool: Arc<rayon::ThreadPool>,
    slot: Arc<Mutex<Slot>>,
    /// Opens a block's state: set when lists are run ahead too.
    open: Option<Arc<OpenState>>,
}

impl std::fmt::Debug for RecoverAhead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecoverAhead").finish_non_exhaustive()
    }
}

fn lock(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn lower_priority() {
    // On Linux the priority set for "process 0" is the calling thread's.
    // SAFETY: setpriority takes integers only and touches no memory of ours.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, NICE) } != 0 {
        tracing::warn!(target: "n42::el", "body-ahead worker keeps its priority");
    }
}

impl RecoverAhead {
    /// A preparer over `config`, the import's own configuration.
    pub fn new(config: N42EvmConfig, threads: usize) -> Option<Self> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.clamp(1, 16))
            .thread_name(|index| format!("body-ahead-{index}"))
            .start_handler(|_| lower_priority())
            .build()
            .inspect_err(|error| {
                tracing::warn!(target: "n42::el", %error, "no body-ahead pool; blocks are recovered on arrival");
            })
            .ok()?;
        Some(Self {
            config,
            pool: Arc::new(pool),
            slot: Arc::default(),
            open: None,
        })
    }

    /// Also runs each list on its parent's output, reading states through
    /// `open`.
    pub(super) fn with_runs(mut self, open: Arc<OpenState>) -> Self {
        self.open = Some(open);
        self
    }

    /// Starts the held list's run once its parent's output is here too.
    fn start_run(config: &N42EvmConfig, open: Option<&Arc<OpenState>>, slot: &mut Slot) {
        if slot.run.is_none()
            && let (Some(open), Some(list), Some(parent)) = (open, &slot.prepared, &slot.parent)
        {
            slot.run = RunAhead::start(config, open, parent, list);
        }
    }

    /// Keeps the accounts of `payload`, executed here into `output`, for its
    /// child's run. In place of the block kept before, whose run is dropped.
    pub(super) fn file_parent(
        &self,
        payload: &ExecutionData,
        output: &BlockExecutionOutput<Receipt>,
    ) {
        if self.open.is_none() {
            return;
        }
        let started = std::time::Instant::now();
        let Some(parent) = FiledParent::new(&self.config, payload, output) else {
            return;
        };
        metrics::histogram!("n42_import_ahead_copy_ms")
            .record(started.elapsed().as_secs_f64() * 1_000.0);
        let old = {
            let mut slot = lock(&self.slot);
            let old = (slot.parent.replace(Arc::new(parent)), slot.cancel_run());
            Self::start_run(&self.config, self.open.as_ref(), &mut slot);
            old
        };
        self.pool.spawn(move || drop(old));
    }

    /// The engine's answer to the first submission of block `hash` with the
    /// output filed for it. Anything but VALID drops the copy of that output
    /// and what was run on it.
    pub(super) fn parent_answered(&self, hash: B256, valid: bool) {
        let old = {
            let mut slot = lock(&self.slot);
            match &slot.parent {
                Some(parent) if parent.hash() == hash => {
                    if valid {
                        parent.accept();
                        return;
                    }
                }
                _ => return,
            }
            (slot.parent.take(), slot.cancel_run())
        };
        self.pool.spawn(move || drop(old));
    }

    /// [`Self::new`] when `N42_BODY_AHEAD=1` applies.
    pub fn configured(config: N42EvmConfig) -> Option<Self> {
        if !n42_consensus_service::el::body_ahead_enabled() {
            return None;
        }
        let threads = std::env::var("N42_BODY_AHEAD_THREADS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_THREADS);
        Self::new(config, threads)
    }

    /// Prepares `list` in the background, in place of any list held.
    pub fn offer(&self, list: TransactionsAhead) {
        let (generation, replaced) = {
            let mut slot = lock(&self.slot);
            slot.generation += 1;
            (slot.generation, (slot.prepared.take(), slot.cancel_run()))
        };
        let (slot, config) = (self.slot.clone(), self.config.clone());
        let open = self.open.clone();
        self.pool.spawn(move || {
            drop(replaced);
            let current = || lock(&slot).generation == generation;
            if !current() {
                return;
            }
            let started = std::time::Instant::now();
            let Some(raw) = list() else {
                return;
            };
            if raw.is_empty() || !current() {
                return;
            }
            // A transaction that fails here fails the block's own recovery
            // too, where the engine reports it.
            let Ok((transactions, senders)) = config.recover_raw_transactions(&raw) else {
                metrics::counter!("n42_body_ahead_total", "outcome" => "unrecoverable")
                    .increment(1);
                return;
            };
            let ms = started.elapsed().as_secs_f64() * 1_000.0;
            metrics::histogram!("n42_body_ahead_prepare_ms").record(ms);
            tracing::info!(
                target: "n42::el",
                txs = raw.len(),
                prepare_ms = ms,
                "N42_BODY_AHEAD: transactions prepared before their block"
            );
            let mut slot = lock(&slot);
            if slot.generation == generation {
                slot.prepared = Some(Arc::new(Prepared {
                    raw,
                    transactions,
                    senders,
                }));
                Self::start_run(&config, open.as_ref(), &mut slot);
            }
        });
    }

    /// Forgets the list held and the one being prepared.
    pub fn clear(&self) {
        let held = {
            let mut slot = lock(&self.slot);
            slot.generation += 1;
            (slot.prepared.take(), slot.cancel_run())
        };
        if held.0.is_some() {
            metrics::counter!("n42_body_ahead_total", "outcome" => "dropped").increment(1);
            self.pool.spawn(move || drop(held));
        }
    }

    /// The prepared form of `raw`, when the list held is exactly `raw`. A
    /// list for another block stays: that block's import may still come.
    pub(super) fn take(&self, raw: &[Bytes]) -> Option<Taken> {
        let held = {
            let mut slot = lock(&self.slot);
            let like = slot.prepared.as_ref().is_some_and(|held| {
                held.raw.len() == raw.len()
                    && held.raw.first() == raw.first()
                    && held.raw.last() == raw.last()
            });
            if like {
                let run = slot.run.take();
                slot.prepared.take().map(|list| Taken { list, run })
            } else {
                None
            }
        };
        let held = held.filter(|held| {
            held.list
                .raw
                .par_iter()
                .zip(raw)
                .all(|(held, raw)| held == raw)
        });
        let outcome = if held.is_some() { "used" } else { "unused" };
        metrics::counter!("n42_body_ahead_total", "outcome" => outcome).increment(1);
        held
    }

    #[cfg(test)]
    pub(super) fn holds_list(&self) -> bool {
        lock(&self.slot).prepared.is_some()
    }

    #[cfg(test)]
    pub(super) fn run_cancelled(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        lock(&self.slot).run.as_ref().map(RunAhead::cancel_flag)
    }

    /// Frees a list off the import's thread.
    pub(super) fn retire(&self, list: Arc<Prepared>) {
        self.pool.spawn(move || drop(list));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{SignableTransaction, TxLegacy, transaction::TxHashRef};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Signature, U256};
    use reth_ethereum_primitives::{Transaction, TransactionSigned};
    use std::time::{Duration, Instant};

    /// Transfers under arbitrary signatures that recover to some sender.
    fn transactions(first: u64, count: u64) -> Vec<Bytes> {
        (first..)
            .filter_map(|nonce| {
                let tx = TxLegacy {
                    nonce,
                    gas_limit: 21_000,
                    ..Default::default()
                };
                let signature = Signature::new(U256::from(nonce + 1), U256::from(7), false);
                signature
                    .recover_address_from_prehash(&tx.signature_hash())
                    .ok()?;
                let signed = TransactionSigned::new_unhashed(Transaction::Legacy(tx), signature);
                Some(Bytes::from(N42TxEnvelope::Eth(signed).encoded_2718()))
            })
            .take(count as usize)
            .collect()
    }

    fn preparer() -> RecoverAhead {
        let config = N42EvmConfig::new(n42_chainspec::n42_dev_chainspec());
        RecoverAhead::new(config, 2).unwrap()
    }

    fn wait_prepared(ahead: &RecoverAhead) {
        let started = Instant::now();
        while lock(&ahead.slot).prepared.is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "nothing prepared"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Runs behind everything queued on the pool so far.
    fn settle(ahead: &RecoverAhead) {
        ahead.pool.broadcast(|_| ());
        std::thread::sleep(Duration::from_millis(50));
        ahead.pool.broadcast(|_| ());
    }

    #[test]
    fn a_matching_list_gives_what_the_import_would_recover_once() {
        let ahead = preparer();
        let raw = transactions(0, 300);
        let offered = raw.clone();
        ahead.offer(Box::new(move || Some(offered)));
        wait_prepared(&ahead);
        let taken = ahead.take(&raw).expect("the list is the block's");
        assert!(taken.run.is_none(), "lists are not run without the switch");
        let (transactions, senders) = (&taken.list.transactions, taken.list.senders.clone());
        let (expected, expected_senders) = ahead.config.recover_raw_transactions(&raw).unwrap();
        assert_eq!(senders, expected_senders);
        assert!(
            transactions
                .iter()
                .map(TxHashRef::tx_hash)
                .eq(expected.iter().map(TxHashRef::tx_hash))
        );
        assert!(ahead.take(&raw).is_none(), "taken once");
    }

    #[test]
    fn a_list_for_another_block_is_not_used_and_waits_for_its_own() {
        let ahead = preparer();
        let (next, current) = (transactions(500, 100), transactions(0, 100));
        let offered = next.clone();
        ahead.offer(Box::new(move || Some(offered)));
        wait_prepared(&ahead);
        assert!(
            ahead.take(&current).is_none(),
            "the parent's import comes first"
        );
        assert!(ahead.take(&next[..99]).is_none());
        assert!(ahead.take(&next).is_some());
    }

    #[test]
    fn a_list_differing_only_inside_is_refused() {
        let ahead = preparer();
        let block = transactions(0, 100);
        let mut hostile = block.clone();
        hostile.swap(40, 41);
        ahead.offer(Box::new(move || Some(hostile)));
        wait_prepared(&ahead);
        assert!(ahead.take(&block).is_none());
    }

    #[test]
    fn a_hostile_list_files_nothing() {
        let ahead = preparer();
        let block = transactions(0, 10);
        let mut broken = block.clone();
        broken[5] = Bytes::from_static(&[0xff, 0x00]);
        for list in [None, Some(Vec::new()), Some(broken)] {
            ahead.offer(Box::new(move || list));
            settle(&ahead);
            assert!(lock(&ahead.slot).prepared.is_none());
        }
        assert!(ahead.take(&block).is_none());
    }

    #[test]
    fn a_late_list_is_not_waited_for_and_a_dropped_one_files_nothing() {
        let ahead = preparer();
        let raw = transactions(0, 10);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let offered = raw.clone();
        ahead.offer(Box::new(move || {
            let _ = held.recv();
            Some(offered)
        }));
        let asked = Instant::now();
        assert!(ahead.take(&raw).is_none(), "still being prepared");
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "the import does not wait"
        );
        ahead.clear();
        release.send(()).unwrap();
        settle(&ahead);
        assert!(
            lock(&ahead.slot).prepared.is_none(),
            "dropped at the view change"
        );
    }

    #[test]
    fn a_newer_list_replaces_the_held_one() {
        let ahead = preparer();
        let (old, new) = (transactions(0, 20), transactions(100, 20));
        for list in [old.clone(), new.clone()] {
            ahead.offer(Box::new(move || Some(list)));
            wait_prepared(&ahead);
        }
        assert!(ahead.take(&old).is_none());
        assert!(ahead.take(&new).is_some());
    }
}
