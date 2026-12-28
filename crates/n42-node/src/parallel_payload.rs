//! The parallel transfer prefix in the payload lifecycle.
//!
//! The serial part follows `native_payload::default_n42_payload` (reth v2.11.0
//! `default_ethereum_payload`); keep its limits and finalization in step with
//! it. Before the serial loop the pool's leading plain transfers are executed
//! in sender batches (`n42_execution::parallel_build`) and handed to the
//! block's executor, which folds their state changes into the block's bundle
//! when it finishes.

use crate::engine_types::N42BuiltPayload;
use crate::native_payload::{BestTransactionsIter, default_n42_payload};
use alloy_consensus::transaction::TxHashRef as _;
use alloy_consensus::{Transaction, TransactionEnvelope as _};
use alloy_primitives::{Address, B256, Bloom, U256};
use alloy_rlp::Encodable;
use alloy_rpc_types_engine::PayloadAttributes as EthPayloadAttributes;
use n42_execution::{
    N42EvmConfig,
    direct_transfer::DirectTransfers,
    parallel_build::{self, CacheScope},
};
use n42_twig_core::qmdb_compat::QmdbOperation;
use n42_tx_types::{N42Primitives, N42TxEnvelope};
use reth_basic_payload_builder::{BuildArguments, BuildOutcome, PayloadConfig, is_better_payload};
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_consensus_common::validation::MAX_RLP_BLOCK_SIZE;
use reth_errors::ConsensusError;
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_evm::{
    ConfigureEvm, EvmEnv, NextBlockEnvAttributes,
    database::StateProviderDatabase,
    execute::{
        BasicBlockBuilder, BlockAssemblerInput, BlockBuilder, BlockBuilderOutcome,
        BlockExecutionError, BlockExecutionOutput, BlockExecutor, BlockValidationError,
    },
};
use reth_execution_cache::{CachedStateMetrics, CachedStateMetricsSource, CachedStateProvider};
use reth_payload_builder::BlobSidecars;
use reth_payload_builder_primitives::PayloadBuilderError;
use reth_payload_primitives::PayloadAttributes as _;
use reth_primitives_traits::{
    Recovered, RecoveredBlock, transaction::error::InvalidTransactionError,
};
use reth_storage_api::{EvmStateProvider, StateProvider, StateProviderFactory};
use reth_transaction_pool::{
    BestTransactions, BestTransactionsAttributes, PoolTransaction, TransactionPool,
    ValidPoolTransaction,
    error::{Eip4844PoolTransactionError, InvalidPoolTransactionError},
};
use reth_trie_common::updates::TrieUpdates;
use std::sync::Arc;
use tracing::{debug, info, trace, warn};

/// Execution drops logged so far (the first 20 are logged with their error).
static BUILD_DROPS_LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

type Factory = <N42EvmConfig as ConfigureEvm>::BlockExecutorFactory;

/// `txs` as the pool's own transaction type, when it is the frame queue's.
fn downcast_pool_txs<T: PoolTransaction + 'static>(
    txs: Vec<crate::frame_queue::QueuedTx>,
) -> Option<Vec<Arc<ValidPoolTransaction<T>>>> {
    let any: Box<dyn std::any::Any> = Box::new(txs);
    any.downcast::<Vec<Arc<ValidPoolTransaction<T>>>>()
        .ok()
        .map(|txs| *txs)
}

fn flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| value == "1")
}

/// The builder's parts, taken by value so that nothing of it outlives the
/// call.
/// Moves the executed candidates, `order` of `candidates`, into the block's
/// transactions in that order.
///
/// A full block's transfers are tens of megabytes of transactions. Moved one
/// after another into a vector that grows as it goes, they took as long as
/// the merge of the block's execution (18 ms of a 79 ms prefix); when every
/// candidate executed, which is the block the batches fill, they are moved
/// side by side into room made once.
fn move_executed<T: Send>(
    mut candidates: Vec<std::sync::OnceLock<T>>,
    order: &[usize],
    transactions: &mut Vec<T>,
) {
    use rayon::prelude::*;
    transactions.reserve(order.len());
    if order.len() >= 4_096 && every_candidate(&candidates, order) {
        transactions.par_extend(candidates.into_par_iter().map(|candidate| {
            candidate.into_inner().expect("every candidate was converted: checked above")
        }));
        return;
    }
    for &index in order {
        if let Some(tx) = candidates[index].take() {
            transactions.push(tx);
        }
    }
}

/// Whether the block holds every candidate, in the candidates' order.
fn every_candidate<T>(candidates: &[std::sync::OnceLock<T>], order: &[usize]) -> bool {
    order.len() == candidates.len()
        && order.iter().enumerate().all(|(at, &index)| at == index)
        && candidates.iter().all(|candidate| candidate.get().is_some())
}

/// The executed candidates in block order, split into the body and its
/// senders: one move of a full block's tens of MB, on the build pool.
fn split_executed(
    mut candidates: Vec<std::sync::OnceLock<Recovered<N42TxEnvelope>>>,
    order: &[usize],
) -> (Vec<N42TxEnvelope>, Vec<Address>) {
    if order.len() >= 4_096 && every_candidate(&candidates, order) {
        use rayon::prelude::*;
        let mut split = (Vec::new(), Vec::new());
        n42_execution::parallel_common::build_pool().install(|| {
            candidates
                .into_par_iter()
                .map(|candidate| {
                    candidate
                        .into_inner()
                        .expect("every candidate was converted: checked above")
                        .into_parts()
                })
                .unzip_into_vecs(&mut split.0, &mut split.1);
        });
        return split;
    }
    order
        .iter()
        .filter_map(|&index| candidates[index].take())
        .map(|tx| tx.into_parts())
        .unzip()
}

/// The late body of a detached prefix, when it has one.
fn kept_apart_body(detached: &mut Option<Detached>) -> Option<&mut LateBody> {
    detached.as_mut().and_then(|detached| detached.late_body.as_mut())
}

/// A sharded prefix handed to the executor without its state
/// ([`parallel_build::commit_detached`]): its receipts and gas, spliced into
/// the finished output, and its changes kept by shard.
struct Detached {
    receipts: DetachedReceipts,
    gas_used: u64,
    shards: Arc<n42_execution::sharded_output::ShardedOutput>,
    /// `N42_ROOT_OPS_EARLY`: the shards' QMDB operations, sorted, derived
    /// from the end of the run on.
    early_ops: Option<EarlyOps>,
    touched: Vec<(Address, evm2::evm::AccountInfo)>,
    /// `N42_EARLY_FINISH`: the prefix's transaction hashes, in block order,
    /// and its transactions, moved into the body beside the root job.
    late_body: Option<LateBody>,
}

/// A sharded prefix's transactions not yet in the block's body.
struct LateBody {
    hashes: Vec<B256>,
    candidates: Vec<std::sync::OnceLock<Recovered<N42TxEnvelope>>>,
    order: Vec<usize>,
}

/// `N42_EARLY_FINISH=1` (off by default, with `N42_COMMIT_ONE_PASS=1`): a
/// sharded prefix records only its hashes before the executor finishes, so
/// the QMDB root job starts right after the run; the receipts are made and
/// the transactions moved into the body while it runs.
/// The run's per-candidate slots for the transaction as the block carries
/// it. A full block's are ~190k slots of a few hundred bytes, fresh pages
/// written on the build thread (~15 ms). With `N42_SLOTS_AHEAD=1` (off by
/// default) the next block's are made, pages written, on a background
/// thread once a block takes its own; a block of another size makes fresh
/// ones.
mod slots_ahead {
    use alloy_consensus::transaction::Recovered;
    use n42_tx_types::N42TxEnvelope;
    use std::sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    };

    type Slots = Vec<OnceLock<Recovered<N42TxEnvelope>>>;

    static READY: Mutex<Option<Slots>> = Mutex::new(None);
    static MAKING: AtomicBool = AtomicBool::new(false);

    fn enabled() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("N42_SLOTS_AHEAD").is_ok_and(|v| v == "1"))
    }

    fn make(len: usize) -> Slots {
        (0..len).map(|_| OnceLock::new()).collect()
    }

    /// `len` empty slots: the ones made ahead when they fit.
    pub(super) fn take(len: usize) -> Slots {
        if !enabled() {
            return make(len);
        }
        let ready = READY.lock().unwrap_or_else(|e| e.into_inner()).take();
        let slots = match ready {
            Some(slots) if slots.len() == len => slots,
            _ => make(len),
        };
        if !MAKING.swap(true, Ordering::AcqRel) {
            let spawned = std::thread::Builder::new()
                .name("slots-ahead".into())
                .spawn(move || {
                    let next = make(len);
                    *READY.lock().unwrap_or_else(|e| e.into_inner()) = Some(next);
                    MAKING.store(false, Ordering::Release);
                });
            if spawned.is_err() {
                MAKING.store(false, Ordering::Release);
            }
        }
        slots
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn slots_made_ahead_are_empty_and_of_the_asked_length() {
            for len in [3, 3, 5, 3] {
                let slots = super::take(len);
                assert_eq!(slots.len(), len);
                assert!(slots.iter().all(|slot| slot.get().is_none()));
            }
        }
    }
}

/// `N42_ROOT_OPS_EARLY=1` (off by default): a sharded prefix's QMDB
/// operations are derived and sorted on their own thread from the end of the
/// parallel run, beside the commit and the finish; the root job then only
/// replaces the accounts the executor decided
/// ([`crate::qmdb_state::gov5_block_operations_from_early`]).
fn root_ops_early_enabled() -> bool {
    static EARLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *EARLY.get_or_init(|| flag("N42_ROOT_OPS_EARLY"))
}

fn early_finish_enabled() -> bool {
    static EARLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *EARLY.get_or_init(|| flag("N42_EARLY_FINISH"))
}

/// A sharded prefix's sorted QMDB operations, made with its run or being made
/// on a thread of their own.
enum EarlyOps {
    Made(Vec<QmdbOperation>),
    Job(std::thread::JoinHandle<Vec<QmdbOperation>>),
}

/// The QMDB operations of a run's `shards`, sorted by key.
pub(crate) fn early_operations(shards: &n42_execution::sharded_output::ShardedOutput) -> Vec<QmdbOperation> {
    let started = std::time::Instant::now();
    let mut operations = crate::qmdb_state::gov5_qmdb_operations(shards);
    let made_us = started.elapsed().as_micros() as u64;
    rayon::slice::ParallelSliceMut::par_sort_unstable_by_key(operations.as_mut_slice(), |operation| operation.key);
    if n42_execution::batch_profile::enabled() {
        tracing::info!(
            target: "n42::cl::payload",
            made_us,
            sorted_us = started.elapsed().as_micros() as u64 - made_us,
            operations = operations.len(),
            "N42_ROOT_OPS_EARLY: early operations made"
        );
    }
    operations
}

