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

use alloy_primitives::{Address, Bytes};
use n42_consensus_service::el::TransactionsAhead;
use n42_execution::N42EvmConfig;
use n42_tx_types::N42TxEnvelope;
use rayon::prelude::*;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Threads preparing a list (`N42_BODY_AHEAD_THREADS`).
const DEFAULT_THREADS: usize = 4;
/// Niceness of those threads.
const NICE: i32 = 10;

struct Prepared {
    raw: Vec<Bytes>,
    transactions: Vec<N42TxEnvelope>,
    senders: Vec<Address>,
}

#[derive(Default)]
struct Slot {
    /// Counts the lists offered and dropped: work begun for an older one
    /// files nothing.
    generation: u64,
    prepared: Option<Prepared>,
}

/// Holds at most one prepared transaction list.
#[derive(Clone)]
pub struct RecoverAhead {
    config: N42EvmConfig,
    pool: Arc<rayon::ThreadPool>,
    slot: Arc<Mutex<Slot>>,
}

impl std::fmt::Debug for RecoverAhead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecoverAhead").finish_non_exhaustive()
    }
}

fn lock(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lower_priority() {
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
        })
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
            (slot.generation, slot.prepared.take())
        };
        let (slot, config) = (self.slot.clone(), self.config.clone());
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
                slot.prepared = Some(Prepared {
                    raw,
                    transactions,
                    senders,
                });
            }
        });
    }

    /// Forgets the list held and the one being prepared.
    pub fn clear(&self) {
        let held = {
            let mut slot = lock(&self.slot);
            slot.generation += 1;
            slot.prepared.take()
        };
        if held.is_some() {
            metrics::counter!("n42_body_ahead_total", "outcome" => "dropped").increment(1);
            self.pool.spawn(move || drop(held));
        }
    }

    /// The prepared form of `raw`, when the list held is exactly `raw`. A
    /// list for another block stays: that block's import may still come.
    pub fn take(&self, raw: &[Bytes]) -> Option<(Vec<N42TxEnvelope>, Vec<Address>)> {
        let held = {
            let mut slot = lock(&self.slot);
            let like = slot.prepared.as_ref().is_some_and(|held| {
                held.raw.len() == raw.len()
                    && held.raw.first() == raw.first()
                    && held.raw.last() == raw.last()
            });
            if like { slot.prepared.take() } else { None }
        };
        let held = held.filter(|held| held.raw.par_iter().zip(raw).all(|(held, raw)| held == raw));
        let outcome = if held.is_some() { "used" } else { "unused" };
        metrics::counter!("n42_body_ahead_total", "outcome" => outcome).increment(1);
        let Prepared {
            raw,
            transactions,
            senders,
        } = held?;
        self.pool.spawn(move || drop(raw));
        Some((transactions, senders))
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
        let (transactions, senders) = ahead.take(&raw).expect("the list is the block's");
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
