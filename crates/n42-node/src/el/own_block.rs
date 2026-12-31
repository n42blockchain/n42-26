//! Hands a block this node built to the engine tree as already executed
//! (`N42_LEADER_INSERT_EXECUTED=1`), instead of validating it through
//! `newPayload`.
//!
//! The builder executed the block and derived its QMDB root; the proposal
//! carries the same transactions under the normalized gov5 header. What
//! `newPayload` would add for such a block is a second decoding of the body
//! and a second pass over the receipts and the root. Followers validate the
//! block in full before they vote, as before.
//!
//! The block is rebuilt from the builder's decoded body and the payload's
//! header fields, and must hash to the payload's block hash. Its QMDB
//! candidate is committed only if it stands on the block's parent and
//! produced the state root in that header. Any step that does not hold leaves
//! the block to `newPayload`.

use alloy_primitives::{Address, B256};
use alloy_rpc_types_engine::ExecutionData;
use n42_tx_types::{Block, N42Primitives, Receipt};
use reth_execution_types::BlockExecutionOutput;
use reth_payload_primitives::BuiltPayloadExecutedBlock;
use reth_primitives_traits::RecoveredBlock;
use reth_trie_common::{HashedPostState, HashedStorage};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type CachedExecution = (BlockExecutionOutput<Receipt>, Vec<Address>);

/// The block the payload builder resolved last.
static LAST_BUILT: Mutex<Option<Arc<RecoveredBlock<Block>>>> = Mutex::new(None);

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("N42_LEADER_INSERT_EXECUTED").is_ok_and(|v| v == "1"))
}

pub(super) fn remember_built(block: &Arc<RecoveredBlock<Block>>) {
    if enabled()
        && let Ok(mut last) = LAST_BUILT.lock()
    {
        *last = Some(Arc::clone(block));
    }
}

/// `N42_PUBLISH_AT_FINISH=1` (off by default): publishes the sharded own
/// block `payload` names for its child as soon as the leader has it
/// normalized, before its validation, as [`prepare_sharded`] would publish
/// it. Only the header is rebuilt, from the payload without its
/// transactions (taken out and put back, so they are not copied); an
/// insert that then refuses the block withdraws it.
pub(super) fn publish_early(payload: &mut ExecutionData) {
    if !enabled() || !crate::build_on_output::publish_at_finish() {
        return;
    }
    let hash = payload.block_hash();
    let Some(held) = crate::sharded_block::get(&hash) else {
        return;
    };
    let Some(built) = LAST_BUILT.lock().ok().and_then(|last| {
        last.as_ref()
            .filter(|built| {
                built.header().parent_hash == payload.parent_hash()
                    && built.header().number == payload.block_number()
                    && built.body().transactions.len() == payload.payload.transactions().len()
            })
            .cloned()
    }) else {
        return;
    };
    let transactions_root = reth_evm::payload_cache::payload_transactions_root(&hash)
        .unwrap_or(built.header().transactions_root);
    let transactions = std::mem::take(&mut payload.payload.as_v1_mut().transactions);
    let rebuilt = crate::engine_validator::gov5_block_from_built_body(
        payload,
        n42_tx_types::BlockBody {
            transactions: Vec::new(),
            ommers: built.body().ommers.clone(),
            withdrawals: built.body().withdrawals.clone(),
        },
        transactions_root,
    );
    payload.payload.as_v1_mut().transactions = transactions;
    let Ok(block) = rebuilt else {
        return;
    };
    let header = block.into_sealed_header();
    if header.hash() == hash {
        crate::build_on_output::publish_sharded(header, Arc::clone(&held.block));
    }
}

/// Whether the engine tree drops an executed block of this number without a
/// word: it does so up to the number of its canonical `head`, which a block of
/// a lost view, this node's or another's, has moved past the block that
/// replaces it. An unknown head counts as such.
fn skipped_by_the_tree(number: u64, head: Option<u64>) -> bool {
    head.is_none_or(|head| number <= head)
}