/// An executed transfer's hash, type and fee, from its transaction, in a
/// block with `base_fee`.
pub(crate) fn transfer_info(
    tx: Option<&Recovered<N42TxEnvelope>>,
    base_fee: u64,
    gas_used: u64,
) -> Result<(B256, n42_tx_types::N42TxType, U256), parallel_build::Refused> {
    let tx = tx.ok_or_else(|| {
        parallel_build::Refused::Commit("an executed transfer was not converted".to_owned())
    })?;
    let fee = tx.effective_tip_per_gas(base_fee).ok_or_else(|| {
        parallel_build::Refused::Commit("invalid executed transfer fee".to_owned())
    })?;
    Ok((*tx.tx_hash(), tx.tx_type(), U256::from(fee) * U256::from(gas_used)))
}

static DEFER_RECEIPTS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// A sharded prefix's receipts: made, or being made on their own thread
/// (`N42_DEFER_RECEIPTS=1`, off by default) while the state root is derived.
enum DetachedReceipts {
    Made(Vec<n42_tx_types::Receipt>),
    Pending(std::thread::JoinHandle<Vec<n42_tx_types::Receipt>>),
    /// Made at the finish, beside the root job (`N42_EARLY_FINISH`).
    Late(Box<dyn FnOnce() -> Vec<n42_tx_types::Receipt> + Send>),
}

#[expect(clippy::type_complexity)]
fn into_parts<'a, F, E, A, N>(
    builder: BasicBlockBuilder<'a, F, E, A, N>,
) -> (
    E,
    F::EvmEnv,
    Vec<Recovered<reth_primitives_traits::TxTy<N>>>,
    F::ExecutionCtx<'a>,
    &'a reth_primitives_traits::SealedHeader<reth_primitives_traits::HeaderTy<N>>,
    &'a A,
)
where
    F: reth_evm::BlockExecutorFactory + 'a,
    N: reth_primitives_traits::NodePrimitives,
{
    let BasicBlockBuilder {
        executor,
        evm_env,
        transactions,
        ctx,
        parent,
        assembler,
    } = builder;
    (executor, evm_env, transactions, ctx, parent, assembler)
}

pub(crate) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| flag("N42_PARALLEL_BUILD"))
}

