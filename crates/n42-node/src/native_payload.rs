//! Default payload building over [`N42Primitives`].
//!
//! Ported from reth v2.11.0 `reth-ethereum-payload-builder::default_ethereum_payload`
//! (crates/ethereum/payload/src/lib.rs). The upstream function is bound to
//! Ethereum's primitives; this copy only swaps the transaction, primitives and
//! built-payload types so 0x50 transactions can be packed. Keep the logic in
//! step with upstream when rebasing reth.

use crate::engine_types::N42BuiltPayload;
use alloy_consensus::transaction::TxHashRef as _;
use alloy_consensus::{Transaction, Typed2718 as _};
use alloy_primitives::U256;
use alloy_rlp::Encodable;
use alloy_rpc_types_engine::PayloadAttributes as EthPayloadAttributes;
use n42_tx_types::{N42Primitives, N42TxEnvelope};
use reth_basic_payload_builder::{BuildArguments, BuildOutcome, PayloadConfig, is_better_payload};
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_consensus_common::validation::MAX_RLP_BLOCK_SIZE;
use reth_errors::ConsensusError;
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_evm::{
    CommitChanges, ConfigureEvm, EvmEnv, NextBlockEnvAttributes, OnStateHook,
    database::StateProviderDatabase,
    execute::{
        BlockBuilder, BlockBuilderOutcome, BlockExecutionError, BlockExecutionOutput,
        BlockExecutor, BlockValidationError,
    },
};
use reth_execution_cache::{CachedStateMetrics, CachedStateMetricsSource, CachedStateProvider};
use reth_payload_builder::BlobSidecars;
use reth_payload_builder_primitives::PayloadBuilderError;
use reth_payload_primitives::PayloadAttributes as _;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use reth_storage_api::{EvmStateProvider, StateProvider, StateProviderFactory};
use reth_transaction_pool::{
    BestTransactions, BestTransactionsAttributes, PoolTransaction, TransactionPool,
    ValidPoolTransaction,
    error::{Eip4844PoolTransactionError, InvalidPoolTransactionError},
};
use reth_trie_common::updates::TrieUpdates;
use std::sync::Arc;
use tracing::{debug, trace, warn};

/// Boxed best-transactions iterator for a pool.
pub type BestTransactionsIter<Pool> = Box<
    dyn BestTransactions<Item = Arc<ValidPoolTransaction<<Pool as TransactionPool>::Transaction>>>,
>;

/// Transactions a Profile-1 build left out for `authority_is_sender` only
/// (the cross-transaction case: both transactions are admissible alone, the
/// block cannot carry both). The next build tries a few of them first, oldest
/// first, so the one deferred is included in a following block however the
/// other sender keeps sending (P1_INCLUDABILITY section 5.1 item 4).
///
/// The memory belongs to one builder ([`AuthorityDeferrals`], shared by the
/// clones of that builder), not to the process.
///
/// Bounds:
///
/// - Per build at most [`authority_deferrals::MAX_FIRST`] deferred
///   transactions go first, and only while their gas limits stay within
///   1/[`authority_deferrals::FIRST_GAS_DIVISOR`] of the block gas limit (the
///   oldest one always goes). The rest stay remembered and compete by fee in
///   the pool's order like any other transaction. Whoever controls
///   authorities can make deferrals at will (send from the authority, let
///   carriers of its authorization be refused), so without the cap they
///   could push any number of low-tip transactions ahead of higher-paying
///   ones, up to the block gas limit.
/// - No starvation unless the queue is flooded: a remembered transaction at
///   position `p` of the FIFO goes first within `p / MAX_FIRST + 1` blocks,
///   whoever keeps sending. But the FIFO holds at most
///   [`authority_deferrals::CAPACITY`] hashes and drops the oldest when full,
///   so more than that many refusals before its turn flush it; it then stays
///   in the pool, competes by fee, and is remembered again if it is refused
///   again for `authority_is_sender`.
/// - An entry still pooled but not ready (its nonce is not its sender's next
///   in the parent state) for builds on
///   [`authority_deferrals::MAX_NOT_READY_PARENTS`] different parents is
///   dropped.
pub mod authority_deferrals {
    use alloy_primitives::{Address, B256};
    use reth_transaction_pool::{TransactionPool, ValidPoolTransaction};
    use std::{
        collections::{HashSet, VecDeque},
        sync::{Arc, Mutex, MutexGuard},
    };

