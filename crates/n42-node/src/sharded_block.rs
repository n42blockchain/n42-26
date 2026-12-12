//! Own blocks whose builder kept the output sharded
//! (`N42_E1_SHARDED_OUTPUT=1`, REFACTOR-E1 rev 2; perf branch only).
//!
//! The builder files the block's [`ShardedBlock`] under the block's hash and
//! makes the block's whole bundle on a thread of its own
//! ([`ShardedBlock::materialize`]), off the critical path. The QMDB
//! operations and a child built on the block read the sharded block; the
//! engine insert and everything after it (persistence, notifications) take
//! the whole output from the payload cache once it is complete, and never
//! before ([`wait_complete`]).

use alloy_primitives::{Address, B256};
use n42_execution::sharded_output::ShardedBlock;
use n42_tx_types::Receipt;
use reth_execution_types::{BlockExecutionOutput, BlockExecutionResult};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Own blocks kept.
const KEPT: usize = 8;

/// An own block's sharded state and whether its whole output is complete.
#[derive(Debug)]
pub struct Held {
    pub block: Arc<ShardedBlock>,
    /// The hash the whole output is filed under: the builder's, then the
    /// normalized block's ([`rekey`]). Held while the output is filed, so a
    /// rekey either finds it filed under the old hash or makes it be filed
    /// under the new one.
    key: Mutex<B256>,
    /// `None` while the bundle is made; then whether it was, and filed.
    done: Mutex<Option<Result<(), String>>>,
    ready: Condvar,
}

impl Held {
    fn finish(&self, outcome: Result<(), String>) {
        *self.done.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
        self.ready.notify_all();
    }