/// `N42_GRAFT_STREAM=1` grafted each batch's bundle into the block's live
/// state as the batch ended. The batches' changes are now merged once and
/// folded into the finished bundle, so there is nothing to stream into: the
/// switch is reported once and changes nothing.
fn warn_graft_stream() {
    static REPORTED: std::sync::Once = std::sync::Once::new();
    REPORTED.call_once(|| {
        if flag("N42_GRAFT_STREAM") {
            warn!(
                target: "n42::payload",
                "N42_GRAFT_STREAM=1 has no effect: the transfer batches are merged once and folded into the block's bundle at its end"
            );
        }
    });
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn build_with_parallel<Client, Pool, F>(
    evm_config: N42EvmConfig,
    client: Client,
    pool: Pool,
    builder_config: EthereumBuilderConfig,
    args: BuildArguments<EthPayloadAttributes, N42BuiltPayload>,
    best_txs: F,
    parallel: bool,
    deferrals: &crate::native_payload::AuthorityDeferrals,
) -> Result<BuildOutcome<N42BuiltPayload>, PayloadBuilderError>
where
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec: EthereumHardforks>,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = N42TxEnvelope> + 'static>,
    F: FnOnce(BestTransactionsAttributes) -> BestTransactionsIter<Pool>,
{
    // Profile 1 builds with the sequential builder, which applies the
    // deferred includability filter (design 3.3) per transaction.
    if !parallel
        || n42_chainspec::profile1::genesis_declares_profile(client.chain_spec().genesis())
    {
        return default_n42_payload(
            evm_config,
            client,
            pool,
            builder_config,
            args,
            best_txs,
            deferrals,
        );
    }
    warn_graft_stream();
    let BuildArguments {
        mut cached_reads,
        execution_cache,
        state_root_handle,
        config,
        cancel,
        best_payload,
    } = args;
    let PayloadConfig {
        parent_header,
        attributes,
        payload_id,
        ..
    } = config;
    let skip_state_root = builder_config.skip_state_root;
    let setup_start = std::time::Instant::now();
    // The batches' changes reach the block's bundle at its end and are not
    // streamed to the incremental root job transaction by transaction. Drop
    // its hook and receiver and compute the complete root at finish.
    drop(state_root_handle);

    // An own block that is sealed but not yet in the engine is read from
    // its published output (`N42_BUILD_ON_OUTPUT=1`).
    let state_provider = crate::build_on_output::parent_state(&client, parent_header.hash())?;
    let evm_state_provider = (&state_provider).into_evm_state_provider();
    let cached_state_provider = execution_cache.map(|execution_cache| {
        CachedStateProvider::new(
            &evm_state_provider,
            execution_cache.cache().clone(),
            // It's ok to recreate the cache every time, because it's cheap to do so for a vanilla
            // Ethereum builder every 12s.
            Some(CachedStateMetrics::zeroed(
                CachedStateMetricsSource::Builder,
            )),
        )
    });
    let state = StateProviderDatabase::new(
        cached_state_provider
            .as_ref()
            .map(|provider| provider as &dyn EvmStateProvider)
            .unwrap_or(&evm_state_provider),
    );
    let setup_provider_ms = setup_start.elapsed().as_millis() as u64;
    let chain_spec = client.chain_spec();
    let is_amsterdam = chain_spec.is_amsterdam_active_at_timestamp(attributes.timestamp());
    let gas_limit = builder_config
        .gas_limit_with_target(parent_header.gas_limit, attributes.target_gas_limit());
    let blob_params = chain_spec.blob_params_at_timestamp(attributes.timestamp());

    debug!(
        target: "payload_builder",
        id = %payload_id,
        parent_header = ?parent_header.hash(),
        parent_number = parent_header.number,
        "building payload"
    );

    let cached_db = cached_reads.as_db_mut(state);
    let evm_config = evm_config.with_jit_support();
    let next_block_env_attributes = NextBlockEnvAttributes {
        timestamp: attributes.timestamp(),
        suggested_fee_recipient: attributes.suggested_fee_recipient,
        prev_randao: attributes.prev_randao,
        gas_limit,
        parent_beacon_block_root: attributes.parent_beacon_block_root(),
        withdrawals: attributes.withdrawals.clone().map(Into::into),
        extra_data: builder_config.extra_data.clone(),
        slot_number: attributes.slot_number(),
    };
    let batch_env = evm_config
        .next_evm_env(&parent_header, &next_block_env_attributes)
        .map_err(PayloadBuilderError::other)?;
    // `N42_EXECUTE_AHEAD=1`: the child's environment derives from these.
    let ahead_attributes = crate::execute_ahead::enabled().then(|| next_block_env_attributes.clone());
    let ctx = evm_config
        .context_for_next_block(&parent_header, next_block_env_attributes)
        .map_err(PayloadBuilderError::other)?;
    let evm = evm_config.evm_with_env(cached_db, batch_env.clone());
    // Built by hand rather than through `builder_for_next_block`: the prefix
    // and the H2-v4 finish below need the executor and the builder's parts.
    let mut builder = BasicBlockBuilder::<Factory, _, _, N42Primitives>::new(
        evm_config.block_executor_factory(),
        evm_config.block_assembler(),
        evm,
        batch_env.clone(),
        &parent_header,
        ctx,
    );
    if is_amsterdam {
        builder.executor_mut().enable_block_access_list_builder();
    }
    let base_fee = builder.evm_env().block_base_fee();
    let blob_fee = blob_params
        .as_ref()
        .map(|_| builder.evm_env().block_blob_base_fee());
    let separate_block_gas = builder.evm_env().uses_separate_block_gas();
    let regular_gas_limit_cap = builder.evm_env().regular_gas_limit_cap();

    let setup_env_ms = setup_start.elapsed().as_millis() as u64 - setup_provider_ms;
    let best_start = std::time::Instant::now();
    let mut best_txs = best_txs(BestTransactionsAttributes::new(base_fee, blob_fee));
    let setup_best_ms = best_start.elapsed().as_millis() as u64;

    let pre_execution_start = std::time::Instant::now();
    builder.apply_pre_execution_changes().map_err(|err| {
        warn!(target: "payload_builder", %err, "failed to apply pre-execution changes");
        PayloadBuilderError::Internal(err.into())
    })?;
    let setup_pre_execution_ms = pre_execution_start.elapsed().as_millis() as u64;

    let mut total_fees = U256::ZERO;
    let mut cumulative_tx_gas_used = 0u64;
    let mut block_regular_gas_used = 0u64;
    let mut block_state_gas_used = 0u64;
    // initialize empty blob sidecars at first. If cancun is active then this will be populated by
    // blob sidecars if any.
    let mut blob_sidecars = BlobSidecars::Empty;
    let mut block_blob_count = 0;
    let mut block_transactions_rlp_length = 0;
    let protocol_max_blob_count = blob_params
        .as_ref()
        .map(|params| params.max_blob_count)
        .unwrap_or_default();
    // Apply user-configured blob limit (EIP-7872)
    // Per EIP-7872: if the minimum is zero, set it to one
    let max_blob_count = builder_config
        .max_blobs_per_block
        .map(|user_limit| std::cmp::min(user_limit, protocol_max_blob_count).max(1))
        .unwrap_or(protocol_max_blob_count);
    let is_osaka = chain_spec.is_osaka_active_at_timestamp(attributes.timestamp());
    // AM2: `hotstuff.maxBlockBytes` on Profile 1, the 8 MiB cap from Osaka otherwise.
    let block_size_limit =
        n42_chainspec::profile1::installed_block_rlp_size_limit(is_osaka, MAX_RLP_BLOCK_SIZE);
    let withdrawals_rlp_length = attributes
        .withdrawals
        .as_ref()
        .map(|withdrawals| withdrawals.length())
        .unwrap_or(0);

    // N42: per-block transaction count limit to prevent oversized blocks.
    static MAX_TXS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let max_txs_per_block = *MAX_TXS.get_or_init(|| {
        std::env::var("N42_MAX_TXS_PER_BLOCK")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(80_000)
    });
    // N42: build time budget — stop packing when exceeded (checked every 256 txs).
    static BUILD_BUDGET_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let build_time_budget = std::time::Duration::from_millis(*BUILD_BUDGET_MS.get_or_init(|| {
        std::env::var("N42_BUILD_TIME_BUDGET_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1000u64)
    }));
    let mut tx_count: usize = 0;

    let packing_start = std::time::Instant::now();
    let setup_ms = setup_start.elapsed().as_millis() as u64;
    let mut evm_exec_total = std::time::Duration::ZERO;
    let mut iter_total = std::time::Duration::ZERO;
    let mut consensus_total = std::time::Duration::ZERO;

    // Stop processing new arrivals during packing. The iterator already holds
    // a snapshot; new txs arriving mid-pack only add overhead via broadcast
    // channel polling.
    best_txs.no_updates();

    // False once a batch was handed over without its accounts in the
    // executor's cache: nothing may then read them from it.
    let mut serial_allowed = true;
    // Transactions root of a block that is exactly the parallel prefix, derived
    // on a helper thread while the prefix is committed: (transaction count, job).
    let mut early_transactions_root: Option<(usize, std::thread::JoinHandle<B256>)> = None;
    // N42_E1_SHARDED_OUTPUT=1: a prefix that fills the block keeps the
    // batches' changes sharded (REFACTOR-E1 rev 2), for a block whose roots
    // the H2-v4 normalization replaces and whose QMDB root this builder
    // derives; its receipts are spliced in at the finish.
    let shard_output = n42_execution::sharded_output::enabled()
        && skip_state_root
        && !is_amsterdam
        && crate::payload::builder_state_root_replaced()
        && !n42_consensus_service::orchestrator::shared_execution_enabled()
        && crate::payload::builder_qmdb_store().is_some();
    let mut detached: Option<Detached> = None;
    let mut replay = std::collections::VecDeque::new();
    // The batches reproduce Cancun to Osaka; Amsterdam's block access list
    // needs every transaction's own changes.
    if chain_spec.is_cancun_active_at_timestamp(attributes.timestamp()) && !is_amsterdam {
        let beneficiary = batch_env.block.beneficiary;
        let mut candidates = Vec::new();
        let mut keys = Vec::new();
        let mut lengths = Vec::new();
        let mut reserved_gas = 0u64;
        let mut reserved_rlp = 0usize;
        let sized = block_size_limit.is_some();
        let params = crate::prefix_ahead::Params {
            gas_limit,
            block_size_limit,
            withdrawals_rlp_length,
            beneficiary,
            max_txs: max_txs_per_block,
        };
        // Candidates handed out ahead of the pool iterator: a prefix collected
        // ahead whose checks used other parameters, walked again in order.
        let mut front = std::collections::VecDeque::new();
        // `N42_PREFIX_AHEAD=1`: the prefix was collected while the parent
        // executed (see `prefix_ahead`).
        let mut ended = false;
        // The sender partition made with a prefix collected ahead, for its
        // keys as they are.
        let mut pre_groups = None;
        // The collected candidates already converted, in order.
        let mut pre_converted = None;
        // The prefix taken whole, as collected: its count.
        let mut whole_prefix = None;
        // Where prefix-ahead collects this block's child from.
        let mut child_start = None;
        if let Some(collected) = crate::prefix_ahead::take_current() {
            if collected.params == params {
                let stopped = collected.stopped.map(|tx| vec![tx]).unwrap_or_default();
                match (
                    downcast_pool_txs::<Pool::Transaction>(collected.candidates),
                    downcast_pool_txs::<Pool::Transaction>(stopped),
                ) {
                    (Some(taken), Some(stopped)) => {
                        metrics::counter!("n42_prefix_ahead_used_total").increment(1);
                        candidates = taken;
                        whole_prefix = Some(candidates.len());
                        pre_groups = collected.groups;
                        pre_converted = collected.converted;
                        keys = collected.keys;
                        lengths = collected.lengths;
                        reserved_gas = collected.reserved_gas;
                        reserved_rlp = collected.reserved_rlp;
                        if !stopped.is_empty() {
                            replay.extend(stopped);
                            ended = true;
                        }
                    }
                    _ => {
                        warn!(target: "n42::payload", "a prefix collected ahead had another pool type")
                    }
                }
            } else {
                metrics::counter!("n42_prefix_ahead_refused_total").increment(1);
                if let Some(handed) =
                    downcast_pool_txs::<Pool::Transaction>(collected.into_handed_transactions())
                {
                    front.extend(handed);
                }
            }
        }
        while !ended && candidates.len() < max_txs_per_block {
            if cancel.is_cancelled() {
                return Ok(BuildOutcome::Cancelled);
            }
            if packing_start.elapsed() >= build_time_budget {
                break;
            }
            let Some(pool_tx) = front.pop_front().or_else(|| best_txs.next()) else {
                break;
            };
            let Some((to, plain, length)) =
                crate::prefix_ahead::check(&pool_tx, beneficiary, sized)
            else {
                replay.push_back(pool_tx);
                break;
            };
            // Reserve declared gas, which bounds actual gas even when candidates
            // are refused. The ordinary loop can spend any unused capacity later.
            let fits = crate::prefix_ahead::fits(
                &params,
                reserved_gas,
                reserved_rlp,
                pool_tx.gas_limit(),
                length,
            );
            if !plain || !fits {
                replay.push_back(pool_tx);
                break;
            }
            reserved_gas += pool_tx.gas_limit();
            reserved_rlp += length;
            keys.push((pool_tx.sender(), to));
            lengths.push(length);
            candidates.push(pool_tx);
        }
        // Not reached by the prefix: replayed in order after what ended it.
        replay.extend(front);
        // A full prefix ended at a known place of the frame queue: collect the
        // next block's from there while this one executes.
        if crate::prefix_ahead::enabled()
            && crate::payload::frame_frontier_enabled()
            && crate::frame_queue::frame_queue_enabled()
            && candidates.len() >= max_txs_per_block
            && replay.is_empty()
            && let Some(start) = crate::prefix_ahead::last_handed()
        {
            crate::prefix_ahead::spawn(crate::frame_queue::FrameQueue::global(), start, params);
            child_start = Some(start);
        }
        let collect_ms = packing_start.elapsed().as_secs_f64() * 1000.0;
        if candidates.len() >= 10_000 {
            metrics::histogram!("n42_parallel_prefix_collect_ms").record(collect_ms);
            tracing::info!(
                target: "payload_builder",
                candidates = candidates.len(),
                collect_ms,
                "N42_PREFIX_COLLECT: prefix candidates taken from the pool"
            );
        }
        if !candidates.is_empty() {
            let batch_started = std::time::Instant::now();
            // Each candidate as the block carries it, kept from its
            // conversion on the batch's thread.
            let slots_started = std::time::Instant::now();
            // Slot i is candidate i's: the converted ones are the first
            // candidates, any added after them are converted in the run.
            let consensus = match pre_converted.take().filter(|slots: &Vec<_>| slots.len() <= candidates.len()) {
                Some(mut slots) => {
                    slots.resize_with(candidates.len(), std::sync::OnceLock::new);
                    slots
                }
                None => slots_ahead::take(candidates.len()),
            };
            let slots_ms = slots_started.elapsed().as_millis() as u64;
            let convert = |i: usize| {
                let tx = consensus[i].get_or_init(|| candidates[i].to_consensus());
                Recovered::new_unchecked(n42_tx_types::execution::evm_tx_of(tx.inner()), tx.signer())
            };
            // Every batch reads the block's parent. A pre-execution system
            // call that changed a batch account is caught by the cache half
            // below, and the candidates then run serially.
            let open = || {
                let provider =
                    crate::build_on_output::parent_state(&client, parent_header.hash()).ok()?;
                Some(StateProviderDatabase::new(provider.into_evm_state_provider()))
            };
            // N42_GRAFT_NO_CACHE=1: a batch that fills the block, in a block
            // without withdrawals, is not written into the executor's cache.
            // Nothing may read a batch account from the executor afterwards,
            // so the serial loop below does not run for such a block.
            static NO_CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let keeps_cache = !(*NO_CACHE.get_or_init(|| flag("N42_GRAFT_NO_CACHE"))
                && candidates.len() >= max_txs_per_block
                && attributes
                    .withdrawals
                    .as_ref()
                    .is_none_or(|withdrawals| withdrawals.is_empty()));
            static ROOT_EARLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if !keeps_cache && *ROOT_EARLY.get_or_init(|| flag("N42_TX_ROOT_EARLY")) {
                // No serial transaction follows a prefix that drops the cache
                // copy, so the candidates are the block's whole transaction
                // list when all of them execute. Hash them beside the execution.
                let pooled = candidates.clone();
                let job = std::thread::Builder::new()
                    .name("tx-root".into())
                    .spawn(move || {
                        let started = std::time::Instant::now();
                        // The ordered trie on the rayon pool: one thread took
                        // about 150 ms of a full block, the finish's longest wait.
                        let root = n42_execution::ordered_root::ordered_trie_root_parallel(
                            pooled.len(),
                            |i, out| {
                                alloy_eips::eip2718::Encodable2718::encode_2718(
                                    pooled[i].transaction.consensus_ref().inner(),
                                    out,
                                )
                            },
                        );
                        metrics::histogram!("n42_payload_builder_tx_root_ms")
                            .record(started.elapsed().as_secs_f64() * 1000.0);
                        debug!(target: "payload_builder", tx_root_ms = started.elapsed().as_millis() as u64, "early transactions root derived");
                        root
                    })
                    .map_err(PayloadBuilderError::other)?;
                early_transactions_root = Some((candidates.len(), job));
            }
            let batch_config = parallel_build::batch_config(&evm_config);
            let direct =
                DirectTransfers::for_env(&batch_env, n42_execution::direct_transfer::shape_of);
            // `N42_EXECUTE_AHEAD=1`: the run made while the parent
            // finished, when it is this block's (see `execute_ahead`).
            let adopted = crate::execute_ahead::take_current().and_then(|taken| {
                taken.adopt(
                    parent_header.hash(),
                    candidates.len(),
                    shard_output && !keeps_cache && whole_prefix == Some(candidates.len()),
                    direct.as_ref(),
                    base_fee,
                )
            });
            // Only when no candidate was added after the collected ones.
            if adopted.is_none()
                && let Some(groups) = pre_groups.take()
                && groups.iter().map(Vec::len).sum::<usize>() == keys.len()
            {
                n42_execution::parallel_common::set_pre_partition(keys.len(), batch_env.block_env().beneficiary, groups);
            }
            let call_started = std::time::Instant::now();
            let pre_call_ms = call_started.duration_since(batch_started).as_millis() as u64;
            let mut parts_ahead = None;
            let mut ops_ahead = None;
            let run = if let Some(adopted) = adopted {
                parts_ahead = adopted.parts;
                ops_ahead = adopted.operations;
                Ok(adopted.run)
            } else if shard_output && !keeps_cache {
                parallel_build::execute_batches_sharded(
                    &batch_config,
                    &batch_env,
                    &keys,
                    &convert,
                    &open,
                    direct.as_ref(),
                )
            } else {
                parallel_build::execute_batches(
                    &batch_config,
                    &batch_env,
                    &keys,
                    &convert,
                    &open,
                    direct.as_ref(),
                )
            };
            if cancel.is_cancelled() {
                return Ok(BuildOutcome::Cancelled);
            }
            let call_ms = call_started.elapsed().as_millis() as u64;
            let run_ms = batch_started.elapsed().as_millis() as u64;
            let commit_started = std::time::Instant::now();
            // The run handed to the executor: the cache half, the receipts
            // and the merge its finish folds. A refusal that leaves the
            // executor as it was gives every candidate to the serial loop.
            let handed = run.and_then(|run| {
                let parallel_build::ParallelRun {
                    executed,
                    skipped,
                    merged,
                    sharded,
                    touched,
                    phases,
                } = run;
                let sharded = sharded.map(Arc::new);
                // `N42_EXECUTE_AHEAD=1`: a full prefix with nothing after it
                // and nothing skipped launches its child's run now, on these
                // shards.
                if let (Some(shards), Some(start), Some(attributes)) =
                    (sharded.as_ref(), child_start, ahead_attributes.as_ref())
                    && skipped.is_empty()
                    && candidates.len() >= max_txs_per_block
                    && replay.is_empty()
                {
                    crate::execute_ahead::launch(
                        &evm_config,
                        crate::execute_ahead::ChildEnv {
                            grandparent: &parent_header,
                            parent_attributes: attributes,
                            parent_base_fee: batch_env.block.basefee.saturating_to(),
                            parent_gas_used: executed.iter().map(|e| e.result.tx_gas_used()).sum(),
                        },
                        start,
                        Arc::clone(shards),
                    );
                }
                let mut early_ops = ops_ahead.take().map(EarlyOps::Made).or_else(|| sharded
                    .as_ref()
                    .filter(|_| root_ops_early_enabled() && crate::payload::builder_qmdb_store().is_some())
                    .and_then(|shards| {
                        let shards = Arc::clone(shards);
                        std::thread::Builder::new()
                            .name("root-ops-early".into())
                            .spawn(move || {
                                let make = || early_operations(&shards);
                                // `N42_ROOT_OPS_ON_BUILD_POOL=1` (off by
                                // default): on the build pool, not the
                                // global one the node's other work shares.
                                if flag("N42_ROOT_OPS_ON_BUILD_POOL") {
                                    n42_execution::parallel_common::build_pool().install(make)
                                } else {
                                    make()
                                }
                            })
                            .ok()
                            .map(EarlyOps::Job)
                    }));
                // Each transfer's hash, type and fee, from its transaction.
                let info = |index: usize, gas_used: u64| {
                    transfer_info(consensus[index].get(), base_fee, gas_used)
                };
                // `N42_COMMIT_ONE_PASS=1` (off by default): a sharded prefix's
                // hashes, fees and receipts in one parallel pass over the
                // results, none of them moved on this thread.
                static ONE_PASS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                if *ONE_PASS.get_or_init(|| flag("N42_COMMIT_ONE_PASS"))
                    && !*DEFER_RECEIPTS.get_or_init(|| flag("N42_DEFER_RECEIPTS"))
                    && let Some(shards) = sharded
                {
                    let order: Vec<usize> = executed.iter().map(|executed| executed.index).collect();
                    let touched_kept = builder.executor.keeps_touched();
                    if early_finish_enabled() {
                        let (late, committed, fees, hashes) = match parts_ahead.take() {
                            Some(parts) => parallel_build::commit_late_parts(&mut builder.executor, executed, parts)?,
                            None => parallel_build::commit_detached_late(&mut builder.executor, executed, info)?,
                        };
                        let detached = Detached {
                            receipts: DetachedReceipts::Late(Box::new(move || late.make())),
                            gas_used: committed.gas_used,
                            shards,
                            early_ops: early_ops.take(),
                            touched: if touched_kept { touched } else { Vec::new() },
                            late_body: Some(LateBody { hashes, candidates: Vec::new(), order: Vec::new() }),
                        };
                        return Ok((order, skipped, fees, committed, phases, Some(detached)));
                    }
                    let (receipts, committed, fees) =
                        parallel_build::commit_detached_with(&mut builder.executor, executed, info)?;
                    let touched = if touched_kept { touched } else { Vec::new() };
                    let detached = Detached {
                        receipts: DetachedReceipts::Made(receipts),
                        gas_used: committed.gas_used,
                        shards,
                        early_ops: early_ops.take(),
                        touched,
                        late_body: None,
                    };
                    return Ok((order, skipped, fees, committed, phases, Some(detached)));
                }
                // Each transfer's hash, type and fee are read out of its
                // transaction side by side: one after another, a full block's
                // 95,000 scattered transactions took about 4 ms.
                let entries_started = std::time::Instant::now();
                let spent: Vec<(usize, u64)> = executed
                    .iter()
                    .map(|executed| (executed.index, executed.result.tx_gas_used()))
                    .collect();
                let entries = {
                    use rayon::prelude::*;
                    spent
                        .par_iter()
                        .with_min_len(2048)
                        .map(|&(index, gas_used)| info(index, gas_used))
                        .collect::<Result<Vec<_>, parallel_build::Refused>>()?
                };
                let entries_ms = entries_started.elapsed().as_secs_f64() * 1000.0;
                let fees = entries
                    .iter()
                    .fold(U256::ZERO, |fees, (_, _, fee)| fees + *fee);
                let order: Vec<usize> = spent.iter().map(|(index, _)| *index).collect();
                let results = entries
                    .into_iter()
                    .zip(executed)
                    .map(|((hash, tx_type, _), executed)| (hash, tx_type, executed.result));
                if let Some(shards) = sharded {
                    let detached_started = std::time::Instant::now();
                    let profile = n42_execution::batch_profile::enabled();
                    let results: Vec<_> = results.collect();
                    let results_ms = detached_started.elapsed().as_secs_f64() * 1000.0;
                    // The receipts are made here and spliced in at the
                    // finish; the state stays in the shards.
                    let (receipts, committed) = if *DEFER_RECEIPTS.get_or_init(|| flag("N42_DEFER_RECEIPTS")) {
                        let (receipts, committed) = parallel_build::commit_detached_deferred::<
                            _,
                            parallel_build::TypesOf<N42EvmConfig>,
                        >(&mut builder.executor, results)?;
                        (DetachedReceipts::Pending(receipts), committed)
                    } else {
                        let (receipts, committed) = parallel_build::commit_detached::<
                            _,
                            parallel_build::TypesOf<N42EvmConfig>,
                        >(&mut builder.executor, results)?;
                        (DetachedReceipts::Made(receipts), committed)
                    };
                    if profile {
                        info!(target: "n42::payload", entries_ms, results_ms,
                            detached_ms = detached_started.elapsed().as_secs_f64() * 1000.0,
                            "N42_COMMIT_PROFILE: sharded prefix commit stages");
                    }
                    let touched = if builder.executor.keeps_touched() { touched } else { Vec::new() };
                    let detached = Detached {
                        receipts,
                        gas_used: committed.gas_used,
                        shards,
                        early_ops: early_ops.take(),
                        touched,
                        late_body: None,
                    };
                    return Ok((order, skipped, fees, committed, phases, Some(detached)));
                }
                let scope = if keeps_cache {
                    CacheScope::All
                } else {
                    CacheScope::Only(&[])
                };
                let committed =
                    parallel_build::commit_run(&mut builder.executor, results, merged, touched, scope)?;
                Ok((order, skipped, fees, committed, phases, None))
            });
            let commit_ms = commit_started.elapsed().as_millis() as u64;
            match handed {
                Ok((order, skipped, fees, committed, phases, kept_apart)) => {
                    detached = kept_apart;
                    let accepted = order.len();
                    // The job hashed every candidate; its root stands only if
                    // all of them executed (they keep candidate order in the
                    // block).
                    if accepted != candidates.len() {
                        early_transactions_root = None;
                    }
                    total_fees += fees;
                    cumulative_tx_gas_used += committed.gas_used;
                    block_regular_gas_used += committed.regular_gas_used;
                    block_state_gas_used += committed.state_gas_used;
                    block_transactions_rlp_length +=
                        order.iter().map(|&index| lengths[index]).sum::<usize>();
                    let moved_started = std::time::Instant::now();
                    match kept_apart_body(&mut detached) {
                        // Moved into the body at the finish.
                        Some(late) => {
                            late.candidates = consensus;
                            late.order = order.clone();
                        }
                        None => move_executed(consensus, &order, &mut builder.transactions),
                    }
                    let moved_ms = moved_started.elapsed().as_millis() as u64;
                    serial_allowed = keeps_cache;
                    tx_count = accepted;
                    let tail = std::mem::take(&mut replay);
                    replay.extend(skipped.iter().map(|&i| candidates[i].clone()));
                    replay.extend(tail);
                    evm_exec_total += batch_started.elapsed();
                    metrics::counter!("n42_parallel_payload_executed_total")
                        .increment(accepted as u64);
                    metrics::histogram!("n42_parallel_payload_batch_ms")
                        .record(batch_started.elapsed().as_secs_f64() * 1_000.0);
                    info!(target: "n42::payload", accepted, skipped = replay.len(),
                        batches = phases.batches,
                        run_ms,
                        pre_call_ms,
                        slots_ms,
                        call_ms,
                        inner_ms = phases.inner_ms,
                        commit_ms,
                        keeps_cache,
                        total_ms = batch_started.elapsed().as_millis() as u64,
                        partition_ms = phases.partition_ms,
                        groups_ms = phases.groups_ms,
                        open_ms_sum = phases.open_ms_sum,
                        run_ms_sum = phases.run_ms_sum,
                        batch_merge_ms_sum = phases.batch_merge_ms_sum,
                        batch_ms_max = phases.batch_ms_max,
                        collect_ms = phases.collect_ms,
                        merge_ms = phases.merge_ms,
                        moved_ms,
                        direct_hits = phases.direct_hits,
                        direct_delegated = phases.direct_delegated,
                        "parallel transfer prefix executed; not a consensus commit");
                }
                Err(refused) if refused.executor_untouched() => {
                    // Nothing of the run was kept: the serial loop takes the
                    // candidates in their order.
                    early_transactions_root = None;
                    metrics::counter!("n42_parallel_payload_refused_total", "reason" => refused.reason())
                        .increment(1);
                    warn!(target: "n42::payload", %refused, candidates = candidates.len(),
                        "parallel transfer prefix refused; its candidates are built serially");
                    let tail = std::mem::take(&mut replay);
                    replay.extend(candidates);
                    replay.extend(tail);
                }
                Err(refused) => return Err(PayloadBuilderError::other(refused)),
            }
        }
    }
    let mut best_txs = ReplayTransactions {
        front: replay,
        inner: best_txs,
    };

    // `N42_SKIP_TAIL_WALK=1` (off by default): once a prefix ruled out serial
    // transactions, the walk is not asked for one more only to stop (~5 ms).
    static SKIP_TAIL_WALK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let skip_tail_walk = *SKIP_TAIL_WALK.get_or_init(|| flag("N42_SKIP_TAIL_WALK"));
    while let Some(pool_tx) = {
        let iter_start = std::time::Instant::now();
        let tx = if skip_tail_walk && !serial_allowed { None } else { best_txs.next() };
        iter_total += iter_start.elapsed();
        tx
    } {
        if tx_count >= max_txs_per_block || !serial_allowed {
            break;
        }
        // Check build time budget every 256 transactions to avoid per-tx syscall overhead.
        if tx_count & 0xFF == 0 && tx_count > 0 && packing_start.elapsed() >= build_time_budget {
            debug!(target: "payload_builder", tx_count, "build time budget exceeded, stopping packing");
            break;
        }
        // check if the job was cancelled, if so we can exit early
        if cancel.is_cancelled() {
            return Ok(BuildOutcome::Cancelled);
        }

        // ensure we still have capacity for this transaction
        let exceeds_gas_limit = if separate_block_gas {
            let regular_available = gas_limit.saturating_sub(block_regular_gas_used);
            let state_available = gas_limit.saturating_sub(block_state_gas_used);
            let regular_limit = pool_tx.gas_limit().min(regular_gas_limit_cap);
            if regular_limit > regular_available {
                Some((regular_limit, regular_available))
            } else if pool_tx.gas_limit() > state_available {
                Some((pool_tx.gas_limit(), state_available))
            } else {
                None
            }
        } else {
            let available = gas_limit.saturating_sub(cumulative_tx_gas_used);
            (pool_tx.gas_limit() > available).then_some((pool_tx.gas_limit(), available))
        };
        if let Some((transaction_gas_limit, block_available_gas)) = exceeds_gas_limit {
            // we can't fit this transaction into the block, so we need to mark it as invalid
            // which also removes all dependent transaction from the iterator before we can
            // continue
            best_txs.mark_invalid(
                &pool_tx,
                InvalidPoolTransactionError::ExceedsGasLimit(
                    transaction_gas_limit,
                    block_available_gas,
                ),
            );
            continue;
        }

        // Converted only for transactions that pass the gas check above; the
        // cost is tracked on its own.
        let consensus_start = std::time::Instant::now();
        let tx = pool_tx.to_consensus();
        consensus_total += consensus_start.elapsed();

        // The size bound (MAX_RLP_BLOCK_SIZE from Osaka, maxBlockBytes on
        // Profile 1): without one the RLP length is not computed (about 2 us
        // a transaction).
        let tx_rlp_len = if let Some(limit) = block_size_limit {
            let len = tx.inner().length();
            let estimated_block_size_with_tx =
                block_transactions_rlp_length + len + withdrawals_rlp_length + 1024; // 1Kb of overhead for the block header
            if estimated_block_size_with_tx > limit {
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::OversizedData {
                        size: estimated_block_size_with_tx,
                        limit,
                    },
                );
                continue;
            }
            len
        } else {
            0
        };

        // There's only limited amount of blob space available per block, so we need to check if
        // the EIP-4844 can still fit in the block
        let mut blob_tx_sidecar = None;
        let tx_blob_count = tx.blob_count();
        if let Some(tx_blob_count) = tx_blob_count {
            if block_blob_count + tx_blob_count > max_blob_count {
                // we can't fit this _blob_ transaction into the block, so we mark it as
                // invalid, which removes its dependent transactions from
                // the iterator. This is similar to the gas limit condition
                // for regular transactions above.
                trace!(
                    target: "payload_builder",
                    tx = ?tx.hash(),
                    ?block_blob_count,
                    "skipping blob transaction because it would exceed the max blob count per block"
                );
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::Eip4844(
                        Eip4844PoolTransactionError::TooManyEip4844Blobs {
                            have: block_blob_count + tx_blob_count,
                            permitted: max_blob_count,
                        },
                    ),
                );
                continue;
            }

            let blob_sidecar_result = 'sidecar: {
                let Some(sidecar) = pool
                    .get_blob(*tx.hash())
                    .map_err(PayloadBuilderError::other)?
                else {
                    break 'sidecar Err(Eip4844PoolTransactionError::MissingEip4844BlobSidecar);
                };

                if is_osaka {
                    if sidecar.is_eip7594() {
                        Ok(sidecar)
                    } else {
                        Err(Eip4844PoolTransactionError::UnexpectedEip4844SidecarAfterOsaka)
                    }
                } else if sidecar.is_eip4844() {
                    Ok(sidecar)
                } else {
                    Err(Eip4844PoolTransactionError::UnexpectedEip7594SidecarBeforeOsaka)
                }
            };

            blob_tx_sidecar = match blob_sidecar_result {
                Ok(sidecar) => Some(sidecar),
                Err(error) => {
                    best_txs.mark_invalid(&pool_tx, InvalidPoolTransactionError::Eip4844(error));
                    continue;
                }
            };
        }

        let miner_fee = tx.effective_tip_per_gas(base_fee);
        let tx_hash = *tx.tx_hash();
        let evm_start = std::time::Instant::now();
        let gas_output = match builder.execute_transaction(tx) {
            Ok(gas_output) => gas_output,
            Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                error, ..
            })) => {
                // Track B direct frames (coordinator 12-18): every transaction
                // dropped at execution is counted by reason; the leg stands only
                // when these counts are 0.
                let reason = if error.is_nonce_too_low() {
                    "nonce_too_low"
                } else {
                    "invalid_tx"
                };
                metrics::counter!("n42_build_tx_dropped_total", "reason" => reason).increment(1);
                if BUILD_DROPS_LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
                    tracing::warn!(target: "payload_builder", %error, ?tx_hash, reason,
                        "N42_BUILD_TX_DROPPED: transaction dropped at execution");
                }
                if error.is_nonce_too_low() {
                    // if the nonce is too low, we can skip this transaction
                    trace!(target: "payload_builder", %error, ?tx_hash, "skipping nonce too low transaction");
                } else {
                    // if the transaction is invalid, we can skip it and all of its
                    // descendants
                    trace!(target: "payload_builder", %error, ?tx_hash, "skipping invalid transaction and its descendants");
                    best_txs.mark_invalid(
                        &pool_tx,
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::TxTypeNotSupported,
                        ),
                    );
                }
                continue;
            }
            // The executor is the source of truth for block gas availability. Keep this
            // non-fatal in case local builder accounting diverges from executor rules.
            Err(BlockExecutionError::Validation(
                BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    transaction_gas_limit,
                    block_available_gas,
                },
            )) => {
                trace!(target: "payload_builder", %transaction_gas_limit, %block_available_gas, ?tx_hash, "skipping transaction exceeding block gas limit");
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::ExceedsGasLimit(
                        transaction_gas_limit,
                        block_available_gas,
                    ),
                );
                continue;
            }
            // this is an error that we should treat as fatal for this attempt
            Err(err) => return Err(PayloadBuilderError::evm(err)),
        };

        evm_exec_total += evm_start.elapsed();

        // add to the total blob gas used if the transaction successfully executed
        if let Some(blob_count) = tx_blob_count {
            block_blob_count += blob_count;

            // if we've reached the max blob count, we can skip blob txs entirely
            if block_blob_count == max_blob_count {
                best_txs.skip_blobs();
            }
        }

        block_transactions_rlp_length += tx_rlp_len;

        // update and add to total fees
        let gas_used = gas_output.tx_gas_used();
        let miner_fee = miner_fee.expect("fee is always valid; execution succeeded");
        total_fees += U256::from(miner_fee) * U256::from(gas_used);
        cumulative_tx_gas_used += gas_used;
        block_regular_gas_used += gas_output.regular_gas_used();
        block_state_gas_used += gas_output.state_gas_used();
        tx_count += 1;

        // Add blob tx sidecar to the payload.
        if let Some(sidecar) = blob_tx_sidecar {
            blob_sidecars.push_sidecar_variant(sidecar.as_ref().clone());
        }
    }


    let packing_elapsed = packing_start.elapsed();
    let other_ms = packing_elapsed
        .saturating_sub(evm_exec_total)
        .saturating_sub(iter_total)
        .saturating_sub(consensus_total)
        .as_millis() as u64;
    info!(
        target: "payload_builder",
        id = %payload_id,
        tx_count,
        cumulative_tx_gas_used,
        packing_ms = packing_elapsed.as_millis() as u64,
        evm_exec_ms = evm_exec_total.as_millis() as u64,
        pool_overhead_ms = packing_elapsed.saturating_sub(evm_exec_total).as_millis() as u64,
        iter_ms = iter_total.as_millis() as u64,
        consensus_ms = consensus_total.as_millis() as u64,
        other_ms,
        setup_ms,
        setup_provider_ms,
        setup_env_ms,
        setup_best_ms,
        setup_pre_execution_ms,
        "N42_PAYLOAD_PACK: tx packing complete"
    );

    if cancel.is_cancelled() {
        return Ok(BuildOutcome::Cancelled);
    }

    // check if we have a better block
    if !is_better_payload(best_payload.as_ref(), total_fees) {
        // Release db
        drop(builder);
        // can skip building the block
        return Ok(BuildOutcome::Aborted {
            fees: total_fees,
            cached_reads,
        });
    }

    let finish_start = std::time::Instant::now();
    let mut built_gov5_roots = None;
    let mut sharded_output = None;
    let BlockBuilderOutcome {
        execution_result,
        execution_state,
        block,
        block_access_list,
        ..
    } = if skip_state_root && !is_amsterdam && crate::payload::builder_state_root_replaced() {
        // H2-v4 normalization overwrites both the state root (QMDB root) and the
        // receipts root (Gov5 flat receipts hash) of every built block, and only
        // the normalized block is proposed. The upstream finish would still hash
        // the post state and build the MPT receipts trie; skip both. This mirrors
        // `BasicBlockBuilder::finish_with_state_root` without those two steps;
        // Amsterdam (block access lists) is excluded above and takes the
        // upstream path.
        let (executor, evm_env, transactions, ctx, parent, assembler) = into_parts(builder);
        let BlockExecutionOutput {
            state: execution_state,
            result: mut execution_result,
        } = executor.finish()?;
        // A sharded prefix: its receipts ahead of the executor's (it has
        // none of its own: nothing may follow the prefix), and the block's
        // state the shards with the executor's own changes laid over them.
        let sharded_started = std::time::Instant::now();
        // Receipts still being made: joined after the QMDB root job starts.
        let mut pending_receipts = None;
        let mut late_receipts = None;
        let mut late_body = None;
        let mut early_ops = None;
        let (execution_state, sharded_block) = match detached.take() {
            Some(Detached { receipts, gas_used, shards, early_ops: early, touched, late_body: body }) => {
                early_ops = early;
                late_body = body;
                if !execution_result.receipts.is_empty() {
                    return Err(PayloadBuilderError::other(std::io::Error::other(
                        "a transaction followed the sharded prefix",
                    )));
                }
                match receipts {
                    DetachedReceipts::Made(mut receipts) => {
                        receipts.append(&mut execution_result.receipts);
                        execution_result.receipts = receipts;
                    }
                    DetachedReceipts::Pending(job) => pending_receipts = Some(job),
                    DetachedReceipts::Late(make) => late_receipts = Some(make),
                }
                execution_result.gas_used += gas_used;
                let block = n42_execution::sharded_output::ShardedBlock::new(shards, execution_state, touched)
                    .map_err(PayloadBuilderError::other)?;
                (reth_trie_common::bundle_state::BundleState::default(), Some(Arc::new(block)))
            }
            None => (execution_state, None),
        };
        let sharded_ms = sharded_started.elapsed().as_millis() as u64;
        let executor_finish_ms = finish_start.elapsed().as_millis() as u64;
        let [finish_file_us, finish_inner_us, finish_fold_us, finish_touched_us] =
            n42_execution::restored_slots::last_finish_split_us();
        // The QMDB root that replaces this block's state root depends only on
        // the state changes, which are final here. Derive it beside the block
        // assembly instead of after the payload has been handed over.
        let qmdb_root_job = crate::payload::builder_qmdb_store()
            .filter(|_| !n42_consensus_service::orchestrator::shared_execution_enabled())
            .map(|store| {
                let context = n42_execution::restored_slots_execution_key(
                    ctx.parent_hash,
                    n42_execution::restored_slots_env_key(&evm_env.block),
                    ctx.parent_beacon_block_root,
                    ctx.withdrawals.as_deref(),
                    [],
                );
                // Before the late body is moved in, its hashes stand for it.
                let key = match &late_body {
                    Some(late) => n42_execution::restored_slots_key(context, late.hashes.iter().copied()),
                    None => n42_execution::restored_slots_key(
                        context,
                        transactions.iter().map(|tx| *tx.tx_hash()),
                    ),
                };
                (store, key, ctx.parent_hash)
            });
        let timestamp = attributes.timestamp();
        let root_chain_spec = chain_spec.as_ref();
        let bundle_state = &execution_state;
        // The QMDB operations' accounts: the sharded block's, or the bundle's.
        let operations_from: &dyn crate::qmdb_state::BlockAccounts = match &sharded_block {
            Some(block) => block.as_ref(),
            None => bundle_state,
        };
        let sharded_view = sharded_block.as_deref();
        let (qmdb_root, block, receipts_root) = std::thread::scope(|scope| {
            let qmdb_root = qmdb_root_job.map(|(store, key, parent_hash)| {
                scope.spawn(move || {
                    let started = std::time::Instant::now();
                    let restored = n42_execution::restored_slots_for(key).unwrap_or_default();
                    let early = early_ops.and_then(|early| match early {
                        EarlyOps::Made(operations) => Some(operations),
                        EarlyOps::Job(job) => job.join().ok(),
                    });
                    let operations = match (early, sharded_view) {
                        (Some(early), Some(block)) => crate::qmdb_state::gov5_block_operations_from_early(
                            block,
                            early,
                            &restored,
                            root_chain_spec,
                            timestamp,
                        ),
                        _ => crate::exec_cache::gov5_sorted_operations(
                            operations_from,
                            &restored,
                            root_chain_spec,
                            timestamp,
                        ),
                    };
                    let operations_ms = started.elapsed().as_secs_f64() * 1000.0;
                    // A parent built just before this block may still be
                    // committing its own candidate, the one the store holds.
                    let waited = std::time::Instant::now();
                    crate::build_on_output::wait_parent_committed(store, parent_hash);
                    let parent_wait_ms = waited.elapsed().as_secs_f64() * 1000.0;
                    let profiled = n42_execution::batch_profile::enabled();
                    if profiled {
                        let _ = n42_twig_core::qmdb_leaf_tree::apply_profile::take();
                    }
                    let root = store.prepare_bound_candidate(parent_hash, operations, key);
                    if crate::build_on_output::commit_parts_ahead()
                        && root.is_ok()
                        && let Err(error) = store.prepare_commit_parts(parent_hash, key)
                    {
                        warn!(target: "payload_builder", %error, "commit parts not made ahead");
                    }
                    if profiled {
                        let [leaves_us, index_us, slots_us, root_us] =
                            n42_twig_core::qmdb_leaf_tree::apply_profile::take();
                        tracing::info!(
                            target: "n42::cl::payload",
                            leaves_us,
                            index_us,
                            slots_us,
                            root_us,
                            "N42_QMDB_APPLY_PROFILE: root job apply stages"
                        );
                    }
                    metrics::histogram!("n42_payload_builder_qmdb_root_ms")
                        .record(started.elapsed().as_secs_f64() * 1000.0);
                    (root, [operations_ms, parent_wait_ms, started.elapsed().as_secs_f64() * 1000.0])
                })
            });
            // The receipts, made beside the root job when deferred; the block
            // needs them from here on. `N42_RECEIPTS_BESIDE=1` (off by
            // default): the receipts and their root are made on a thread of
            // their own while this one moves the executed transactions into
            // the body, instead of one after the other.
            let receipts_started = std::time::Instant::now();
            static RECEIPTS_BESIDE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let beside = *RECEIPTS_BESIDE.get_or_init(|| flag("N42_RECEIPTS_BESIDE"));
            let receipts_part = |receipts: &mut Vec<n42_tx_types::Receipt>,
                                 late: Option<Box<dyn FnOnce() -> Vec<n42_tx_types::Receipt> + Send>>,
                                 pending: Option<std::thread::JoinHandle<Vec<n42_tx_types::Receipt>>>| {
                if let Some(make) = late {
                    let mut made = make();
                    made.append(receipts);
                    *receipts = made;
                }
                let joined = match pending.map(|job| job.join()) {
                    Some(Ok(mut made)) => {
                        made.append(receipts);
                        *receipts = made;
                        Ok(())
                    }
                    Some(Err(_)) => Err(BlockExecutionError::other(std::io::Error::other(
                        "the detached receipts worker panicked",
                    ))),
                    None => Ok(()),
                };
                (joined, n42_network::gov5_native_receipts_root(receipts))
            };
            let late = late_receipts.take();
            let pending = pending_receipts.take();
            // `N42_ASSEMBLE_PARALLEL=1` (off by default): a full block's
            // transactions (tens of MB moved into fresh vectors) are split
            // into the body and its senders on the build pool, in order. A
            // late body is all the block has, and is split in the same move.
            static PARALLEL_UNZIP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let late_body = late_body.take();
            let split_body = move || -> (Vec<_>, Vec<Address>) {
                if let Some(LateBody { candidates, order, .. }) = late_body {
                    assert!(transactions.is_empty(), "a late body is all the block has");
                    split_executed(candidates, &order)
                } else if transactions.len() >= 16_384
                    && *PARALLEL_UNZIP.get_or_init(|| flag("N42_ASSEMBLE_PARALLEL"))
                {
                    n42_execution::parallel_common::build_pool().install(|| {
                        use rayon::prelude::*;
                        transactions
                            .into_par_iter()
                            .map(|tx| tx.into_parts())
                            .unzip()
                    })
                } else {
                    transactions.into_iter().map(|tx| tx.into_parts()).unzip()
                }
            };
            let ((transactions, senders), receipts_joined, receipts_root, move_us) = if beside {
                std::thread::scope(|inner| {
                    let receipts = &mut execution_result.receipts;
                    let job = inner.spawn(move || receipts_part(receipts, late, pending));
                    let moving = std::time::Instant::now();
                    let body = split_body();
                    let move_us = moving.elapsed().as_micros() as u64;
                    let (joined, root) = job.join().unwrap_or_else(|_| {
                        (
                            Err(BlockExecutionError::other(std::io::Error::other(
                                "the receipts thread panicked",
                            ))),
                            B256::ZERO,
                        )
                    });
                    (body, joined, root, move_us)
                })
            } else {
                let moving = std::time::Instant::now();
                let body = split_body();
                let move_us = moving.elapsed().as_micros() as u64;
                let (joined, root) = receipts_part(&mut execution_result.receipts, late, pending);
                (body, joined, root, move_us)
            };
            let receipts_root_ms = receipts_started.elapsed().as_millis() as u64;
            let assemble_started = std::time::Instant::now();
            // Used only when the block holds exactly the transactions the job
            // hashed; a panicked job falls back to the assembler's own root.
            let transactions_root = early_transactions_root
                .take()
                .filter(|(count, _)| *count == transactions.len())
                .and_then(|(_, job)| job.join().ok());
            let root_join_ms = assemble_started.elapsed().as_millis() as u64;
            let mut logs_bloom = Bloom::ZERO;
            for log in execution_result.receipts.iter().flat_map(|r| &r.logs) {
                logs_bloom.accrue_log(log);
            }
            let block = assembler
                .assemble_block(
                    BlockAssemblerInput::<Factory>::new(
                        evm_env,
                        ctx,
                        parent,
                        transactions,
                        &execution_result,
                        bundle_state,
                        state_provider.as_ref(),
                        parent_header.state_root,
                        None,
                    ),
                    transactions_root,
                    Some(receipts_root),
                    Some(logs_bloom),
                )
                .and_then(|block| receipts_joined.map(|()| block))
                .map(|block| RecoveredBlock::new_unhashed(block, senders));
            let assemble_ms = assemble_started.elapsed().as_millis() as u64 - root_join_ms;
            let qmdb_root = qmdb_root.map(|job| job.join());
            let [root_ops_ms, root_parent_wait_ms, root_job_ms] = match &qmdb_root {
                Some(Ok((_, split))) => split.map(|ms| ms as u64),
                _ => [0; 3],
            };
            let qmdb_root = qmdb_root.map(|joined| joined.map(|(root, _)| root));
            info!(
                target: "payload_builder",
                executor_finish_ms,
                sharded = sharded_block.is_some(),
                sharded_ms,
                root_ops_ms,
                root_parent_wait_ms,
                root_job_ms,
                finish_file_us,
                finish_inner_us,
                finish_fold_us,
                finish_touched_us,
                receipts_root_ms,
                move_us,
                receipts_beside = beside,
                early_tx_root = transactions_root.is_some(),
                root_join_ms,
                assemble_ms,
                root_wait_ms = assemble_started.elapsed().as_millis() as u64 - assemble_ms,
                "N42_PAYLOAD_FINISH: block finish stages"
            );
            (qmdb_root, block, receipts_root)
        });
        let block = block?;
        sharded_output = sharded_block;
        match qmdb_root {
            Some(Ok(Ok(state_root))) => built_gov5_roots = Some((state_root, receipts_root)),
            // Normalization derives the root again and reports the failure.
            Some(Ok(Err(error))) => {
                warn!(target: "payload_builder", id = %payload_id, %error, "builder could not derive the QMDB root")
            }
            Some(Err(_)) => {
                warn!(target: "payload_builder", id = %payload_id, "QMDB root worker panicked in the builder")
            }
            None => {}
        }
        BlockBuilderOutcome {
            execution_result,
            execution_state,
            hashed_state: Default::default(),
            trie_updates: Default::default(),
            block,
            block_access_list: None,
        }
    } else if skip_state_root {
        debug!(
            target: "payload_builder",
            id = %payload_id,
            state_root = ?parent_header.state_root,
            "skipping payload state-root computation"
        );
        builder.finish(
            state_provider.as_ref(),
            Some((parent_header.state_root, TrieUpdates::default())),
        )?
    } else {
        builder.finish(state_provider.as_ref(), None)?
    };

    let finish_ms = finish_start.elapsed().as_secs_f64() * 1000.0;
    metrics::histogram!("n42_payload_builder_finish_ms").record(finish_ms);

    let requests = chain_spec
        .is_prague_active_at_timestamp(attributes.timestamp())
        .then(|| execution_result.requests.clone());

    if cancel.is_cancelled() {
        return Ok(BuildOutcome::Cancelled);
    }
    if let Some(limit) = block_size_limit
        && block.rlp_length() > limit
    {
        return Err(PayloadBuilderError::other(ConsensusError::BlockTooLarge {
            rlp_length: block.rlp_length(),
            max_rlp_length: limit,
        }));
    }

    // Retain the transaction root and execution output so this node's import
    // and compact followers can reuse work already authenticated by the
    // leader's sealed block hash.
    let cache_start = std::time::Instant::now();
    let block_hash = block.hash();
    let transactions_root = block.header().transactions_root;
    let senders = block.senders().to_vec();
    reth_evm::payload_cache::store_payload_transactions_root(block_hash, transactions_root);
    if let Some(roots) = built_gov5_roots {
        crate::exec_cache::store_built_gov5_roots(block_hash, roots);
    }
    if let Some(sharded) = sharded_output {
        // The whole output is made off the path and filed when complete;
        // the engine insert waits for it (`el::own_block`).
        crate::sharded_block::file_and_materialize(block_hash, sharded, execution_result, senders);
        let cache_ms = cache_start.elapsed().as_secs_f64() * 1000.0;
        metrics::histogram!("n42_payload_builder_cache_ms").record(cache_ms);
        info!(
            target: "payload_builder",
            %block_hash,
            finish_ms,
            cache_ms,
            "N42_PAYLOAD_CACHE: sharded output filed; the whole output follows off the path"
        );
        let block_access_list = block_access_list.map(|bal| bal.split().1);
        let payload = N42BuiltPayload::new(Arc::new(block), total_fees, requests, block_access_list)
            .with_sidecars(blob_sidecars);
        // `N42_PROVIDER_DROP_OFF=1` (off by default): the parent's state
        // provider is dropped on a thread of its own. Over a sealed own block
        // it can hold the last reference to an output, whose freeing took
        // ~18 ms on this thread.
        static DROP_OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let drop_off = *DROP_OFF.get_or_init(|| flag("N42_PROVIDER_DROP_OFF"));
        if n42_execution::batch_profile::enabled() || drop_off {
            // Which of the build's locals take the time to drop.
            let at = std::time::Instant::now();
            drop(best_txs);
            let best_txs_ms = at.elapsed().as_secs_f64() * 1000.0;
            let at = std::time::Instant::now();
            drop(cached_state_provider);
            let cached_provider_ms = at.elapsed().as_secs_f64() * 1000.0;
            let at = std::time::Instant::now();
            if drop_off {
                // On a spawn error the closure, and the provider with it, is
                // dropped here.
                let _ = std::thread::Builder::new()
                    .name("provider-drop".into())
                    .spawn(move || drop(state_provider));
            } else {
                drop(state_provider);
            }
            let provider_ms = at.elapsed().as_secs_f64() * 1000.0;
            if n42_execution::batch_profile::enabled() {
                info!(target: "payload_builder", %block_hash, best_txs_ms, cached_provider_ms, provider_ms,
                    "N42_BUILD_RETURNING: sharded payload made");
            }
        }
        return Ok(BuildOutcome::Better { payload, cached_reads });
    }
    let execution_output = BlockExecutionOutput {
        state: execution_state,
        result: execution_result,
    };
    // The second copy exists to be sent to peers. A block whose roots the
    // H2-v4 normalization replaces is sent without its output unless shared
    // execution is on; the normalization then borrows the copy kept for this
    // node's own import.
    if !crate::payload::builder_state_root_replaced()
        || n42_consensus_service::orchestrator::shared_execution_enabled()
    {
        reth_evm::payload_cache::store_broadcast_execution(
            block_hash,
            (execution_output.clone(), senders.clone()),
        );
    }
    reth_evm::payload_cache::store_payload_execution(block_hash, (execution_output, senders));
    let cache_ms = cache_start.elapsed().as_secs_f64() * 1000.0;
    metrics::histogram!("n42_payload_builder_cache_ms").record(cache_ms);
    info!(
        target: "payload_builder",
        %block_hash,
        finish_ms,
        cache_ms,
        "N42_PAYLOAD_CACHE: cached execution output for new_payload + broadcast"
    );

    debug!(
        target: "payload_builder",
        id = %payload_id,
        sealed_block_header = ?block.sealed_header(),
        "sealed built block"
    );

    let block_access_list = block_access_list.map(|bal| bal.split().1);
    let payload = N42BuiltPayload::new(Arc::new(block), total_fees, requests, block_access_list)
        // add blob sidecars from the executed txs
        .with_sidecars(blob_sidecars);

    Ok(BuildOutcome::Better {
        payload,
        cached_reads,
    })
}