    /// At most this many remembered deferrals; the oldest go when it is full.
    pub const CAPACITY: usize = 1_024;

    /// At most this many deferred transactions are tried first in one build.
    ///
    /// An honest cross-transaction deferral needs one slot (one authority,
    /// one pair), and pairs are rare: an authority must send in the same
    /// block that carries its authorization. 16 leaves room for many
    /// independent pairs a block while bounding what an attacker gains: at
    /// most 16 transactions a block ahead of the fee order. With
    /// `MAX_FIRST` slots a flooded FIFO of 1,024 drains in 64 blocks.
    pub const MAX_FIRST: usize = 16;

    /// The deferred transactions tried first share at most
    /// `gas_limit / FIRST_GAS_DIVISOR` of declared gas (the oldest one goes
    /// whatever its gas limit). 16 transactions at the EIP-7825 cap (2^24)
    /// would declare 268M gas, over half of Profile 1's 480M block; 1/16 caps
    /// the jump at 30M there (6.25%), while a deferred transfer (21k) or
    /// type-4 (a few 100k) never comes near it.
    pub const FIRST_GAS_DIVISOR: u64 = 16;

    /// An entry pooled but not ready on this many different parents is
    /// dropped.
    ///
    /// A transaction is deferred at its sender's next nonce in the block
    /// being built (it came out of the pool's order, behind any earlier
    /// transaction of its sender that the block includes), so it is ready
    /// on that block's child. It is not ready only while that block has not
    /// been committed: the proposal failed and a view or two pass (HotStuff-2
    /// recovers within three rounds), or the predecessor was replaced or
    /// dropped. Eight parents cover a few consecutive failed views twice
    /// over. Rebuilds on the same parent (one payload job) do not count.
    /// A dropped entry only loses its place: it stays in the pool and is
    /// remembered again if refused again for `authority_is_sender`.
    pub const MAX_NOT_READY_PARENTS: u8 = 8;

    #[derive(Debug)]
    struct Entry {
        hash: B256,
        /// Parents this entry was pooled but not ready on.
        not_ready: u8,
    }

    #[derive(Debug, Default)]
    struct State {
        entries: VecDeque<Entry>,
        /// The parent of the last build, so rebuilds on it count once.
        last_parent: Option<B256>,
    }

    /// One builder's memory of its `authority_is_sender` deferrals. Clones
    /// share it.
    #[derive(Clone, Debug, Default)]
    pub struct AuthorityDeferrals {
        state: Arc<Mutex<State>>,
    }

    impl AuthorityDeferrals {
        fn state(&self) -> MutexGuard<'_, State> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        /// Remembers a transaction left out for `authority_is_sender`.
        pub fn note(&self, hash: B256) {
            let mut state = self.state();
            if !state.entries.iter().any(|entry| entry.hash == hash) {
                if state.entries.len() == CAPACITY {
                    state.entries.pop_front();
                }
                state.entries.push_back(Entry { hash, not_ready: 0 });
            }
        }

        /// Whether `hash` is remembered.
        pub fn contains(&self, hash: &B256) -> bool {
            self.state().entries.iter().any(|entry| entry.hash == *hash)
        }

        /// How many hashes are remembered.
        pub fn len(&self) -> usize {
            self.state().entries.len()
        }

        /// Whether nothing is remembered.
        pub fn is_empty(&self) -> bool {
            self.state().entries.is_empty()
        }

