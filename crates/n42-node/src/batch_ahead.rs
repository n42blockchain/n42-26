//! Track B data ahead of the block (`N42_TB_BATCH_AHEAD=1`, perf, default
//! off; design note `DESIGN-TB-DATA-AHEAD-20261216.md`, first form (b)).
//!
//! Plain secp256k1 batches reach every validator before the block that
//! carries them. The admitting node pools a batch as before and also keeps it
//! as a frame. Every other node gets the same batch as a hold batch: it
//! decodes it, recovers every sender itself (x8 kernel, libsecp256k1 for the
//! lanes it leaves), and keeps it as a frame. It never pools it. The frame's
//! root is `frame_root` over the transaction hashes this node computed from
//! the bytes; a sender filed with a frame comes only from this node's own
//! recovery, so the sender cache's key commits to the signature. A sender
//! named on the wire is never used.
//!
//! A batch any of whose transactions does not decode or recover is dropped
//! whole, counted and logged with the peer. Blocks then travel as frame
//! references (`N42_FRAME_REF_BLOCKS=1`); a follower missing a frame takes
//! the block's full copy and imports it before it votes.

use crate::native_pool::N42PooledTransaction;
use alloy_consensus::transaction::TxHashRef;
use alloy_primitives::{Address, B256, Bytes};
use n42_tx_types::N42TxEnvelope;
use reth_transaction_pool::PoolTransaction;
use std::ops::Range;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Hold batches kept.
pub static HELD_BATCHES: AtomicU64 = AtomicU64::new(0);
/// Transactions in the hold batches kept.
pub static HELD_TXS: AtomicU64 = AtomicU64::new(0);
/// Hold batches dropped: a transaction did not decode or recover.
pub static DROPPED_BATCHES: AtomicU64 = AtomicU64::new(0);
/// Hold batches discarded by the fault switch (`N42_TB_HOLD_DISCARD_EVERY`).
pub static DISCARDED_BATCHES: AtomicU64 = AtomicU64::new(0);
/// Admitted batches the admitting node kept as frames.
pub static KEPT_BATCHES: AtomicU64 = AtomicU64::new(0);
/// Hold batches already held (the same root again).
pub static DUPLICATE_BATCHES: AtomicU64 = AtomicU64::new(0);

/// Whether this node keeps batches as frames (`N42_TB_BATCH_AHEAD=1`, with
/// `N42_BENCH_UNSAFE=1`). The Profile-1 environment allowlist refuses it.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("N42_TB_BATCH_AHEAD").is_ok_and(|v| v == "1")
            && std::env::var("N42_BENCH_UNSAFE").is_ok_and(|v| v == "1")
    })
}

