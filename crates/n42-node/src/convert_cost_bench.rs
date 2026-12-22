//! Where the engine's `payload-convert` thread spends its time on a full
//! block of transfers under the live gov5 H2 header: the conversion of the
//! payload and the pre-execution checks, whole and by stage, with the
//! transactions root filed and not, and in each `N42_PAYLOAD_CONVERT` mode.
//!
//! Raw transactions are timed as slices of one buffer, as a block decoded
//! from the network has them, and as buffers of their own.
//! `N42_CONVERT_BENCH_TXS` (190,000), `N42_CONVERT_BENCH_ROUNDS` (15),
//! `N42_CONVERT_BENCH_TYPE` (0: legacy, 2: EIP-1559).
//!
//! `cargo test --release -p n42-node --lib convert_cost -- --ignored --nocapture`

use crate::payload_convert::{
    self, Mode,
    tests::{cancun, native_payload, parent, transfer, validator},
};
use alloy_consensus::{Transaction, TxType};
use alloy_eips::Decodable2718;
use alloy_primitives::{B256, Bytes};
use alloy_rpc_types_engine::ExecutionData;
use n42_consensus::{N42Consensus, N42HeaderProfile};
use n42_tx_types::{Block, N42TxEnvelope};
use rayon::prelude::*;
use reth_consensus::{Consensus, HeaderValidator};
use reth_evm::payload_cache;
use reth_primitives_traits::SealedHeader;
use std::{hint::black_box, sync::Arc, time::Instant};

