//! X1 differential (perf branch): the x8 batch recovery the batch-verify ingest
//! uses with `N42_SECP_X8=1` against this node's current recovery
//! (`N42TxEnvelope::recover_signer`), item by item, including rejections.
//!
//! `N42_X8_DIFF_ITEMS` (default 1,000,000) random items plus an edge grid.
//! Run: `cargo test --release -p n42-node --test secp_x8_differential -- --ignored --nocapture`.

use alloy_consensus::transaction::SignerRecoverable;
use alloy_consensus::{EthereumTxEnvelope, Signed, TxEip1559, TxLegacy};
use alloy_primitives::{Address, Bytes, Signature, TxKind, U256};
use n42_node::ingest::recover_signers_x8;
use n42_tx_types::N42TxEnvelope;
use rayon::prelude::*;

const N: &str = "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141";
const P: &str = "fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f";

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn u256(&mut self) -> U256 {
        U256::from_limbs([self.next(), self.next(), self.next(), self.next()])
    }
}

fn hex_u256(s: &str) -> U256 {
    U256::from_str_radix(s, 16).unwrap()
}

/// A transaction of a kind chosen by `rng`, carrying the signature (r, s, v).
fn tx(rng: &mut Rng, r: U256, s: U256, v: bool) -> N42TxEnvelope {
    let sig = Signature::new(r, s, v);
    let to = TxKind::Call(Address::from_word(rng.u256().into()));
    let kind = rng.next() % 3;
    let env = match kind {
        0 => EthereumTxEnvelope::Eip1559(Signed::new_unhashed(
            TxEip1559 {
                chain_id: 4242,
                nonce: rng.next() % 1000,
                gas_limit: 21_000,
                max_fee_per_gas: 1_000_000_000,
                max_priority_fee_per_gas: 1,
                to,
                value: U256::from(rng.next() % 1000),
                ..Default::default()
            },
            sig,
        )),
        _ => EthereumTxEnvelope::Legacy(Signed::new_unhashed(
            TxLegacy {
                // Pre-EIP-155 legacy too.
                chain_id: if kind == 1 { Some(4242) } else { None },
                nonce: rng.next() % 1000,
                gas_price: 1_000_000_000,
                gas_limit: 21_000,
                to,
                value: U256::from(rng.next() % 1000),
                input: Bytes::new(),
            },
            sig,
        )),
    };
    N42TxEnvelope::Eth(env)
}

fn compare(txs: &[N42TxEnvelope]) -> (usize, usize, usize) {
    let mismatches: usize = txs
        .par_chunks(64)
        .map(|chunk| {
            let got = recover_signers_x8(chunk);
            chunk
                .iter()
                .zip(got)
                .filter(|(tx, got)| tx.recover_signer().ok() != *got)
                .count()
        })
        .sum();
    let recovered = txs
        .par_iter()
        .filter(|tx| tx.recover_signer().is_ok())
        .count();
    (txs.len(), recovered, mismatches)
}

#[test]
#[ignore = "X1 differential, run explicitly in release"]
fn x8_recovery_equals_recover_signer() {
    let n = hex_u256(N);
    let p = hex_u256(P);
    let half = n >> 1;
    eprintln!("x8 kernel available: {}", n42_secp256k1_x8::x8_supported());

    // Edge grid: every (r, s) pair of the edge values, both parities, at every
    // position of a 64-lane chunk among valid-looking lanes.
    let edges = [
        U256::ZERO,
        U256::from(1),
        U256::from(2),
        half,
        half + U256::from(1),
        n - U256::from(1),
        n,
        n + U256::from(1),
        p - U256::from(1),
        p,
        p + U256::from(1),
        U256::MAX,
    ];
    let mut rng = Rng(42);
    let mut grid = Vec::new();
    for &r in &edges {
        for &s in &edges {
            for v in [false, true] {
                for pos in [0usize, 7, 31, 63] {
                    let mut chunk: Vec<N42TxEnvelope> = (0..64)
                        .map(|_| {
                            let (r, s, v) =
                                (rng.u256() % n, rng.u256() % half, rng.next() & 1 == 1);
                            tx(&mut rng, r, s, v)
                        })
                        .collect();
                    chunk[pos] = tx(&mut rng, r, s, v);
                    grid.extend(chunk);
                }
            }
        }
    }
    let (items, ok, bad) = compare(&grid);
    eprintln!("edge grid: items={items} recovered={ok} mismatches={bad}");
    assert_eq!(bad, 0, "edge grid mismatches");

    let total: usize = std::env::var("N42_X8_DIFF_ITEMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);
    let mut done = 0usize;
    let mut seed = 7u64;
    let (mut all_ok, mut all_bad) = (0usize, 0usize);
    while done < total {
        let batch = (total - done).min(250_000);
        seed += 1;
        let txs: Vec<N42TxEnvelope> = (0..batch)
            .into_par_iter()
            .map(|i| {
                let mut rng = Rng(seed.wrapping_mul(1_000_003).wrapping_add(i as u64));
                let mode = rng.next() % 10;
                let (r, s) = match mode {
                    // Kernel path: r below n, low s.
                    0..=6 => (rng.u256() % n, rng.u256() % half),
                    // High s (EIP-2 rejection, unchecked would recover).
                    7 => (
                        rng.u256() % n,
                        half + U256::from(1) + rng.u256() % (n - half - U256::from(1)),
                    ),
                    // Any 256-bit r and s.
                    _ => (rng.u256(), rng.u256()),
                };
                let v = rng.next() & 1 == 1;
                tx(&mut rng, r, s, v)
            })
            .collect();
        let (_, ok, bad) = compare(&txs);
        all_ok += ok;
        all_bad += bad;
        done += batch;
    }
    eprintln!("random: items={done} recovered={all_ok} mismatches={all_bad}");
    assert_eq!(all_bad, 0, "random mismatches");
}
