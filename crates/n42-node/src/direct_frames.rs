//! Track B "direct frames" (`N42_TB_DIRECT_FRAMES=1`, perf only, default off;
//! coordinator ruling 2026-12-18 (a)).
//!
//! Plain secp256k1 batches skip the transaction pool on the admitting node.
//! TB21b showed the pool insert serialized across ingest connections at about
//! 5.9 µs per transaction, which capped ingest near 170k tx/s whatever the
//! client did. Here node0 still recovers every sender of a batch (batch
//! verification), checks each sender's nonces against its own next-nonce book
//! (seeded from state on first sight), keeps the batch as a frame and queues
//! it whole in the frame queue the builder already takes native frames from.
//! The builder still executes every transaction (nonce, balance and gas are
//! checked there), so roots and serial replay remain the proof.
//!
//! Conditions (coordinator 12-18):
//! - refused on a Profile-1 genesis and on chain 94 ([`check_allowed`]);
//! - the queue is bounded in transactions ([`max_queued_txs`]) and, through a
//!   per-transaction size cap ([`max_tx_bytes`]), in bytes; a batch that does
//!   not fit is refused whole (ack 0) so the client backs off;
//! - a batch with any nonce out of order for its sender is refused whole;
//! - with the switch on, every plain batch takes this path, never the pool, so
//!   one sender never travels both paths; the leg asserts the pool is empty.

use crate::native_pool::N42PooledTransaction;
use alloy_consensus::Transaction;
use alloy_primitives::{Address, B256};
use reth_transaction_pool::identifier::{SenderId, TransactionId};
use reth_transaction_pool::{PoolTransaction, TransactionOrigin, ValidPoolTransaction};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Batches queued whole.
pub static QUEUED_BATCHES: AtomicU64 = AtomicU64::new(0);
/// Transactions queued.
pub static QUEUED_TXS: AtomicU64 = AtomicU64::new(0);
/// Batches refused because the queue was full.
pub static REFUSED_FULL: AtomicU64 = AtomicU64::new(0);
/// Batches refused for a nonce out of order (or an unreadable state nonce).
pub static REFUSED_NONCE: AtomicU64 = AtomicU64::new(0);
/// Batches refused for a transaction over the size cap, a decode/recover
/// failure, or a duplicate frame.
pub static REFUSED_OTHER: AtomicU64 = AtomicU64::new(0);
/// Transactions acked as accepted that the queue left out (already filed under
/// another frame, or already mined). A leg stands only with this at 0.
pub static NOT_QUEUED_TXS: AtomicU64 = AtomicU64::new(0);

/// Whether plain batches bypass the pool. [`check_allowed`] refuses to start
/// the ingest server when the switch is on without what it needs.
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_TB_DIRECT_FRAMES").is_ok_and(|v| v == "1"))
}

/// What the switch needs, as configured in this process.
#[derive(Clone, Copy, Debug)]
pub struct Requirements {
    /// `N42_FRAME_QUEUE=1` with `N42_FRAME_REF_BLOCKS=1`.
    pub frame_queue: bool,
    /// `N42_TB_BATCH_AHEAD=1`.
    pub batch_ahead: bool,
    /// `N42_INGEST_BATCH_VERIFY=1`: without it a batch's senders are only the
    /// wire's word.
    pub signatures_verified: bool,
    /// The genesis declares an N42 profile (Profile 1).
    pub profile: bool,
}

/// Refuses the switch on chain 94, on a Profile-1 genesis, and without any
/// of its [`Requirements`]. Call only when [`enabled`].
pub fn check_allowed(chain_id: u64, have: Requirements) -> Result<(), String> {
    if chain_id == 94 || have.profile {
        return Err(format!(
            "N42_TB_DIRECT_FRAMES=1 is a perf-only switch and is refused on chain {chain_id} \
             (chain 94 or a Profile-1 genesis)"
        ));
    }
    if !(have.frame_queue && have.batch_ahead && have.signatures_verified) {
        return Err(format!(
            "N42_TB_DIRECT_FRAMES=1 needs N42_FRAME_QUEUE=1, N42_FRAME_REF_BLOCKS=1, \
             N42_TB_BATCH_AHEAD=1 and N42_INGEST_BATCH_VERIFY=1 ({have:?})"
        ));
    }
    Ok(())
}

/// Queue bound in transactions (`N42_TB_DIRECT_MAX_TXS`, default 2,000,000).
pub fn max_queued_txs() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("N42_TB_DIRECT_MAX_TXS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(2_000_000)
    })
}

/// Largest encoded transaction this path takes (`N42_TB_DIRECT_MAX_TX_BYTES`,
/// default 512). With [`max_queued_txs`] it bounds the queue's bytes.
pub fn max_tx_bytes() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("N42_TB_DIRECT_MAX_TX_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(512)
    })
}

/// Each sender's next expected nonce on this path.
fn book() -> &'static Mutex<HashMap<Address, u64>> {
    static BOOK: OnceLock<Mutex<HashMap<Address, u64>>> = OnceLock::new();
    BOOK.get_or_init(Default::default)
}