fn var(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Milliseconds of each stage, one entry a round, in the order first seen.
#[derive(Default)]
struct Stages(Vec<(&'static str, Vec<f64>)>);

impl Stages {
    fn time<T>(&mut self, name: &'static str, work: impl FnOnce() -> T) -> T {
        let at = Instant::now();
        let out = work();
        let ms = at.elapsed().as_secs_f64() * 1e3;
        match self.0.iter_mut().find(|(held, _)| *held == name) {
            Some((_, times)) => times.push(ms),
            None => self.0.push((name, vec![ms])),
        }
        out
    }

    fn print(self, label: &str) {
        for (name, mut times) in self.0 {
            times.sort_by(f64::total_cmp);
            println!(
                "CONVERT_COST {label:<9} {name:<52} median {:7.2} ms  min {:7.2}  max {:7.2}",
                times[times.len() / 2],
                times[0],
                times[times.len() - 1],
            );
        }
    }
}

/// `payload` with its transactions copied into one buffer they share.
fn shared(payload: &ExecutionData) -> ExecutionData {
    let mut out = payload.clone();
    let buffer = Bytes::from(payload.payload.transactions().concat());
    let mut at = 0;
    for tx in out.payload.transactions_mut() {
        let end = at + tx.len();
        *tx = buffer.slice(at..end);
        at = end;
    }
    out
}

#[test]
#[ignore = "timing run, not a check"]
fn convert_cost_of_a_full_block() {
    let count = var("N42_CONVERT_BENCH_TXS", 190_000);
    let rounds = var("N42_CONVERT_BENCH_ROUNDS", 15) as usize;
    let ty = if var("N42_CONVERT_BENCH_TYPE", 0) == 2 {
        TxType::Eip1559
    } else {
        TxType::Legacy
    };
    let parent = parent();
    let transactions: Vec<_> = (0..count)
        .into_par_iter()
        .map(|n| transfer(ty, n))
        .collect();
    let separate = native_payload(transactions, &parent);
    let bytes: usize = separate
        .payload
        .transactions()
        .iter()
        .map(|tx| tx.len())
        .sum();
    println!(
        "CONVERT_COST {count} {ty:?} transfers, {bytes} bytes, {} bytes a decoded one, {} rayon threads, {rounds} rounds",
        std::mem::size_of::<N42TxEnvelope>(),
        rayon::current_num_threads(),
    );
    let validator = validator(cancun());
    let consensus =
        N42Consensus::new(Arc::new(cancun())).with_header_profile(N42HeaderProfile::Gov5H2);
    let parent = SealedHeader::seal_slow(parent);
    let shared = shared(&separate);

    for (label, payload) in [("shared", &shared), ("separate", &separate)] {
        let hash = payload.block_hash();
        let raw = payload.payload.transactions();
        let root = alloy_consensus::proofs::ordered_trie_root_encoded(raw);
        let mut stages = Stages::default();
        for round in 0..rounds + 2 {
            // The first two rounds warm the allocator and are not kept.
            if round == 2 {
                stages = Stages::default();
            }
            let input = stages.time("engine thread: payload clone", || payload.clone());
            let clone = stages.time("part: second clone of the payload", || input.clone());
            stages.time("part: drop of a raw list that is not the last", || {
                drop(clone)
            });
            stages.time("part: transactions root", || {
                black_box(alloy_consensus::proofs::ordered_trie_root_encoded(raw))
            });
            // As a block just built has them: each buffer's first copy.
            let fresh: Vec<Bytes> = raw.par_iter().map(|tx| tx.to_vec().into()).collect();
            stages.time("leader: file the built block's root with its list", || {
                payload_convert::file_list(B256::ZERO, &fresh, root)
            });
            let owned = raw.clone();
            let upstream = stages.time("part: decode, upstream (owned, Result collect)", || {
                owned
                    .into_par_iter()
                    .map(|tx| N42TxEnvelope::decode_2718_exact(tx.as_ref()))
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            });
            drop(upstream);
            let borrowed = stages.time("part: decode, borrowed, Result collect", || {
                raw.par_iter()
                    .map(|tx| N42TxEnvelope::decode_2718_exact(tx.as_ref()))
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            });
            drop(borrowed);
            let transactions = stages.time("part: decode, borrowed, in place", || {
                payload_convert::decode_all(raw).unwrap()
            });
            stages.time("part: one serial scan for blob hashes (cancun)", || {
                let body: alloy_consensus::BlockBody<N42TxEnvelope> = alloy_consensus::BlockBody {
                    transactions,
                    ..Default::default()
                };
                assert_eq!(black_box(body.blob_versioned_hashes_iter().count()), 0);
                std::mem::forget(body.transactions);
            });

            for (name, mode, filed, import) in [
                ("convert upstream, root filed", Mode::Upstream, true, false),
                (
                    "convert upstream, root not filed",
                    Mode::Upstream,
                    false,
                    false,
                ),
                ("convert parallel, root filed", Mode::Parallel, true, false),
                (
                    "convert parallel, root not filed",
                    Mode::Parallel,
                    false,
                    false,
                ),
                ("convert reuse, root filed", Mode::Reuse, true, true),
            ] {
                if filed {
                    payload_cache::store_payload_transactions_root(hash, root);
                } else {
                    payload_cache::store_payload_transactions_root(B256::ZERO, B256::ZERO);
                }
                payload_convert::forget(&hash);
                if filed && mode != Mode::Upstream {
                    let decoded = import.then(|| payload_convert::decode_all(raw).unwrap());
                    payload_convert::file(hash, raw.clone(), root, decoded);
                }
                let input = payload.clone();
                let block = stages.time(name, || validator.convert_with(input, mode).unwrap());
                assert_eq!(block.hash(), hash);
                if mode == Mode::Upstream && filed {
                    stages.time("checks: header, and against the parent", || {
                        consensus.validate_header(block.sealed_header()).unwrap();
                        consensus
                            .validate_header_against_parent(block.sealed_header(), &parent)
                            .unwrap();
                    });
                }
                let checked = if import {
                    "checks: pre-execution, after reuse"
                } else {
                    "checks: pre-execution"
                };
                stages.time(checked, || {
                    Consensus::<Block>::validate_block_pre_execution_with_tx_root(
                        &consensus,
                        &block,
                        Some(root),
                    )
                    .unwrap();
                });
                if mode == Mode::Upstream && filed {
                    stages.time("part: the pre-execution scan for blob gas", || {
                        assert!(
                            !block
                                .body()
                                .transactions
                                .iter()
                                .any(|tx| tx.blob_gas_used().is_some())
                        );
                    });
                    stages.time("part: one hash of the header", || {
                        black_box(block.header().hash_slow())
                    });
                }
            }
        }
        stages.print(label);
    }
    // A payload that names a filed block but carries other transactions.
    let hash = separate.block_hash();
    let mut other = separate.clone();
    other.payload.transactions_mut().swap(0, 1);
    let root = alloy_consensus::proofs::ordered_trie_root_encoded(separate.payload.transactions());
    let raw = separate.payload.transactions().clone();
    payload_convert::file(hash, raw, root, None);
    for mode in [Mode::Upstream, Mode::Parallel, Mode::Reuse] {
        payload_cache::store_payload_transactions_root(hash, root);
        println!(
            "CONVERT_COST a changed list under a filed root, {mode:?}: accepted {}",
            validator.convert_with(other.clone(), mode).is_ok(),
        );
    }
}