        /// The remembered transactions to try first in a build on `parent`,
        /// oldest first: those still in `pool` whose nonce is their sender's
        /// next (`state_nonce`, in the parent state), at most [`MAX_FIRST`]
        /// and within `gas_limit / FIRST_GAS_DIVISOR` of declared gas (the
        /// first one always). A ready transaction past the cap stays
        /// remembered and is not taken: it competes by fee.
        ///
        /// A transaction no longer in the pool is forgotten; one whose nonce
        /// is not next waits, and is forgotten once it has waited on
        /// [`MAX_NOT_READY_PARENTS`] parents.
        pub fn take_ready<P, E>(
            &self,
            pool: &P,
            parent: B256,
            gas_limit: u64,
            mut state_nonce: impl FnMut(&Address) -> Result<u64, E>,
        ) -> Result<VecDeque<Arc<ValidPoolTransaction<P::Transaction>>>, E>
        where
            P: TransactionPool,
        {
            let mut state = self.state();
            if state.entries.is_empty() {
                state.last_parent = Some(parent);
                return Ok(VecDeque::new());
            }
            let new_parent = state.last_parent != Some(parent);
            let gas_budget = gas_limit / FIRST_GAS_DIVISOR;
            let mut ready = VecDeque::new();
            let mut first_gas = 0u64;
            let mut full = false;
            let mut gone = HashSet::new();
            for entry in state.entries.iter_mut() {
                let Some(tx) = pool.get(&entry.hash) else {
                    gone.insert(entry.hash);
                    continue;
                };
                if tx.nonce() != state_nonce(&tx.sender())? {
                    if new_parent {
                        entry.not_ready = entry.not_ready.saturating_add(1);
                        if entry.not_ready >= MAX_NOT_READY_PARENTS {
                            gone.insert(entry.hash);
                        }
                    }
                    continue;
                }
                if full {
                    continue;
                }
                let gas = tx.gas_limit();
                if !ready.is_empty()
                    && (ready.len() == MAX_FIRST || first_gas.saturating_add(gas) > gas_budget)
                {
                    // Strictly oldest first: what does not fit waits for the
                    // next build, and competes by fee in this one.
                    full = true;
                    continue;
                }
                first_gas = first_gas.saturating_add(gas);
                ready.push_back(tx);
            }
            if !gone.is_empty() {
                state.entries.retain(|entry| !gone.contains(&entry.hash));
            }
            state.last_parent = Some(parent);
            Ok(ready)
        }
    }
}

pub use authority_deferrals::AuthorityDeferrals;