/// Inserts the block `payload` names if this node built it. Returns whether
/// the engine tree has it queued ahead of every later engine message.
/// `head` is the number of the tree's canonical head.
pub(super) async fn try_insert(payload: &ExecutionData, head: Option<u64>) -> bool {
    // Another node's block leaves the built block for its own payload.
    let Some(built) = LAST_BUILT.lock().ok().and_then(|mut last| {
        last.take_if(|built| {
            built.header().parent_hash == payload.parent_hash()
                && built.header().number == payload.block_number()
                && built.body().transactions.len() == payload.payload.transactions().len()
        })
    }) else {
        return false;
    };
    let started = std::time::Instant::now();
    let hash = payload.block_hash();
    let prepared = if skipped_by_the_tree(payload.block_number(), head) {
        Err("not_above_the_canonical_head")
    } else {
        let payload = payload.clone();
        tokio::task::spawn_blocking(move || prepare(&payload, built))
            .await
            .unwrap_or(Err("prepare_panicked"))
    };
    let block = match prepared {
        Ok(block) => block,
        Err(reason) => {
            if crate::build_on_output::publish_at_finish() {
                crate::build_on_output::withdraw(hash);
            }
            crate::build_on_output::refuse(hash);
            metrics::counter!("n42_own_block_insert_total", "outcome" => "refused").increment(1);
            log_outcome(payload, reason);
            return false;
        }
    };
    let prepare_ms = started.elapsed().as_secs_f64() * 1000.0;
    let queued = reth_node_builder::submit_executed_block(Box::new(block))
        .await
        .unwrap_or(false);
    metrics::counter!("n42_own_block_insert_total", "outcome" => if queued { "queued" } else { "not_taken" })
        .increment(1);
    metrics::histogram!("n42_own_block_insert_ms", "stage" => "prepare").record(prepare_ms);
    metrics::histogram!("n42_own_block_insert_ms", "stage" => "total")
        .record(started.elapsed().as_secs_f64() * 1000.0);
    log_outcome(payload, if queued { "inserted_executed" } else { "not_taken" });
    queued
}

/// One line per own block: how it reached the engine, and whether a child
/// can be built on its output.
fn log_outcome(payload: &ExecutionData, insert: &'static str) {
    let hash = payload.block_hash();
    tracing::info!(
        target: "n42::el",
        %hash,
        number = payload.block_number(),
        txs = payload.payload.transactions().len(),
        insert,
        output_published = crate::build_on_output::sealed(hash).is_some(),
        "N42_OWN_BLOCK: own block handed to the engine"
    );
}

/// The executed block to insert, or why `newPayload` takes the block.
fn prepare(
    payload: &ExecutionData,
    built: Arc<RecoveredBlock<Block>>,
) -> Result<BuiltPayloadExecutedBlock<N42Primitives>, &'static str> {
    let stage = |name: &'static str, since: std::time::Instant| {
        metrics::histogram!("n42_own_block_insert_ms", "stage" => name)
            .record(since.elapsed().as_secs_f64() * 1000.0);
    };
    let store = crate::payload::builder_qmdb_store().ok_or("no_builder_qmdb_store")?;
    let hash = payload.block_hash();
    let rebuild_started = std::time::Instant::now();
    let transactions_root = reth_evm::payload_cache::payload_transactions_root(&hash)
        .unwrap_or(built.header().transactions_root);
    // The header first, over the built body without its transactions: it
    // must hash to the payload's block hash before anything is committed.
    // The transactions, which another holder of the built block may make
    // this a copy of, are taken beside the commit below.
    let header = crate::engine_validator::gov5_block_from_built_body(
        payload,
        n42_tx_types::BlockBody {
            transactions: Vec::new(),
            ommers: built.body().ommers.clone(),
            withdrawals: built.body().withdrawals.clone(),
        },
        transactions_root,
    )
    .map_err(|error| {
        tracing::warn!(target: "n42::el", %hash, %error, "own block does not rebuild from the built body");
        "header_does_not_rebuild"
    })?
    .into_sealed_header();
    stage("rebuild", rebuild_started);
    let (parent_hash, state_root) = (header.parent_hash, header.state_root);
    if let Some(held) = crate::sharded_block::get(&hash) {
        return prepare_sharded(hash, header, built, held, store);
    }
    let (output, senders) =
        reth_evm::payload_cache::take_payload_execution::<CachedExecution>(&hash)
            .ok_or("no_builder_output")?;
    let Some(binding) = store.prepared_binding(parent_hash, state_root).ok().flatten() else {
        // No candidate to commit: a block that changes no state prepares
        // none. `newPayload` takes the block, with the output it reuses; a
        // child can still be built on a copy of that output.
        if crate::build_on_output::enabled() {
            crate::build_on_output::publish(header, Arc::new(output.clone()));
        }
        reth_evm::payload_cache::store_payload_execution(hash, (output, senders));
        return Err("no_bound_candidate");
    };
    let output = Arc::new(output);
    // A child can be built on this block from here on: its header hashes to
    // the block's hash and the output is the builder's.
    crate::build_on_output::publish(header.clone(), Arc::clone(&output));
    let (committed, (hashed_state, body)) = rayon::join(
        || {
            let started = std::time::Instant::now();
            let committed = store.commit_bound_candidate(parent_hash, hash, state_root, binding);
            stage("qmdb_commit", started);
            committed
        },
        || {
            rayon::join(
                || {
                    let started = std::time::Instant::now();
                    let hashed = hashed_post_state(&output.state);
                    stage("hashed_state", started);
                    hashed
                },
                || {
                    let started = std::time::Instant::now();
                    let body = Arc::unwrap_or_clone(built).into_block().body;
                    stage("body", started);
                    body
                },
            )
        },
    );
    let sealed = reth_primitives_traits::SealedBlock::from_sealed_parts(header, body);
    if !matches!(committed, Ok(Some(root)) if root == state_root) {
        // `newPayload` takes the block from here, with the execution it reuses.
        tracing::warn!(target: "n42::el", %hash, ?committed, "own block's QMDB candidate was not committed");
        // The block stays readable for a child built on it already.
        let output = Arc::try_unwrap(output).unwrap_or_else(|shared| (*shared).clone());
        reth_evm::payload_cache::store_payload_execution(hash, (output, senders));
        return Err("qmdb_commit_refused");
    }
    reth_evm::payload_cache::remove_payload_transactions_root(&hash);
    crate::payload_convert::forget(&hash);
    Ok(BuiltPayloadExecutedBlock {
        recovered_block: Arc::new(RecoveredBlock::new_sealed(sealed, senders)),
        execution_output: output,
        hashed_state: Arc::new(hashed_state),
        trie_updates: Arc::default(),
    })
}