    /// Waits up to `timeout` for the whole output: `Some(Ok)` once it is in
    /// the payload cache, complete.
    pub fn wait_complete(&self, timeout: Duration) -> Option<Result<(), String>> {
        let started = Instant::now();
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(outcome) = done.as_ref() {
                return Some(outcome.clone());
            }
            let left = timeout.checked_sub(started.elapsed())?;
            done = self
                .ready
                .wait_timeout(done, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Filed own blocks, oldest first.
type Registry = Mutex<VecDeque<(B256, Arc<Held>)>>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

/// The own block `hash`, if its builder kept its output sharded.
pub fn get(hash: &B256) -> Option<Arc<Held>> {
    let registry = registry().lock().unwrap_or_else(|e| e.into_inner());
    registry
        .iter()
        .find(|(held, _)| held == hash)
        .map(|(_, held)| Arc::clone(held))
}

/// Drops `items` on a thread of its own: the last holder of a full block's
/// sharded state frees 400,000 accounts (about 30 ms), which the builder's
/// and the insert's threads must not pay.
pub fn drop_off_path<T: Send + 'static>(items: Vec<T>) {
    if items.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("sharded-drop".into())
        .spawn(move || drop(items));
}

/// Moves the own block `old` to `new` (the builder's hash to the normalized
/// block's), with its whole output once it is filed. Returns whether `old`
/// was a block with a sharded output. The caller moves an output already
/// filed under `old`.
pub fn rekey(old: B256, new: B256) -> bool {
    let held = {
        let mut registry = registry().lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = registry.iter_mut().find(|(kept, _)| *kept == old) else {
            return false;
        };
        entry.0 = new;
        Arc::clone(&entry.1)
    };
    *held.key.lock().unwrap_or_else(|e| e.into_inner()) = new;
    true
}

/// Files `block` under `hash` and makes the block's whole output on a
/// thread of its own: the bundle from the sharded state, with the
/// builder's `result`, into the payload cache with the block's `senders`,
/// as the merged path files it. The bundle is checked against the sharded
/// readers (the same accounts) before it is filed; a bundle that is not is
/// never filed.
pub fn file_and_materialize(
    hash: B256,
    block: Arc<ShardedBlock>,
    result: BlockExecutionResult<Receipt>,
    senders: Vec<Address>,
) -> Arc<Held> {
    let held = Arc::new(Held {
        block,
        key: Mutex::new(hash),
        done: Mutex::new(None),
        ready: Condvar::new(),
    });
    {
        let mut registry = registry().lock().unwrap_or_else(|e| e.into_inner());
        registry.retain(|(kept, _)| *kept != hash);
        registry.push_back((hash, Arc::clone(&held)));
        let mut evicted = Vec::new();
        while registry.len() > KEPT {
            evicted.extend(registry.pop_front());
        }
        drop(registry);
        drop_off_path(evicted);
    }
    let job = Arc::clone(&held);
    let spawned = std::thread::Builder::new().name("materialize".into()).spawn(move || {
        let started = Instant::now();
        let mut stages = [0u64; 5];
        let outcome = job.block.materialize_timed().map_err(|refused| refused.to_string()).and_then(|(state, timed)| {
            stages[..4].copy_from_slice(&timed);
            let checked = Instant::now();
            // Complete: every account the sharded readers answer, and no
            // other (the readers answered the QMDB root and the child).
            let listed = job.block.accounts().len();
            stages[4] = checked.elapsed().as_micros() as u64;
            if state.state.len() != listed {
                return Err(format!("the bundle holds {} accounts, the sharded readers {listed}", state.state.len()));
            }
            let key = job.key.lock().unwrap_or_else(|e| e.into_inner());
            reth_evm::payload_cache::store_payload_execution(*key, (BlockExecutionOutput { state, result }, senders));
            Ok(())
        });
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        metrics::histogram!("n42_sharded_materialize_ms").record(ms);
        match &outcome {
            Ok(()) => {
                let [added_us, finished_us, folded_us, touched_us, checked_us] = stages;
                tracing::info!(target: "n42::payload", %hash, materialize_ms = ms, added_us, finished_us, folded_us, touched_us, checked_us, "N42_SHARDED_OUTPUT: block bundle made off the path")
            }
            Err(error) => tracing::error!(target: "n42::payload", %hash, %error, "N42_SHARDED_OUTPUT: the block's bundle was not made"),
        }
        job.finish(outcome);
    });
    if spawned.is_err() {
        held.finish(Err("the materialize thread did not start".to_owned()));
    }
    held
}

#[cfg(test)]
mod tests {
    use crate::build_on_output::SealedState;
    use crate::qmdb_state::gov5_block_operations;
    use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
    use evm2::block::bundle_state::{
        AccountInfoRevert, AccountRevert, AccountStatus, BundleAccount, BundleState, StorageSlot,
    };
    use evm2::bytecode::Bytecode;
    use evm2::evm::AccountInfo;
    use n42_execution::graft_fold::CheckedBundle;
    use n42_execution::sharded_output::{ShardPart, ShardedBlock, ShardedOutput};
    use std::sync::Arc;

    fn info(balance: u64, nonce: u64) -> AccountInfo {
        AccountInfo::new(
            U256::from(balance),
            nonce,
            alloy_primitives::KECCAK256_EMPTY,
            None,
        )
    }

    fn spread(n: u64) -> Address {
        Address::from_slice(&keccak256(n.to_be_bytes())[..20])
    }

    fn put(
        bundle: &mut BundleState,
        address: Address,
        original: Option<AccountInfo>,
        now: Option<AccountInfo>,
        status: AccountStatus,
    ) {
        let account = BundleAccount {
            info: now,
            original_info: original.clone(),
            storage: Default::default(),
            status,
        };
        bundle.state_size += account.size_hint();
        bundle.state.insert(address, account);
        if bundle.reverts.is_empty() {
            bundle.reverts.push(Vec::new());
        }
        bundle.reverts[0].push((
            address,
            AccountRevert {
                account: original.map_or(AccountInfoRevert::DeleteIt, AccountInfoRevert::RevertTo),
                storage: Default::default(),
                previous_status: AccountStatus::Loaded,
                wipe_storage: false,
            },
        ));
    }

    /// Six batches: own senders debited, recipients several of them credit
    /// (one in 97 created), and the next batch's first senders credited.
    fn batch(b: u64) -> BundleState {
        let sender = |batch: u64, j: u64| spread(1_000_000 + batch * 1_000 + j);
        let mut bundle = BundleState::default();
        for j in 0..999u64 {
            put(
                &mut bundle,
                sender(b, j),
                Some(info(1_000_000, 5)),
                Some(info(979_000, 6)),
                AccountStatus::Changed,
            );
        }
        for k in 0..2_000u64 {
            let key = k * 3 % 1_500 + if k % 2 == 0 { 0 } else { 100_000 + b * 10_000 };
            if bundle.state.contains_key(&spread(key)) {
                continue;
            }
            let (original, now) = if key % 97 == 0 {
                (None, info(b + 1, 0))
            } else {
                (Some(info(1_000, 2)), info(1_000 + b + 1, 2))
            };
            put(
                &mut bundle,
                spread(key),
                original,
                Some(now),
                AccountStatus::Changed,
            );
        }
        for j in 0..20u64 {
            put(
                &mut bundle,
                sender((b + 1) % 6, j),
                Some(info(1_000_000, 5)),
                Some(info(1_000_007, 5)),
                AccountStatus::Changed,
            );
        }
        bundle
    }

    /// The sharded block and the bundle the merged path makes of the same
    /// batches and executor changes (a beneficiary, a shared account and a
    /// lone one changed again, a system contract with code and storage).
    fn block() -> (ShardedBlock, BundleState, Vec<Address>) {
        let parts = (0..6)
            .map(|b| ShardPart::new(CheckedBundle::new(batch(b)).expect("checks")))
            .collect();
        let shards = ShardedOutput::build(parts).expect("indexes");
        let mut serial = BundleState::default();
        put(
            &mut serial,
            spread(9_999_999),
            None,
            Some(info(5, 0)),
            AccountStatus::InMemoryChange,
        );
        let shared = spread(1_000_000 + 1_000 + 3);
        let lone = spread(1_000_000 + 2_000 + 250);
        for address in [shared, lone] {
            let held = shards
                .merged(&address)
                .and_then(|m| m.info.clone())
                .expect("a batch account");
            let mut later = held.clone();
            later.balance -= U256::from(1u64);
            put(
                &mut serial,
                address,
                Some(held),
                Some(later),
                AccountStatus::Changed,
            );
        }
        let contract = spread(8_888_888);
        let code = Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]));
        let code_info = AccountInfo::new(U256::from(1u64), 1, code.hash_slow(), None);
        put(
            &mut serial,
            contract,
            Some(code_info.clone()),
            Some(code_info),
            AccountStatus::Changed,
        );
        serial
            .state
            .get_mut(&contract)
            .expect("put")
            .storage
            .insert(
                U256::from(1u64),
                StorageSlot::new_changed(U256::from(2u64), U256::from(3u64)),
            );
        serial.contracts.insert(code.hash_slow(), code);
        let block = ShardedBlock::new(shards, serial, vec![(spread(7_777_777), info(9, 1))])
            .expect("not stale");
        let bundle = block.materialize().expect("materializes");
        (
            block,
            bundle,
            vec![
                spread(9_999_999),
                shared,
                lone,
                contract,
                spread(7_777_777),
                spread(424_242),
            ],
        )
    }

    /// The QMDB operations from the sharded block equal those from the
    /// block's bundle, key and value, on a chain that writes the system
    /// caller's leaf and with a restored slot to rewrite: cross-shard
    /// conflicts, debited and credited accounts, the executor's own changes
    /// and the touched account included.
    #[test]
    fn the_sharded_qmdb_operations_equal_the_bundle_operations() {
        let (block, bundle, picked) = block();
        let chain_spec = reth_chainspec::MAINNET.clone();
        let timestamp = 1_800_000_000;
        assert!(crate::qmdb_state::gov5_system_caller_leaf_at(
            &*chain_spec,
            timestamp
        ));
        let restored = vec![(picked[3], U256::from(9u64), U256::from(4u64))];
        let sorted = |mut ops: Vec<n42_twig_core::qmdb_compat::QmdbOperation>| {
            ops.sort_by_key(|op| op.key);
            ops
        };
        let ours = sorted(gov5_block_operations(
            &block,
            &restored,
            &*chain_spec,
            timestamp,
        ));
        let theirs = sorted(gov5_block_operations(
            &bundle,
            &restored,
            &*chain_spec,
            timestamp,
        ));
        assert!(ours.len() > 5_000, "{} operations", ours.len());
        assert_eq!(ours.len(), theirs.len());
        assert!(
            ours.iter()
                .zip(&theirs)
                .all(|(a, b)| a.key == b.key && a.value == b.value)
        );
        // As the builder sorts them.
        let builder =
            crate::exec_cache::gov5_sorted_operations(&block, &restored, &*chain_spec, timestamp);
        assert!(
            builder
                .iter()
                .zip(&theirs)
                .all(|(a, b)| a.key == b.key && a.value == b.value)
        );
    }

    /// The operations made from the shards' operations derived ahead, with
    /// the executor's accounts replaced at the finish, equal those the
    /// builder derives from the whole sharded block, key and value, with and
    /// without the system caller's leaf and a restored slot; and so does
    /// the root they give.
    #[test]
    fn operations_derived_ahead_equal_the_whole_blocks() {
        let (block, _, picked) = block();
        assert!(block.patched().count() >= 5, "the executor decides several accounts");
        let ahead = || {
            let mut operations = crate::qmdb_state::gov5_qmdb_operations(block.shards());
            operations.sort_by_key(|op| op.key);
            operations
        };
        let same = |a: &[n42_twig_core::qmdb_compat::QmdbOperation],
                    b: &[n42_twig_core::qmdb_compat::QmdbOperation]| {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.key == y.key && x.value == y.value)
        };
        let chain_spec = reth_chainspec::MAINNET.clone();
        for (timestamp, restored) in [
            (1_800_000_000, vec![(picked[3], U256::from(9u64), U256::from(4u64))]),
            (1_800_000_000, vec![]),
            (1_600_000_000, vec![(picked[3], U256::from(9u64), U256::from(4u64))]),
        ] {
            let whole =
                crate::exec_cache::gov5_sorted_operations(&block, &restored, &*chain_spec, timestamp);
            let early = crate::qmdb_state::gov5_block_operations_from_early(
                &block,
                ahead(),
                &restored,
                &*chain_spec,
                timestamp,
            );
            assert!(whole.len() > 5_000, "{} operations", whole.len());
            assert!(same(&whole, &early), "timestamp {timestamp}, {} restored", restored.len());
            let root = |operations: Vec<n42_twig_core::qmdb_compat::QmdbOperation>| {
                let mut base = n42_twig_core::qmdb_compat::QmdbCompatTree::new();
                base.set([1; 32], vec![1]);
                let parent = B256::repeat_byte(0x10);
                let store = crate::qmdb_state_root::Gov5QmdbStateRootStore::new(
                    parent,
                    B256::from(base.root()),
                    base.snapshot(),
                )
                .expect("store");
                store.prepare_candidate(parent, operations).expect("root")
            };
            assert_eq!(root(whole), root(early));
        }
    }

    /// A child's reads of the parent (accounts, storage, code) through the
    /// sharded state equal its reads through the parent's whole output.
    #[test]
    fn the_sharded_parent_reads_equal_the_output_reads() {
        let (block, bundle, picked) = block();
        let addresses: Vec<Address> = bundle
            .state
            .keys()
            .copied()
            .chain(picked.iter().copied())
            .collect();
        let contracts: Vec<B256> = bundle
            .contracts
            .keys()
            .copied()
            .chain([B256::ZERO])
            .collect();
        let output = SealedState::Output(Arc::new(reth_execution_types::BlockExecutionOutput {
            state: bundle,
            result: Default::default(),
        }));
        let sharded = SealedState::Sharded(Arc::new(block));
        for address in &addresses {
            assert_eq!(
                sharded.account(address),
                output.account(address),
                "{address}"
            );
            for slot in [U256::from(1u64), U256::from(9u64)] {
                assert_eq!(
                    sharded.storage(address, slot),
                    output.storage(address, slot),
                    "{address} {slot}"
                );
            }
        }
        for hash in &contracts {
            assert_eq!(sharded.bytecode(hash), output.bytecode(hash));
        }
    }
}