/// Checks a batch's `(sender, nonce)` pairs, in order, against the book and
/// advances it only when every one is the sender's next nonce. Senders the
/// book has not seen are seeded from `state_nonces`; `None` refuses the batch.
pub fn check_and_advance(
    pairs: &[(Address, u64)],
    state_nonces: impl FnOnce(&[Address]) -> Option<HashMap<Address, u64>>,
) -> bool {
    let asked = std::time::Instant::now();
    let mut book = book().lock().unwrap_or_else(PoisonError::into_inner);
    crate::ingest::record_phase("nonce_wait", asked.elapsed());
    let mut unseen: Vec<Address> = pairs
        .iter()
        .map(|(sender, _)| *sender)
        .filter(|sender| !book.contains_key(sender))
        .collect();
    unseen.sort_unstable();
    unseen.dedup();
    let seeded = if unseen.is_empty() {
        HashMap::new()
    } else {
        match state_nonces(&unseen) {
            Some(nonces) if unseen.iter().all(|s| nonces.contains_key(s)) => nonces,
            _ => return false,
        }
    };
    let mut next: HashMap<Address, u64> = HashMap::new();
    for (sender, nonce) in pairs {
        let expected = next
            .get(sender)
            .or_else(|| book.get(sender))
            .or_else(|| seeded.get(sender))
            .copied()
            .expect("every sender is in the book or seeded");
        if *nonce != expected {
            return false;
        }
        next.insert(*sender, expected + 1);
    }
    book.extend(next);
    true
}

/// Queues a kept frame's transactions for the builder, as the native path does.
/// `located`: the places the store's insert gave them; without them they are
/// looked up under the queue lock.
pub fn queue(
    root: B256,
    pooled: Vec<N42PooledTransaction>,
    located: Option<n42_tx_types::Located>,
) -> usize {
    let now = std::time::Instant::now();
    let count = pooled.len();
    let queued = pooled
        .into_iter()
        .map(|transaction| {
            let sender = transaction.sender();
            let nonce = transaction.nonce();
            // The pool's sender numbering is not involved; the id only has to
            // tell senders apart.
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
    let store = n42_tx_types::FrameStore::global();
    let pushed = match located {
        Some(located) => queue.push_located(store, root, queued, located),
        None => queue.push(store, root, queued),
    };
    QUEUED_BATCHES.fetch_add(1, Ordering::Relaxed);
    QUEUED_TXS.fetch_add(pushed as u64, Ordering::Relaxed);
    if pushed < count {
        NOT_QUEUED_TXS.fetch_add((count - pushed) as u64, Ordering::Relaxed);
        tracing::warn!(target: "n42::ingest", %root, count, pushed, "N42_TB_DIRECT_FRAMES: accepted transactions left out of the queue");
    }
    metrics::gauge!("n42_direct_frames_queue_txs").set(queue.pending() as f64);
    count
}

/// One totals line (logged with the ingest stats).
pub fn totals() -> String {
    format!(
        "queued_batches={} queued_txs={} refused_full={} refused_nonce={} refused_other={} not_queued_txs={} queue_pending={}",
        QUEUED_BATCHES.load(Ordering::Relaxed),
        QUEUED_TXS.load(Ordering::Relaxed),
        REFUSED_FULL.load(Ordering::Relaxed),
        REFUSED_NONCE.load(Ordering::Relaxed),
        REFUSED_OTHER.load(Ordering::Relaxed),
        NOT_QUEUED_TXS.load(Ordering::Relaxed),
        crate::frame_queue::FrameQueue::global().pending(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        Address::repeat_byte(n)
    }

    #[test]
    fn the_switch_is_refused_on_chain_94_profile_1_and_without_its_needs() {
        let all = Requirements {
            frame_queue: true,
            batch_ahead: true,
            signatures_verified: true,
            profile: false,
        };
        assert!(check_allowed(941_050, all).is_ok());
        assert!(check_allowed(94, all).is_err());
        assert!(
            check_allowed(
                941_050,
                Requirements {
                    profile: true,
                    ..all
                }
            )
            .is_err()
        );
        assert!(
            check_allowed(
                941_050,
                Requirements {
                    frame_queue: false,
                    ..all
                }
            )
            .is_err()
        );
        assert!(
            check_allowed(
                941_050,
                Requirements {
                    batch_ahead: false,
                    ..all
                }
            )
            .is_err()
        );
        assert!(
            check_allowed(
                941_050,
                Requirements {
                    signatures_verified: false,
                    ..all
                }
            )
            .is_err()
        );
    }

    #[test]
    fn a_batch_advances_only_when_every_nonce_is_next() {
        // Senders 1 and 2 start at state nonces 5 and 0.
        let state = |senders: &[Address]| {
            Some(
                senders
                    .iter()
                    .map(|s| (*s, if *s == addr(1) { 5 } else { 0 }))
                    .collect(),
            )
        };
        assert!(check_and_advance(
            &[(addr(1), 5), (addr(2), 0), (addr(1), 6)],
            state
        ));
        // A gap for sender 1 (expects 7) refuses the whole batch, sender 2's
        // valid nonce included, and the book does not move.
        assert!(!check_and_advance(&[(addr(2), 1), (addr(1), 8)], |_| None));
        assert!(check_and_advance(&[(addr(2), 1), (addr(1), 7)], |_| None));
        // A repeat is out of order too.
        assert!(!check_and_advance(&[(addr(1), 7)], |_| None));
        // An unseen sender whose state nonce cannot be read refuses the batch.
        assert!(!check_and_advance(&[(addr(3), 0)], |_| None));
    }
}