/// Candidates already pulled from the pool iterator that still need serial execution.
/// Invalidating one must also suppress any buffered descendants of that sender.
struct ReplayTransactions<T: PoolTransaction> {
    front: std::collections::VecDeque<Arc<ValidPoolTransaction<T>>>,
    inner: Box<dyn BestTransactions<Item = Arc<ValidPoolTransaction<T>>>>,
}

impl<T: PoolTransaction> Iterator for ReplayTransactions<T> {
    type Item = Arc<ValidPoolTransaction<T>>;
    fn next(&mut self) -> Option<Self::Item> {
        self.front.pop_front().or_else(|| self.inner.next())
    }
}

impl<T: PoolTransaction> BestTransactions for ReplayTransactions<T> {
    fn mark_invalid(&mut self, transaction: &Self::Item, kind: InvalidPoolTransactionError) {
        self.front
            .retain(|tx| tx.sender() != transaction.sender() || tx.nonce() < transaction.nonce());
        self.inner.mark_invalid(transaction, kind);
    }
    fn no_updates(&mut self) {
        self.inner.no_updates();
    }
    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        if skip_blobs {
            let mut blocked = std::collections::HashMap::<alloy_primitives::Address, u64>::new();
            for tx in &self.front {
                if tx.transaction.is_eip4844() {
                    blocked
                        .entry(tx.sender())
                        .and_modify(|nonce| *nonce = (*nonce).min(tx.nonce()))
                        .or_insert(tx.nonce());
                }
            }
            self.front.retain(|tx| {
                blocked
                    .get(&tx.sender())
                    .is_none_or(|nonce| tx.nonce() < *nonce)
            });
        }
        self.inner.set_skip_blobs(skip_blobs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_pool::N42PooledTransaction;

    fn candidates_of(values: &[Option<u64>]) -> Vec<std::sync::OnceLock<[u64; 40]>> {
        values
            .iter()
            .map(|value| {
                let cell = std::sync::OnceLock::new();
                if let Some(value) = value {
                    let _ = cell.set([*value; 40]);
                }
                cell
            })
            .collect()
    }

    /// The executed candidates reach the block in `order`, after what the
    /// block already holds, whether all of them executed or some did not.
    #[test]
    fn executed_candidates_move_into_the_block_in_order() {
        let serial = |candidates: &[Option<u64>], order: &[usize]| {
            let mut cells = candidates_of(candidates);
            let mut out = vec![[7u64; 40]];
            for &index in order {
                if let Some(tx) = cells[index].take() {
                    out.push(tx);
                }
            }
            out
        };
        let moved = |candidates: &[Option<u64>], order: &[usize]| {
            let mut out = vec![[7u64; 40]];
            move_executed(candidates_of(candidates), order, &mut out);
            out
        };
        // A full run, large enough for the side-by-side move, and a small one.
        for n in [10_000usize, 5] {
            let all: Vec<_> = (0..n as u64).map(Some).collect();
            let order: Vec<usize> = (0..n).collect();
            assert_eq!(moved(&all, &order), serial(&all, &order));
            // Some candidates were skipped.
            let some: Vec<usize> = (0..n).filter(|index| index % 3 != 1).collect();
            assert_eq!(moved(&all, &some), serial(&all, &some));
            // A candidate that was never converted is left out, as before.
            let mut holed = all.clone();
            holed[n / 2] = None;
            assert_eq!(moved(&holed, &order), serial(&holed, &order));
        }
        assert_eq!(moved(&[], &[]), serial(&[], &[]));
    }

    /// `cargo test --release -p n42-node --lib moving_a_full_block -- --ignored --nocapture`
    #[test]
    #[ignore = "timing"]
    fn moving_a_full_block_of_executed_candidates() {
        type Tx = Recovered<N42TxEnvelope>;
        let n = 95_238usize;
        let one = transaction(A, TxKind::Call(B), 0, 1, Bytes::new(), 21_000).to_consensus();
        let fresh = || -> Vec<std::sync::OnceLock<Tx>> {
            (0..n)
                .map(|_| {
                    let cell = std::sync::OnceLock::new();
                    let _ = cell.set(one.clone());
                    cell
                })
                .collect()
        };
        let order: Vec<usize> = (0..n).collect();
        let median = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for _ in 0..11 {
            let mut cells = fresh();
            let mut out: Vec<Tx> = Vec::new();
            let at = std::time::Instant::now();
            for &index in &order {
                if let Some(tx) = cells[index].take() {
                    out.push(tx);
                }
            }
            before.push(at.elapsed().as_secs_f64() * 1e3);
            assert_eq!(out.len(), n);
            let cells = fresh();
            let mut out: Vec<Tx> = Vec::new();
            let at = std::time::Instant::now();
            move_executed(cells, &order, &mut out);
            after.push(at.elapsed().as_secs_f64() * 1e3);
            assert_eq!(out.len(), n);
        }
        println!(
            "MOVE_EXECUTED txs={n} bytes_each={} one_by_one_ms={:.1} side_by_side_ms={:.1}",
            std::mem::size_of::<Tx>(),
            median(before),
            median(after)
        );
    }
    use alloy_consensus::{Header, SignableTransaction, TxLegacy};
    use alloy_primitives::{Bytes, Signature, TxKind, address};
    use n42_tx_types::Receipt;
    use reth_ethereum_primitives::TransactionSigned;
    use reth_evm::execute::{BasicBlockExecutor, Executor};
    use reth_primitives_traits::SealedHeader;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_transaction_pool::{
        TransactionOrigin,
        identifier::{SenderId, TransactionId},
        noop::NoopTransactionPool,
    };

    const A: Address = address!("1000000000000000000000000000000000000001");
    const B: Address = address!("2000000000000000000000000000000000000002");
    const C: Address = address!("3000000000000000000000000000000000000003");
    const FEE: Address = address!("4000000000000000000000000000000000000004");
    const CONTRACT: Address = address!("6000000000000000000000000000000000000006");
    type Item = Arc<ValidPoolTransaction<N42PooledTransaction>>;
    type Output = (BlockExecutionOutput<Receipt>, Vec<Address>);

    fn transaction(
        from: Address,
        to: TxKind,
        nonce: u64,
        value: u64,
        input: Bytes,
        gas: u64,
    ) -> Item {
        let signed: TransactionSigned = TxLegacy {
            chain_id: Some(n42_chainspec::N42_CHAIN_ID),
            nonce,
            gas_price: 9,
            gas_limit: gas,
            to,
            value: U256::from(value),
            input,
        }
        .into_signed(Signature::new(U256::from(1), U256::from(1), false))
        .into();
        Arc::new(ValidPoolTransaction {
            transaction: N42PooledTransaction::try_from_consensus(Recovered::new_unchecked(
                N42TxEnvelope::from(signed),
                from,
            ))
            .unwrap(),
            transaction_id: TransactionId::new(
                SenderId::from(if from == A { 0 } else { 1 }),
                nonce,
            ),
            propagate: false,
            timestamp: std::time::Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    type MockProvider = MockEthProvider<N42Primitives>;

    fn provider() -> MockProvider {
        let mut chain = n42_chainspec::n42_dev_chainspec();
        let chain_mut = Arc::make_mut(&mut chain);
        chain_mut.hardforks.insert(
            reth_chainspec::EthereumHardfork::Prague,
            reth_chainspec::ForkCondition::Timestamp(0),
        );
        chain_mut.genesis.config.prague_time = Some(0);
        let provider = MockProvider::new().with_chain_spec((*chain).clone());
        for (address, balance) in [
            (A, 100_000_000_000u64),
            (B, 100_000_000_000),
            (C, 10),
            (FEE, 1),
        ] {
            provider.add_account(address, ExtendedAccount::new(0, U256::from(balance)));
        }
        let mut code = vec![0x73];
        code.extend_from_slice(C.as_slice());
        code.extend_from_slice(&[0x31, 0x5f, 0x55, 0x00]); // SSTORE(0, BALANCE(C))
        provider.add_account(
            CONTRACT,
            ExtendedAccount::new(1, U256::ZERO).with_bytecode(code.into()),
        );
        provider
    }

    fn build(
        provider: MockProvider,
        txs: &[Item],
        parallel: bool,
        gas_limit: u64,
    ) -> (N42BuiltPayload, Output) {
        let config = N42EvmConfig::with_evm_factory(
            provider.chain_spec(),
            n42_execution::N42EvmFactory::with_fast_transfers(false),
        );
        let parent = Arc::new(SealedHeader::new_unhashed(Header {
            number: 10,
            gas_limit,
            gas_used: gas_limit / 2,
            base_fee_per_gas: Some(7),
            timestamp: 1_700_000_000,
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            ..Default::default()
        }));
        let attributes = EthPayloadAttributes {
            timestamp: 1_700_000_001,
            prev_randao: B256::repeat_byte(1),
            suggested_fee_recipient: FEE,
            parent_beacon_block_root: Some(B256::ZERO),
            withdrawals: Some(Default::default()),
            ..Default::default()
        };
        let args = BuildArguments::new(
            Default::default(),
            Default::default(),
            None,
            PayloadConfig::new(parent, attributes, Default::default()),
            Default::default(),
            None,
        );
        let pool = NoopTransactionPool::<N42PooledTransaction>::new();
        // Mock root is only a sentinel proving the synchronous provider call;
        // state correctness is checked through the complete published bundle below.
        let sentinel = B256::repeat_byte(0xa7);
        provider.state_roots.lock().push(sentinel);
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let payload = metrics::with_local_recorder(&recorder, || {
            build_with_parallel(
                config,
                provider.clone(),
                pool.clone(),
                EthereumBuilderConfig::new().with_gas_limit(gas_limit),
                args,
                |_| {
                    Box::new(ReplayTransactions {
                        front: txs.iter().cloned().collect(),
                        inner: pool.best_transactions(),
                    })
                },
                parallel,
                &Default::default(),
            )
            .unwrap()
            .into_payload()
            .unwrap()
        });
        assert!(
            provider.state_roots.lock().is_empty(),
            "complete synchronous root calculation called"
        );
        assert_eq!(payload.block().header().state_root, sentinel);
        if parallel {
            assert!(recorder.snapshotter().snapshot().into_vec().iter().any(|(key, _, _, value)|
                key.key().name() == "n42_parallel_payload_executed_total"
                && matches!(value, metrics_util::debugging::DebugValue::Counter(count) if *count > 0)),
                "the builder must execute a parallel prefix, not silently run all serially");
        }
        let mut output =
            reth_evm::payload_cache::take_payload_execution::<Output>(&payload.block().hash())
                .expect("execution cache must be published after graft revert finalization");
        let interpreter = N42EvmConfig::with_evm_factory(
            provider.chain_spec(),
            n42_execution::N42EvmFactory::with_fast_transfers(false),
        );
        let database = StateProviderDatabase::new(
            provider
                .state_by_block_hash(payload.block().header().parent_hash)
                .unwrap()
                .into_evm_state_provider(),
        );
        let mut reference = BasicBlockExecutor::new(interpreter, database)
            .execute(payload.recovered_block())
            .unwrap();
        for state in [&mut output.0.state, &mut reference.state] {
            for reverts in state.reverts.iter_mut() {
                reverts.sort_unstable_by_key(|(address, _)| *address);
            }
        }
        assert_eq!(
            output.0.result, reference.result,
            "published result must match independent execution of the actual built order"
        );
        assert_eq!(
            output.0.state, reference.state,
            "published bundle must match independent execution of the actual built order"
        );
        (payload, output)
    }

    fn compare_provider(provider: MockProvider, txs: &[Item], gas_limit: u64) {
        let (serial, (mut serial_output, serial_senders)) =
            build(provider.clone(), txs, false, gas_limit);
        let (parallel, (mut parallel_output, parallel_senders)) =
            build(provider, txs, true, gas_limit);
        assert_eq!(
            parallel.block(),
            serial.block(),
            "full block and transaction/receipt commitments"
        );
        assert_eq!(parallel_senders, serial_senders);
        assert_eq!(parallel_output.result, serial_output.result);
        for output in [&mut serial_output, &mut parallel_output] {
            for revert in output.state.reverts.iter_mut() {
                revert.sort_unstable_by_key(|(address, _)| *address);
            }
        }
        assert_eq!(
            parallel_output.state, serial_output.state,
            "published bundle including originals, code, storage and reverts"
        );
    }

    fn compare(txs: &[Item], gas_limit: u64) {
        compare_provider(provider(), txs, gas_limit);
    }

    #[test]
    fn online_builder_parallel_prefix_matches_serial_payload_and_published_execution() {
        let cancun = provider().with_chain_spec((*n42_chainspec::n42_dev_chainspec()).clone());
        let cancun_transfers = vec![
            transaction(A, TxKind::Call(C), 0, 5, Bytes::new(), 21_000),
            transaction(B, TxKind::Call(C), 0, 7, Bytes::new(), 21_000),
            transaction(
                A,
                TxKind::Call(CONTRACT),
                1,
                0,
                Bytes::from_static(&[0]),
                100_000,
            ),
        ];
        compare_provider(cancun, &cancun_transfers, 1_000_000);
        let mut txs = Vec::new();
        for nonce in 0..2_100 {
            for from in [A, B] {
                txs.push(transaction(
                    from,
                    TxKind::Call(C),
                    nonce,
                    1,
                    Bytes::new(),
                    21_000,
                ));
            }
        }
        compare(&txs, 200_000_000);
        // Mixed serial tail observes the grafted C balance, then spends from a
        // sender already touched by the parallel prefix.
        let mixed = vec![
            transaction(A, TxKind::Call(C), 0, 5, Bytes::new(), 21_000),
            transaction(
                B,
                TxKind::Call(CONTRACT),
                0,
                0,
                Bytes::from_static(&[0]),
                100_000,
            ),
            transaction(A, TxKind::Call(C), 1, 7, Bytes::new(), 21_000),
        ];
        compare(&mixed, 1_000_000);
        // A transfer funds the address created by the serial tail. Its original
        // revert must coexist with the CREATE storage revert.
        let created = B.create(0);
        let create = vec![
            transaction(A, TxKind::Call(created), 0, 1, Bytes::new(), 21_000),
            transaction(
                B,
                TxKind::Create,
                0,
                0,
                Bytes::from_static(&[0x60, 0x01, 0x5f, 0x55, 0x5f, 0x5f, 0xf3]),
                100_000,
            ),
        ];
        compare(&create, 1_000_000);
        compare(&txs[..6], 42_000);
        let invalid = vec![
            transaction(A, TxKind::Call(C), 0, 1, Bytes::new(), 21_000),
            transaction(A, TxKind::Call(C), 2, 1, Bytes::new(), 21_000),
            transaction(A, TxKind::Call(C), 3, 1, Bytes::new(), 21_000),
            transaction(B, TxKind::Call(C), 0, 1, Bytes::new(), 21_000),
        ];
        compare(&invalid, 1_000_000);
        // Structural transfer detection cannot see recipient bytecode. A refused
        // call is retried in the serial tail; validate its resulting new block order.
        let reordered = vec![
            transaction(A, TxKind::Call(C), 0, 5, Bytes::new(), 21_000),
            transaction(B, TxKind::Call(CONTRACT), 0, 0, Bytes::new(), 100_000),
            transaction(A, TxKind::Call(C), 1, 7, Bytes::new(), 21_000),
        ];
        let (payload, _) = build(provider(), &reordered, true, 1_000_000);
        assert_eq!(payload.block().body().transactions[1].nonce(), 1);
        assert_eq!(payload.block().body().transactions[2].to(), Some(CONTRACT));
        let funded = provider();
        funded.add_account(B, ExtendedAccount::new(0, U256::ZERO));
        let credits = vec![
            transaction(A, TxKind::Call(B), 0, 1, Bytes::new(), 21_000),
            transaction(B, TxKind::Call(C), 0, 100, Bytes::new(), 21_000),
            transaction(A, TxKind::Call(B), 1, 2_000_000, Bytes::new(), 21_000),
        ];
        let (payload, _) = build(funded, &credits, true, 1_000_000);
        assert_eq!(payload.recovered_block().senders(), &[A, A, B]);
        let mut osaka = provider();
        let chain = Arc::make_mut(&mut osaka.chain_spec);
        chain.hardforks.insert(
            reth_chainspec::EthereumHardfork::Osaka,
            reth_chainspec::ForkCondition::Timestamp(0),
        );
        chain.genesis.config.osaka_time = Some(0);
        let oversize = vec![
            transaction(A, TxKind::Call(C), 0, 1, Bytes::new(), 21_000),
            transaction(
                B,
                TxKind::Call(CONTRACT),
                0,
                0,
                vec![1; MAX_RLP_BLOCK_SIZE].into(),
                10_000_000,
            ),
            transaction(B, TxKind::Call(C), 1, 1, Bytes::new(), 21_000),
        ];
        compare_provider(osaka, &oversize, 200_000_000);
    }
}
