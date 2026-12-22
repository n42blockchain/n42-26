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

use alloy_primitives::Address;
use alloy_rpc_types_engine::ExecutionData;
use n42_tx_types::{Block, N42Primitives, Receipt};
use reth_execution_types::BlockExecutionOutput;
use reth_payload_primitives::BuiltPayloadExecutedBlock;
use reth_primitives_traits::RecoveredBlock;
use reth_trie_common::{HashedPostState, HashedStorage};
use std::sync::{Arc, Mutex, OnceLock};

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

/// Inserts the block `payload` names if this node built it. Returns whether
/// the engine tree has it queued ahead of every later engine message.
pub(super) async fn try_insert(payload: &ExecutionData) -> bool {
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
    let prepared = {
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
    let Some(binding) = store.prepared_binding(parent_hash, state_root).ok().flatten() else {
        complete()?;
        return Err("no_bound_candidate");
    };
    let started = std::time::Instant::now();
    let committed = store.commit_bound_candidate(parent_hash, hash, state_root, binding);
    stage("qmdb_commit", started);
    if !matches!(committed, Ok(Some(root)) if root == state_root) {
        tracing::warn!(target: "n42::el", %hash, ?committed, "own block's QMDB candidate was not committed");
        complete()?;
        return Err("qmdb_commit_refused");
    }
    complete()?;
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
    use alloy_primitives::{Address, U256};
    use reth_trie_common::KeccakKeyHasher;
    use evm2::evm::AccountInfo;
    use reth_trie_common::bundle_state::BundleState;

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