/// Constructs an Ethereum transaction payload using the best transactions from the pool.
///
/// Given build arguments including an Ethereum client, transaction pool,
/// and configuration, this function creates a transaction payload. Returns
/// a result indicating success with the payload or an error in case of failure.
#[inline]
pub fn default_n42_payload<EvmConfig, Client, Pool, F>(
    evm_config: EvmConfig,
    client: Client,
    pool: Pool,
    builder_config: EthereumBuilderConfig,
    args: BuildArguments<EthPayloadAttributes, N42BuiltPayload>,
    best_txs: F,
    deferrals: &AuthorityDeferrals,
) -> Result<BuildOutcome<N42BuiltPayload>, PayloadBuilderError>
where
    EvmConfig: ConfigureEvm<Primitives = N42Primitives, NextBlockEnvCtx = NextBlockEnvAttributes>,
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec: EthereumHardforks>,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = N42TxEnvelope>>,
    F: FnOnce(BestTransactionsAttributes) -> BestTransactionsIter<Pool>,
{
    let BuildArguments {
        mut cached_reads,
        execution_cache,
        mut state_root_handle,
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

    let state_provider = client.state_by_block_hash(parent_header.hash())?;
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
    let chain_spec = client.chain_spec();
    n42_chainspec::profile1::check_profile1_block_time(
        chain_spec.genesis(),
        attributes.timestamp(),
    )
    .map_err(PayloadBuilderError::other)?;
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
    let stream_state_updates = state_root_handle.is_some() && !skip_state_root;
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
    let mut builder = evm_config
        .builder_for_next_block(cached_db, &parent_header, next_block_env_attributes)
        .map_err(PayloadBuilderError::other)?;
    if is_amsterdam {
        builder.executor_mut().enable_block_access_list_builder();
    }
    let base_fee = builder.evm_env().block_base_fee();
    let blob_fee = blob_params
        .as_ref()
        .map(|_| builder.evm_env().block_blob_base_fee());
    let separate_block_gas = builder.evm_env().uses_separate_block_gas();
    let regular_gas_limit_cap = builder.evm_env().regular_gas_limit_cap();

    // If we have a state-root task, wire a state hook that streams per-tx state diffs.
    let use_state_root_task =
        if let Some(task) = state_root_handle.as_mut().filter(|_| stream_state_updates) {
            let mut hook = task.take_state_hook();
            builder.set_state_hook(move |state| hook.on_state(state))
        } else {
            false
        };

    builder.apply_pre_execution_changes().map_err(|err| {
        warn!(target: "payload_builder", %err, "failed to apply pre-execution changes");
        PayloadBuilderError::Internal(err.into())
    })?;

    let mut best_txs = best_txs(BestTransactionsAttributes::new(base_fee, blob_fee));
    let mut total_fees = U256::ZERO;
    let mut cumulative_tx_gas_used = 0u64;
    let mut block_regular_gas_used = 0u64;
    let mut block_state_gas_used = 0u64;
    // initialize empty blob sidecars at first. If cancun is active then this will be populated by
    // blob sidecars if any.
    let mut blob_sidecars = BlobSidecars::Empty;
    let mut block_blob_count = 0;
    // The 0x05 transactions the block may still take.
    let mut pq_left = n42_chainspec::native::pq_tx_limit(
        n42_chainspec::native::pq_tx_block(chain_spec.genesis())
            .ok()
            .flatten(),
        parent_header.number + 1,
        gas_limit,
    );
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
    // AM2: on Profile 1 `hotstuff.maxBlockBytes` replaces the 8 MiB EIP-7934
    // cap at every fork; other chains keep the cap from Osaka on.
    let block_size_limit =
        n42_chainspec::profile1::installed_block_rlp_size_limit(is_osaka, MAX_RLP_BLOCK_SIZE);
    // The header allowance of the size estimate. A Profile-1 block is
    // sealed after the build with the QC in its extra data (up to 4,096
    // bytes) and the 24-element header, so the largest such header is
    // reserved; elsewhere reth's 1 KiB.
    let profile1_chain = n42_chainspec::profile1::genesis_declares_profile(chain_spec.genesis());
    let header_allowance = if profile1_chain {
        profile1_max_header_rlp_length() + BLOCK_LIST_HEADERS_RLP_LENGTH
    } else {
        1024
    };
    let withdrawals_rlp_length = attributes
        .withdrawals
        .as_ref()
        .map(|withdrawals| {
            // On Profile 1 the wire block carries them as gov5 rewards (wei
            // amounts, no indexes), which `maxBlockBytes` bounds (B15).
            let rewards = n42_consensus::gov5_withdrawals_to_rewards(withdrawals);
            let wire = n42_consensus::profile1_block_wire_length(0, &[], &rewards)
                - n42_consensus::profile1_block_wire_length(0, &[], &[]);
            withdrawals
                .length()
                .max(if profile1_chain { wire } else { 0 })
        })
        .unwrap_or(0);

    // Profile 1 (design 3.3): every proposed block must pass the deferred
    // proposal check of gov5 and n42-26 followers, which judges the block's
    // transactions against the parent's post-state without executing them.
    // The builder applies the same rules as it packs.
    // The rule models Profile 1's fork set; a block outside it is checked by
    // its import instead (the follower's check retries).
    let rules = crate::el::intrinsic_rules(
        chain_spec.as_ref(),
        parent_header.number + 1,
        attributes.timestamp(),
    );
    let mut includability =
        (n42_chainspec::profile1::genesis_declares_profile(chain_spec.genesis())
            && rules.profile1())
        .then(|| {
            n42_consensus_service::deferred_check::IncludabilityFilter::new(
                n42_consensus_service::deferred_check::PlanHeader {
                    number: parent_header.number + 1,
                    gas_limit,
                    base_fee: Some(base_fee),
                    chain_id: chain_spec.chain().id(),
                    pq_limit: pq_left,
                    amsterdam: rules.glamsterdam,
                },
            )
        });

    // Cross-transaction deferral (P1_INCLUDABILITY section 5.1 item 4): a
    // transaction an earlier build left out because one of its authorities
    // sends in the block (or its sender is an authority of the block) is
    // tried first, before the pool's order, so the other sender cannot
    // starve it by sending again at a higher tip. At most a few go first
    // (`authority_deferrals::MAX_FIRST`, and a gas share); the rest compete
    // by fee.
    let mut deferred_first = match includability.as_ref() {
        Some(_) => deferrals.take_ready(&pool, parent_header.hash(), gas_limit, |sender| {
            state_provider
                .basic_account(sender)
                .map(|account| account.map(|account| account.nonce).unwrap_or_default())
        })?,
        None => Default::default(),
    };
    let deferred_hashes: std::collections::HashSet<_> =
        deferred_first.iter().map(|tx| *tx.hash()).collect();

    let deposit_contract =
        crate::deposit_log::contract(chain_spec.as_ref(), builder.evm_env().spec_id());

    // `find` drives the pool iterator's `next()`, so skipping a transaction
    // already taken first still unlocks its sender's next nonce (reth
    // `BestTransactions::next_tx_and_priority`), and does not mark the
    // sender invalid.
    while let Some(pool_tx) = deferred_first.pop_front().or_else(|| {
        best_txs
            .by_ref()
            .find(|tx| !deferred_hashes.contains(tx.hash()))
    }) {
        // check if the job was cancelled, if so we can exit early
        if cancel.is_cancelled() {
            return Ok(BuildOutcome::Cancelled);
        }

        if crate::deposit_log::was_left_out(pool_tx.hash()) {
            best_txs.mark_invalid(
                &pool_tx,
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported),
            );
            continue;
        }

        let admitted = match includability.as_ref() {
            Some(filter) => {
                let tx = pool_tx.transaction.clone_into_consensus();
                let planned = crate::el::plan_tx(tx.inner(), Ok(pool_tx.sender()));
                match filter.admit(&planned, |address| {
                    state_provider
                        .basic_account(address)
                        .map(|account| account.map(crate::el::sender_state))
                }) {
                    Ok(admitted) => Some(admitted),
                    Err(Ok(error)) => return Err(PayloadBuilderError::other(error)),
                    Err(Err(refusal)) => {
                        trace!(target: "payload_builder", tx = ?pool_tx.hash(), reason = %refusal, "not includable under deferred execution");
                        if refusal.id
                            == n42_consensus_service::deferred_check::CheckId::AuthorityIsSender
                        {
                            deferrals.note(*pool_tx.hash());
                        }
                        // No later block can carry what Amsterdam's gas rules
                        // refuse: a transaction admitted before it goes.
                        if rules.glamsterdam && refusal.id.is_gas_rule() {
                            pool.remove_transactions(vec![*pool_tx.hash()]);
                        }
                        metrics::counter!("n42_builder_not_includable_total").increment(1);
                        best_txs.mark_invalid(
                            &pool_tx,
                            InvalidPoolTransactionError::Consensus(
                                InvalidTransactionError::TxTypeNotSupported,
                            ),
                        );
                        continue;
                    }
                }
            }
            None => None,
        };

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

        // convert tx to a signed transaction
        let tx = pool_tx.to_consensus();
        // As the wire block carries it: an RLP string of the 2718 envelope
        // (a legacy transaction's list included).
        let tx_rlp_len = {
            let payload_length = alloy_eips::eip2718::Encodable2718::encode_2718_len(tx.inner());
            alloy_rlp::Header {
                list: false,
                payload_length,
            }
            .length()
                + payload_length
        };
        let estimated_block_size_with_tx =
            block_transactions_rlp_length + tx_rlp_len + withdrawals_rlp_length + header_allowance;

        if let Some(limit) = block_size_limit
            && estimated_block_size_with_tx > limit
        {
            best_txs.mark_invalid(
                &pool_tx,
                InvalidPoolTransactionError::OversizedData {
                    size: estimated_block_size_with_tx,
                    limit,
                },
            );
            continue;
        }

        // There's only limited amount of blob space available per block, so we need to check if
        // the EIP-4844 can still fit in the block
        let is_pq = tx.ty() == n42_tx_types::FALCON_TX_TYPE_ID;
        if is_pq && pq_left == 0 {
            // It stays in the pool for a later block.
            best_txs.mark_invalid(
                &pool_tx,
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported),
            );
            continue;
        }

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
        let executed = builder.execute_transaction_with_commit_condition(tx, |result, _| {
            if crate::deposit_log::refused(deposit_contract, &result.logs) {
                CommitChanges::No
            } else {
                CommitChanges::Yes
            }
        });
        let gas_output = match executed {
            Ok(Some(gas_output)) => gas_output,
            // EIP-6110: its log would make the whole block invalid.
            Ok(None) => {
                crate::deposit_log::leave_out(&pool, tx_hash);
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::Consensus(
                        InvalidTransactionError::TxTypeNotSupported,
                    ),
                );
                continue;
            }
            Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                error, ..
            })) => {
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

        // add to the total blob gas used if the transaction successfully executed
        if let Some(blob_count) = tx_blob_count {
            block_blob_count += blob_count;

            // if we've reached the max blob count, we can skip blob txs entirely
            if block_blob_count == max_blob_count {
                best_txs.skip_blobs();
            }
        }

        pq_left -= u64::from(is_pq);
        block_transactions_rlp_length += tx_rlp_len;

        // update and add to total fees
        let gas_used = gas_output.tx_gas_used();
        let miner_fee = miner_fee.expect("fee is always valid; execution succeeded");
        total_fees += U256::from(miner_fee) * U256::from(gas_used);
        cumulative_tx_gas_used += gas_used;
        block_regular_gas_used += gas_output.regular_gas_used();
        block_state_gas_used += gas_output.state_gas_used();

        if let (Some(filter), Some(admitted)) = (includability.as_mut(), admitted) {
            filter.commit(admitted);
        }

        // Add blob tx sidecar to the payload.
        if let Some(sidecar) = blob_tx_sidecar {
            blob_sidecars.push_sidecar_variant(sidecar.as_ref().clone());
        }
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

    let BlockBuilderOutcome {
        execution_result,
        execution_state,
        block,
        block_access_list,
        ..
    } = if skip_state_root {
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
    } else if use_state_root_task {
        let mut task = state_root_handle.expect("state-root task exists if hook was installed");
        // The state-root task has been computing incrementally alongside tx execution.
        // This recv() waits for the final root hash — most work is already done.
        // Fall back to sync state root if the trie pipeline fails.
        builder.finish_with_state_root(state_provider.as_ref(), |_| match task.state_root() {
            Ok(outcome) => {
                debug!(
                    target: "payload_builder",
                    id = %payload_id,
                    state_root = ?outcome.state_root,
                    job = task.name(),
                    "received state root from state-root job"
                );
                Ok(Some((outcome.state_root, Arc::unwrap_or_clone(outcome.trie_updates))))
            }
            Err(err) => {
                warn!(target: "payload_builder", id = %payload_id, %err, "state-root job failed, falling back to sync state root");
                Ok(None)
            }
        })?
    } else {
        builder.finish(state_provider.as_ref(), None)?
    };

    let requests = chain_spec
        .is_prague_active_at_timestamp(attributes.timestamp())
        .then(|| execution_result.requests.clone());

    // Retain the transaction root and execution output so compact followers
    // can reuse work already authenticated by the leader's sealed block hash.
    let block_hash = block.hash();
    let transactions_root = block.header().transactions_root;
    let senders = block.senders().to_vec();
    let execution_output = BlockExecutionOutput {
        state: execution_state,
        result: execution_result,
    };
    reth_evm::payload_cache::store_payload_transactions_root(block_hash, transactions_root);
    reth_evm::payload_cache::store_broadcast_execution(
        block_hash,
        (execution_output.clone(), senders.clone()),
    );
    reth_evm::payload_cache::store_payload_execution(block_hash, (execution_output, senders));

    debug!(
        target: "payload_builder",
        id = %payload_id,
        sealed_block_header = ?block.sealed_header(),
        "sealed built block"
    );

    // On Profile 1 the block is measured as the gov5 wire block (B15, the
    // vote's and import's measure) with the largest header it can be sealed
    // with.
    let sealed_rlp_length = if profile1_chain {
        n42_consensus::profile1_sealed_block_wire_length(&block)
            - n42_chainspec::profile1::Profile1Header {
                header: block.header().clone(),
                mobile_registry_root: alloy_primitives::B256::ZERO,
            }
            .encode()
            .len()
            + profile1_max_header_rlp_length()
    } else {
        block.rlp_length()
    };
    if let Some(limit) = block_size_limit
        && sealed_rlp_length > limit
    {
        return Err(PayloadBuilderError::other(ConsensusError::BlockTooLarge {
            rlp_length: sealed_rlp_length,
            max_rlp_length: limit,
        }));
    }

    let block_access_list = block_access_list.map(|bal| bal.split().1);
    let payload = N42BuiltPayload::new(Arc::new(block), total_fees, requests, block_access_list)
        // add blob sidecars from the executed txs
        .with_sidecars(blob_sidecars);

    Ok(BuildOutcome::Better {
        payload,
        cached_reads,
    })
}