/// Commits the prepared QMDB candidate of the own block `hash`, if it stands
/// on `parent_hash` and gave `state_root`.
fn commit_candidate(
    store: &crate::qmdb_state_root::Gov5QmdbStateRootStore,
    hash: B256,
    parent_hash: B256,
    state_root: B256,
) -> Result<(), &'static str> {
    let Some(binding) = store.prepared_binding(parent_hash, state_root).ok().flatten() else {
        return Err("no_bound_candidate");
    };
    let started = std::time::Instant::now();
    let committed = store.commit_bound_candidate(parent_hash, hash, state_root, binding);
    metrics::histogram!("n42_own_block_insert_ms", "stage" => "qmdb_commit")
        .record(started.elapsed().as_secs_f64() * 1000.0);
    if !matches!(committed, Ok(Some(root)) if root == state_root) {
        tracing::warn!(target: "n42::el", %hash, ?committed, "own block's QMDB candidate was not committed");
        return Err("qmdb_commit_refused");
    }
    Ok(())
}

/// A commit started at an own block's permit. `None` while it runs; then its
/// outcome, or `Some(None)` when it never came to one (its thread did not
/// start, or panicked) and the insert commits as it does without the switch.
#[derive(Default)]
struct EarlyCommit {
    outcome: Mutex<Option<Option<Result<(), &'static str>>>>,
    ended: Condvar,
}

impl EarlyCommit {
    fn end(&self, outcome: Option<Result<(), &'static str>>) {
        let mut held = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            *held = Some(outcome);
        }
        drop(held);
        self.ended.notify_all();
    }

    fn wait(&self) -> Option<Result<(), &'static str>> {
        let mut held = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(outcome) = *held {
                return outcome;
            }
            held = self.ended.wait(held).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Ends its commit without an outcome if nothing ended it before.
struct EndOnDrop(Arc<EarlyCommit>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.end(None);
    }
}

/// Commits started at the permit and not yet taken by their insert, oldest
/// first.
#[derive(Default)]
struct EarlyCommits(Mutex<VecDeque<(B256, Arc<EarlyCommit>)>>);

/// Early commits kept: one is taken by its block's insert, about a block
/// later; one whose insert never comes is pushed out.
const EARLY_KEPT: usize = 8;

impl EarlyCommits {
    /// Runs `commit` on a thread of its own for the block `hash`, unless one
    /// was started for it before.
    fn start(&self, hash: B256, commit: impl FnOnce() -> Result<(), &'static str> + Send + 'static) {
        let entry = Arc::new(EarlyCommit::default());
        {
            let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if held.iter().any(|(known, _)| *known == hash) {
                return;
            }
            held.push_back((hash, Arc::clone(&entry)));
            while held.len() > EARLY_KEPT {
                held.pop_front();
            }
        }
        // Dropped with the closure when the thread does not start.
        let end = EndOnDrop(entry);
        let _ = std::thread::Builder::new()
            .name("own-commit".into())
            .spawn(move || {
                // The whole guard, so a panic below ends the commit too.
                let end = end;
                let outcome = commit();
                end.0.end(Some(outcome));
            });
    }

