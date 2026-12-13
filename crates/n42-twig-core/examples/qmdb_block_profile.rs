//! Stage profile of the E=1 block shape on the QMDB leaf tree: ~167k accounts,
//! blocks of ~170k sorted updates of existing keys, applied with undo records
//! as the builder's root job does. Synthetic; not network TPS.
use n42_twig_core::{
    qmdb_compat::QmdbOperation,
    qmdb_leaf_tree::{QmdbLeafTree, apply_profile},
};
use std::time::Instant;

fn key(i: usize) -> [u8; 32] {
    *blake3::hash(&(i as u64).to_le_bytes()).as_bytes()
}

fn block(accounts: usize, per_block: usize, round: usize) -> Vec<QmdbOperation> {
    // A deterministic spread of distinct accounts, sorted by key.
    let mut picked: Vec<usize> = (0..per_block)
        .map(|j| (j * 7919 + round * 104_729) % accounts)
        .collect();
    picked.sort_unstable();
    picked.dedup();
    let mut ops: Vec<QmdbOperation> = picked
        .into_iter()
        .map(|i| QmdbOperation {
            key: key(i),
            value: Some(vec![round as u8; 72]),
        })
        .collect();
    ops.sort_unstable_by_key(|a| a.key);
    ops
}

fn main() {
    let accounts = std::env::var("ACCOUNTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(167_000usize);
    let per_block = std::env::var("PER_BLOCK")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(170_000usize);
    let mut tree = QmdbLeafTree::new();
    let mut genesis: Vec<QmdbOperation> = (0..accounts)
        .map(|i| QmdbOperation {
            key: key(i),
            value: Some(vec![0; 72]),
        })
        .collect();
    genesis.sort_unstable_by_key(|a| a.key);
    tree.apply_sorted_ops_borrowed(&genesis).unwrap();
    let _ = apply_profile::take();
    for round in 1..=12 {
        let ops = block(accounts, per_block, round);
        let at = Instant::now();
        let (root, _undo) = tree.apply_sorted_ops_recorded_borrowed(&ops).unwrap();
        let total = at.elapsed().as_micros();
        let [leaves, index, slots, fold] = apply_profile::take();
        std::hint::black_box(root);
        println!(
            "round {round} ops {} total_us {total} leaves_us {leaves} index_us {index} slots_us {slots} root_us {fold}",
            ops.len()
        );
    }
}