/// Fault switch for the fallback leg: every `N`th hold batch is discarded
/// (`N42_TB_HOLD_DISCARD_EVERY=N`, 0 or unset: none).
fn discard_every() -> u64 {
    static EVERY: OnceLock<u64> = OnceLock::new();
    *EVERY.get_or_init(|| {
        std::env::var("N42_TB_HOLD_DISCARD_EVERY")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

/// Logs the counters at most every 5 seconds.
fn maybe_log_totals() {
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    let now = crate::now_unix_ms();
    let last = LAST_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= 5_000
        && LAST_MS.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    {
        log_totals("periodic");
    }
}

/// The counters as one log line.
pub fn log_totals(reason: &str) {
    tracing::info!(
        target: "n42::ingest",
        reason,
        held_batches = HELD_BATCHES.load(Ordering::Relaxed),
        held_txs = HELD_TXS.load(Ordering::Relaxed),
        dropped_batches = DROPPED_BATCHES.load(Ordering::Relaxed),
        discarded_batches = DISCARDED_BATCHES.load(Ordering::Relaxed),
        duplicate_batches = DUPLICATE_BATCHES.load(Ordering::Relaxed),
        kept_batches = KEPT_BATCHES.load(Ordering::Relaxed),
        "N42_TB_BATCH_AHEAD: totals"
    );
}

/// What a hold batch gives: each transaction with its own hash and the
/// sender this node recovered, or `None` when one of them fails.
pub fn recover_batch(transactions: &[&[u8]]) -> Option<(Vec<B256>, Vec<Address>)> {
    let decoded: Vec<N42TxEnvelope> = transactions
        .iter()
        .map(|bytes| {
            alloy_eips::eip2718::Decodable2718::decode_2718(&mut &bytes[..]).ok()
        })
        .collect::<Option<_>>()?;
    let senders: Vec<Address> = {
        use rayon::prelude::*;
        decoded
            .par_chunks(n42_secp256k1_x8::KERNEL_BATCH)
            .flat_map_iter(crate::ingest::recover_signers_x8)
            .collect::<Option<_>>()?
    };
    let hashes = decoded.iter().map(|tx| *tx.tx_hash()).collect();
    Some((hashes, senders))
}

/// Holds one batch (`ranges` into `data`; the wire's senders are ignored).
/// Returns the transactions held, 0 when the batch was dropped.
pub fn hold_batch(data: &[u8], ranges: &[(Range<usize>, Address)], peer: &str) -> usize {
    let seen = HELD_BATCHES.load(Ordering::Relaxed)
        + DROPPED_BATCHES.load(Ordering::Relaxed)
        + DISCARDED_BATCHES.load(Ordering::Relaxed)
        + DUPLICATE_BATCHES.load(Ordering::Relaxed)
        + 1;
    maybe_log_totals();
    if discard_every() > 0 && seen.is_multiple_of(discard_every()) {
        DISCARDED_BATCHES.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let slices: Vec<&[u8]> = ranges.iter().map(|(range, _)| &data[range.clone()]).collect();
    let Some((hashes, senders)) = recover_batch(&slices) else {
        DROPPED_BATCHES.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(target: "n42::ingest", peer, txs = ranges.len(),
            "N42_TB_BATCH_AHEAD: hold batch dropped (a transaction did not decode or recover)");
        return 0;
    };
    let count = hashes.len();
    let root = n42_tx_types::frame_root(&hashes);
    let transactions = slices.iter().map(|bytes| Bytes::copy_from_slice(bytes)).collect();
    if n42_tx_types::FrameStore::global().insert_with_senders(root, transactions, hashes, senders) {
        HELD_BATCHES.fetch_add(1, Ordering::Relaxed);
        HELD_TXS.fetch_add(count as u64, Ordering::Relaxed);
    } else {
        DUPLICATE_BATCHES.fetch_add(1, Ordering::Relaxed);
    }
    count
}

/// Keeps a batch the admitting node pooled whole, with the senders its own
/// batch verification recovered, as a frame.
pub fn keep_admitted(
    data: &[u8],
    ranges: &[(Range<usize>, Address)],
    pooled: &[Option<N42PooledTransaction>],
) {
    let (hashes, senders): (Vec<B256>, Vec<Address>) = pooled
        .iter()
        .flatten()
        .map(|tx| (*tx.hash(), tx.sender()))
        .unzip();
    if hashes.len() != ranges.len() {
        return;
    }
    let root = n42_tx_types::frame_root(&hashes);
    let transactions =
        ranges.iter().map(|(range, _)| Bytes::copy_from_slice(&data[range.clone()])).collect();
    if n42_tx_types::FrameStore::global().insert_with_senders(root, transactions, hashes, senders) {
        KEPT_BATCHES.fetch_add(1, Ordering::Relaxed);
    }
    maybe_log_totals();
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::TxLegacy;
    use alloy_eips::eip2718::Encodable2718;

    fn signed(nonce: u64, key: u64) -> (Vec<u8>, Address) {
        use reth_ethereum_primitives::Transaction;
        use reth_testing_utils::generators::sign_tx_with_key_pair;
        use secp256k1::{Keypair, SecretKey};
        let mut secret = [0x42u8; 32];
        secret[24..].copy_from_slice(&key.to_be_bytes());
        let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret).unwrap());
        let sender = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
        let tx = sign_tx_with_key_pair(
            key,
            Transaction::Legacy(TxLegacy {
                chain_id: Some(94),
                nonce,
                gas_price: 7,
                gas_limit: 21_000,
                ..Default::default()
            }),
        );
        (N42TxEnvelope::from(tx).encoded_2718(), sender)
    }

    /// Condition 1 (coordinator 12-16): a forwarded batch with one altered
    /// signature byte files no sender for the original transaction's hash,
    /// and every sender filed is the one this node recovered.
    #[test]
    fn altered_signature_files_no_sender_for_the_original_hash() {
        let txs: Vec<(Vec<u8>, Address)> = (0..40).map(|i| signed(i, i % 7)).collect();
        let original_hash = |bytes: &[u8]| {
            let tx: N42TxEnvelope =
                alloy_eips::eip2718::Decodable2718::decode_2718(&mut &bytes[..]).unwrap();
            *tx.tx_hash()
        };
        // The batch as sent, with the last byte of tx 5's signature (s)
        // flipped.
        let mut altered = txs.clone();
        let last = altered[5].0.len() - 1;
        altered[5].0[last] ^= 0x01;
        let slices: Vec<&[u8]> = altered.iter().map(|(b, _)| b.as_slice()).collect();
        match recover_batch(&slices) {
            // The altered signature does not recover: the batch is dropped.
            None => {}
            Some((hashes, senders)) => {
                assert_ne!(hashes[5], original_hash(&txs[5].0));
                assert!(!hashes.contains(&original_hash(&txs[5].0)));
                for (i, (hash, sender)) in hashes.iter().zip(&senders).enumerate() {
                    if i != 5 {
                        assert_eq!(*hash, original_hash(&txs[i].0));
                        assert_eq!(*sender, txs[i].1);
                    }
                }
                // Whatever sender it gives belongs to its own hash, not to
                // the original transaction's sender.
                assert_ne!(senders[5], txs[5].1);
            }
        }
        // The untouched batch recovers every sender as signed.
        let slices: Vec<&[u8]> = txs.iter().map(|(b, _)| b.as_slice()).collect();
        let (hashes, senders) = recover_batch(&slices).expect("valid batch");
        assert_eq!(senders, txs.iter().map(|(_, a)| *a).collect::<Vec<_>>());
        assert_eq!(hashes[5], original_hash(&txs[5].0));
    }
}