    /// The outcome of the commit started for `hash`, once it ended. `None`:
    /// there was none, or it came to no outcome.
    fn join(&self, hash: &B256) -> Option<Result<(), &'static str>> {
        let entry = {
            let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let at = held.iter().position(|(known, _)| known == hash)?;
            held.remove(at)?.1
        };
        entry.wait()
    }
}

fn early_commits() -> &'static EarlyCommits {
    static EARLY: OnceLock<EarlyCommits> = OnceLock::new();
    EARLY.get_or_init(Default::default)
}

/// `N42_COMMIT_AT_PERMIT=1` (perf branch, off by default): starts the commit
/// of the own block `hash`, whose proposal was just granted. The commit is
/// the one [`prepare_sharded`] would make, from the header published for the
/// child ([`publish_early`]); that insert then takes its outcome. Without a
/// published header nothing is started.
///
/// The insert stays where it was, so the QMDB holds the block while the
/// engine does not for longer than without the switch.
pub(super) fn commit_early(hash: B256) {
    if !enabled() || !crate::build_on_output::commit_at_permit() {
        return;
    }
    let (Some(sealed), Some(store)) =
        (crate::build_on_output::sealed(hash), crate::payload::builder_qmdb_store())
    else {
        return;
    };
    if crate::sharded_block::get(&hash).is_none() {
        return;
    }
    let (parent_hash, state_root) = (sealed.header.parent_hash, sealed.header.state_root);
    drop(sealed);
    let granted = std::time::Instant::now();
    early_commits().start(hash, move || {
        let started_us = granted.elapsed().as_micros() as u64;
        let outcome = commit_candidate(store, hash, parent_hash, state_root);
        tracing::info!(target: "n42::el", %hash, ?outcome, started_us,
            since_permit_ms = granted.elapsed().as_secs_f64() * 1000.0,
            "N42_COMMIT_AT_PERMIT: own block's state committed ahead of its insert");
        outcome
    });
}

/// Drops what was made ahead for the commit of the own block `hash`, whose
/// proposal was refused (`N42_COMMIT_PARTS_AHEAD`; a no-op otherwise).
pub(super) fn drop_parts(hash: B256) {
    if !crate::build_on_output::commit_parts_ahead() {
        return;
    }
    if let (Some(sealed), Some(store)) =
        (crate::build_on_output::sealed(hash), crate::payload::builder_qmdb_store())
        && let Err(error) =
            store.drop_commit_parts(sealed.header.parent_hash, sealed.header.state_root)
    {
        tracing::warn!(target: "n42::el", %hash, %error, "commit parts not dropped");
    }
}