/// The outer block list and the transaction list headers at their largest,
/// and the empty verifier (wire) or ommers (import) list.
const BLOCK_LIST_HEADERS_RLP_LENGTH: usize = 2 * 9 + 1;

/// The largest RLP encoding of a Profile-1 header: all 24 elements at their
/// widest, the extra data at its 4,096-byte cap (gov5's QC envelope).
pub fn profile1_max_header_rlp_length() -> usize {
    use alloy_primitives::{B64, B256, Bloom, Bytes};
    static LENGTH: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LENGTH.get_or_init(|| {
        let root = B256::repeat_byte(0xff);
        n42_chainspec::profile1::Profile1Header {
            header: alloy_consensus::Header {
                parent_hash: root,
                ommers_hash: root,
                beneficiary: alloy_primitives::Address::repeat_byte(0xff),
                state_root: root,
                transactions_root: root,
                receipts_root: root,
                logs_bloom: Bloom::repeat_byte(0xff),
                difficulty: U256::MAX,
                number: u64::MAX,
                gas_limit: u64::MAX,
                gas_used: u64::MAX,
                timestamp: u64::MAX,
                extra_data: Bytes::from(vec![0xff; n42_consensus::MAX_GOV5_HEADER_EXTRA_BYTES]),
                mix_hash: root,
                nonce: B64::repeat_byte(0xff),
                base_fee_per_gas: Some(u64::MAX),
                withdrawals_root: Some(root),
                blob_gas_used: Some(u64::MAX),
                excess_blob_gas: Some(u64::MAX),
                parent_beacon_block_root: Some(root),
                requests_hash: Some(root),
                block_access_list_hash: None,
                slot_number: Some(u64::MAX),
            },
            mobile_registry_root: root,
        }
        .encode()
        .len()
    })
}