/// How long the insert of a block built with a sharded output waits for
/// its whole output.
const MATERIALIZE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// [`prepare`] for a block whose builder kept its output sharded
/// (`N42_E1_SHARDED_OUTPUT=1`): the child can be built on the sharded state
/// at once, the QMDB candidate is committed first, and the engine gets the
/// block only with its whole output, complete (made off the path,
/// `crate::sharded_block`). A whole output that is not complete in time is
/// never inserted: `newPayload` takes the block.
fn prepare_sharded(
    hash: alloy_primitives::B256,
    header: reth_primitives_traits::SealedHeader,
    built: Arc<RecoveredBlock<Block>>,
    held: Arc<crate::sharded_block::Held>,
    store: &crate::qmdb_state_root::Gov5QmdbStateRootStore,
) -> Result<BuiltPayloadExecutedBlock<N42Primitives>, &'static str> {
    let stage = |name: &'static str, since: std::time::Instant| {
        metrics::histogram!("n42_own_block_insert_ms", "stage" => name)
            .record(since.elapsed().as_secs_f64() * 1000.0);
    };
    let (parent_hash, state_root) = (header.parent_hash, header.state_root);
    // The whole output in the payload cache, for the insert or for
    // `newPayload` to reuse.
    let complete = || {
        let started = std::time::Instant::now();
        let outcome = held.wait_complete(MATERIALIZE_WAIT);
        stage("materialize_wait", started);
        match outcome {
            Some(Ok(())) => Ok(()),
            Some(Err(_)) => Err("sharded_output_incomplete"),
            None => Err("sharded_output_late"),
        }
    };
    // A child can be built on this block from here on: its header hashes to
    // the block's hash and the state is the builder's.
    crate::build_on_output::publish_sharded(header.clone(), Arc::clone(&held.block));
    // A commit started at the permit is waited for, never run beside: while
    // it runs, the store holds neither the candidate nor the block.
    let started = std::time::Instant::now();
    let early = early_commits().join(&hash);
    if early.is_some() {
        stage("early_commit_wait", started);
    }
    let committed =
        early.unwrap_or_else(|| commit_candidate(store, hash, parent_hash, state_root));
    complete()?;
    committed?;
    let (output, senders) =
        reth_evm::payload_cache::take_payload_execution::<CachedExecution>(&hash).ok_or("no_builder_output")?;
    // Complete before the insert: the materializer filed it only after it
    // held every account the sharded readers answered.
    if output.result.receipts.len() != built.body().transactions.len() {
        tracing::error!(target: "n42::el", %hash, "the sharded block's whole output does not match its body");
        return Err("sharded_output_mismatch");
    }
    let output = Arc::new(output);
    let (hashed_state, body) = rayon::join(
        || {
            let started = std::time::Instant::now();
            let hashed = hashed_post_state(&output.state);
            stage("hashed_state", started);
            hashed
        },
        || {
            let started = std::time::Instant::now();
            let body = Arc::unwrap_or_clone(built).into_block().body;
            stage("body", started);
            body
        },
    );
    let sealed = reth_primitives_traits::SealedBlock::from_sealed_parts(header, body);
    reth_evm::payload_cache::remove_payload_transactions_root(&hash);
    crate::payload_convert::forget(&hash);
    Ok(BuiltPayloadExecutedBlock {
        recovered_block: Arc::new(RecoveredBlock::new_sealed(sealed, senders)),
        execution_output: output,
        hashed_state: Arc::new(hashed_state),
        trie_updates: Arc::default(),
    })
}

/// [`HashedPostState::from_bundle_state`] with the keccaks spread over the
/// rayon pool: a full block changes about two accounts per transfer.
fn hashed_post_state(bundle: &reth_trie_common::bundle_state::BundleState) -> HashedPostState {
    use rayon::prelude::*;
    let accounts: Vec<_> = bundle.state.iter().collect();
    let hashed: Vec<_> = accounts
        .par_iter()
        .map(|(address, account)| {
            let storage = HashedStorage::from_iter(account.storage.iter().map(|(slot, value)| {
                (
                    alloy_primitives::keccak256(alloy_primitives::B256::from(*slot)),
                    value.present_value,
                )
            }));
            (
                alloy_primitives::keccak256(address),
                account.info.as_ref().map(Into::into),
                (!storage.is_empty()).then_some(storage),
            )
        })
        .collect();
    hashed.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::U256;
    use reth_trie_common::KeccakKeyHasher;
    use evm2::evm::AccountInfo;
    use reth_trie_common::bundle_state::BundleState;

    /// A store on a base of one leaf, with the candidate of one block on it.
    fn store_with_candidate()
    -> (Arc<crate::qmdb_state_root::Gov5QmdbStateRootStore>, B256, B256) {
        use n42_twig_core::qmdb_compat::{QmdbCompatTree, QmdbOperation};
        let mut base = QmdbCompatTree::new();
        base.set([1; 32], vec![1]);
        let parent = B256::repeat_byte(0x10);
        let store = crate::qmdb_state_root::Gov5QmdbStateRootStore::new(
            parent,
            B256::from(base.root()),
            base.snapshot(),
        )
        .expect("a store");
        let operations = vec![QmdbOperation { key: [2; 32], value: Some(vec![9]) }];
        let root = store
            .prepare_bound_candidate(parent, operations, B256::repeat_byte(0x71))
            .expect("a candidate");
        (Arc::new(store), parent, root)
    }

    #[test]
    fn a_block_not_above_the_head_is_left_to_new_payload() {
        assert!(!skipped_by_the_tree(8, Some(7)));
        assert!(skipped_by_the_tree(7, Some(7)));
        assert!(skipped_by_the_tree(6, Some(7)));
        assert!(skipped_by_the_tree(8, None));
    }

    /// The insert that comes while the commit started at the permit runs
    /// waits for it and takes its outcome. A commit of its own at that moment
    /// would find no candidate and hand the block to `newPayload`.
    #[test]
    fn an_insert_waits_for_the_commit_started_at_the_permit() {
        let (store, parent, root) = store_with_candidate();
        let hash = B256::repeat_byte(0x42);
        let commits = EarlyCommits::default();
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let (committed, held_back) = std::sync::mpsc::channel::<()>();
        let running = Arc::clone(&store);
        commits.start(hash, move || {
            let outcome = commit_candidate(&running, hash, parent, root);
            committed.send(()).expect("the test listens");
            gate.recv().expect("the test lets it end");
            outcome
        });
        held_back.recv().expect("the commit ran");
        // The candidate is gone: what a second commit would answer now.
        assert_eq!(commit_candidate(&store, hash, parent, root), Err("no_bound_candidate"));
        std::thread::scope(|scope| {
            let insert = scope.spawn(|| commits.join(&hash));
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!insert.is_finished(), "the insert does not overtake the commit");
            go.send(()).expect("the commit waits");
            assert_eq!(insert.join().expect("the insert"), Some(Ok(())));
        });
        assert_eq!(store.root_for(hash).expect("the store"), Some(root));
        // Taken once: another insert of the block commits as usual.
        assert_eq!(commits.join(&hash), None);
    }

    /// The block committed early is the block committed at the insert.
    #[test]
    fn a_commit_at_the_permit_leaves_the_store_an_insert_leaves() {
        let hash = B256::repeat_byte(0x42);
        let (at_insert, parent, root) = store_with_candidate();
        assert_eq!(commit_candidate(&at_insert, hash, parent, root), Ok(()));
        let (at_permit, _, same_root) = store_with_candidate();
        assert_eq!(same_root, root);
        let commits = EarlyCommits::default();
        let running = Arc::clone(&at_permit);
        commits.start(hash, move || commit_candidate(&running, hash, parent, root));
        assert_eq!(commits.join(&hash), Some(Ok(())));
        for store in [&at_insert, &at_permit] {
            assert_eq!(store.root_for(hash).expect("the store"), Some(root));
        }
        // A child gets the same root on either.
        let child = |store: &crate::qmdb_state_root::Gov5QmdbStateRootStore| {
            store
                .prepare_bound_candidate(
                    hash,
                    vec![n42_twig_core::qmdb_compat::QmdbOperation {
                        key: [3; 32],
                        value: Some(vec![7]),
                    }],
                    B256::repeat_byte(0x72),
                )
                .expect("a child's candidate")
        };
        assert_eq!(child(&at_insert), child(&at_permit));
    }

    /// A refused commit reaches the insert as the refusal it would have got
    /// itself; one that panicked leaves the commit to the insert.
    #[test]
    fn a_refused_commit_is_reported_and_a_panicked_one_left_to_the_insert() {
        let (store, parent, _) = store_with_candidate();
        let (refused, panicked) = (B256::repeat_byte(0x43), B256::repeat_byte(0x44));
        let commits = EarlyCommits::default();
        commits.start(refused, move || commit_candidate(&store, refused, parent, B256::ZERO));
        assert_eq!(commits.join(&refused), Some(Err("no_bound_candidate")));
        commits.start(panicked, || panic!("a commit that dies"));
        assert_eq!(commits.join(&panicked), None);
    }

    /// Started once per block, and bounded when inserts never come.
    #[test]
    fn early_commits_are_started_once_and_bounded() {
        let commits = EarlyCommits::default();
        let hash = B256::repeat_byte(1);
        commits.start(hash, || Ok(()));
        commits.start(hash, || Err("started twice"));
        assert_eq!(commits.join(&hash), Some(Ok(())));
        for n in 0..=EARLY_KEPT as u8 {
            commits.start(B256::repeat_byte(n), || Ok(()));
        }
        assert_eq!(commits.0.lock().expect("the list").len(), EARLY_KEPT);
        assert_eq!(commits.join(&B256::ZERO), None, "the oldest was pushed out");
    }

    #[test]
    fn parallel_hashed_post_state_matches_reth() {
        let info = |n: u64| AccountInfo { nonce: n, balance: U256::from(n), ..Default::default() };
        let bundle = BundleState::builder(1..=1)
            .state_present_account_info(Address::repeat_byte(1), info(1))
            .state_present_account_info(Address::repeat_byte(2), info(2))
            .state_storage(
                Address::repeat_byte(2),
                [(U256::from(7), (U256::ZERO, U256::from(9)))].into_iter().collect(),
            )
            .state_address(Address::repeat_byte(3))
            .build();
        assert_eq!(
            hashed_post_state(&bundle),
            HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle.state()),
        );
    }
}
