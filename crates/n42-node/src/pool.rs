use crate::native_pool::N42PooledTransaction;
use n42_execution::N42EvmConfig;
use reth_chainspec::EthereumHardforks;
use reth_node_builder::{
    BuilderContext,
    components::{PoolBuilder, TxPoolBuilder},
    node::{FullNodeTypes, NodeTypes},
};
use reth_tasks::{RayonConfig, RuntimeBuilder, RuntimeConfig, TokioConfig};
use reth_transaction_pool::{
    CoinbaseTipOrdering, EthTransactionValidator, LocalTransactionConfig, PoolConfig, SubPoolLimit,
    TransactionValidationTaskExecutor, blobstore::DiskFileBlobStore,
};
use tracing::info;

const DEFAULT_POOL_MAX_TXS: usize = 100_000;
const DEFAULT_POOL_MAX_SIZE_BYTES: usize = 200 * 1024 * 1024;

fn configured_block_cap() -> Option<usize> {
    std::env::var("N42_MAX_TXS_PER_BLOCK")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|cap| *cap > 0)
}

fn adaptive_pool_limit_txs() -> usize {
    std::env::var("N42_POOL_MAX_TXS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|cap| *cap > 0)
        .unwrap_or_else(|| {
            configured_block_cap()
                .map(|cap| DEFAULT_POOL_MAX_TXS.max(cap.saturating_mul(3)))
                .unwrap_or(DEFAULT_POOL_MAX_TXS)
        })
}

fn adaptive_pool_limit_size(max_txs: usize) -> usize {
    std::env::var("N42_POOL_MAX_SIZE_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|mb| *mb > 0)
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .unwrap_or_else(|| DEFAULT_POOL_MAX_SIZE_BYTES.max(max_txs.saturating_mul(2 * 1024)))
}

/// N42 transaction pool type — uses DiskFileBlobStore for EIP-4844 blob transaction support.
pub type N42TransactionPool<Provider, Evm> = reth_transaction_pool::Pool<
    TransactionValidationTaskExecutor<EthTransactionValidator<Provider, N42PooledTransaction, Evm>>,
    CoinbaseTipOrdering<N42PooledTransaction>,
    DiskFileBlobStore,
>;

/// IDC high-bandwidth transaction pool builder.
///
/// Differences from EthereumPoolBuilder:
/// - EIP-4844 blob transactions enabled (DiskFileBlobStore)
/// - Larger pending/basefee/queued limits for IDC throughput
/// - Higher per-account slot limit
#[derive(Debug, Default, Clone, Copy)]
#[non_exhaustive]
pub struct N42PoolBuilder;

impl<Types, Node> PoolBuilder<Node, N42EvmConfig> for N42PoolBuilder
where
    Types: NodeTypes<
            ChainSpec: EthereumHardforks + reth_chainspec::EthChainSpec,
            Primitives = n42_tx_types::N42Primitives,
        >,
    Node: FullNodeTypes<Types = Types>,
{
    type Pool = N42TransactionPool<Node::Provider, N42EvmConfig>;

    async fn build_pool(
        self,
        ctx: &BuilderContext<Node>,
        mut evm_config: N42EvmConfig,
    ) -> eyre::Result<Self::Pool> {
        let blob_store = reth_node_builder::components::create_blob_store(ctx)?;

        // Dedicated runtime for TX pool validation tasks.
        // Isolates ECDSA recovery + DB read CPU from consensus/GossipSub,
        // preventing R1_collect latency spikes under high TX load.
        let low_mem = std::env::var("N42_LOW_MEMORY")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let default_threads: usize = if low_mem { 1 } else { 4 };
        let validation_threads: usize = std::env::var("N42_POOL_VALIDATION_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default_threads);

        // Leak the runtime so it lives as long as the process — avoids
        // "Cannot drop a runtime in a context where blocking is not allowed"
        // since build_pool() is async and Runtime::drop needs blocking.
        // RuntimeBuilder also owns three eager Rayon pools.  The validation
        // executor only uses the Tokio handle, so inheriting the machine-wide
        // defaults here used to create another cpu/rpc/storage set (525
        // threads on the 256-thread benchmark host) for every validator.
        let auxiliary_rayon = RayonConfig {
            cpu_threads: Some(1),
            reserved_cpu_cores: 0,
            rpc_threads: Some(1),
            storage_threads: Some(1),
            max_blocking_tasks: 1,
            proof_storage_worker_threads: Some(1),
            proof_account_worker_threads: Some(1),
            prewarming_threads: Some(1),
            bal_streaming_threads: Some(1),
            state_trie_overlay_worker_threads: Some(1),
        };
        let runtime_config = RuntimeConfig::default()
            .with_tokio(TokioConfig::Owned {
                worker_threads: Some(validation_threads),
                thread_keep_alive: std::time::Duration::from_secs(60),
                thread_name: "pool-val",
            })
            .with_rayon(auxiliary_rayon);
        let pool_runtime: &'static _ =
            Box::leak(Box::new(RuntimeBuilder::new(runtime_config).build()?));

        info!(
            target: "n42::pool",
            threads = validation_threads,
            auxiliary_rayon_threads = 3,
            "TX pool validation running on dedicated runtime"
        );

        // Native 0x50 (Ed25519) transactions are admitted only on chains whose
        // genesis sets `altSigTx`; otherwise the pool stays Ethereum-only.
        let alt_sig = n42_chainspec::native::alt_sig_tx_enabled(
            reth_chainspec::EthChainSpec::genesis(&*ctx.chain_spec()),
        );
        n42_tx_types::set_alt_sig_enabled(alt_sig);
        info!(target: "n42::pool", alt_sig, "native 0x50 transaction admission");

        // Profile 1 has a block each `blockIntervalMs`; `amsterdamTime` is
        // the only rule of the pool that depends on the next block's time.
        let spec = ctx.chain_spec();
        let genesis = reth_chainspec::EthChainSpec::genesis(&*spec);
        if n42_chainspec::profile1::genesis_declares_profile(genesis) {
            let config = n42_chainspec::profile1::Profile1Config::from_genesis(genesis)
                .map_err(|error| eyre::eyre!("{error}"))?;
            evm_config = evm_config.judging_next_block(config.block_interval_ms / 1000);
        }

        let additional_tasks = ctx.config().txpool.additional_validation_tasks.max(16);
        let mut validator_builder =
            TransactionValidationTaskExecutor::eth_builder(ctx.provider().clone(), evm_config);
        if alt_sig {
            validator_builder =
                validator_builder.with_custom_tx_type(n42_tx_types::ALT_SIG_TX_TYPE_ID);
        }
        // 0x05 (Falcon-512) from the height the genesis names; the rule below
        // holds it back until the next block may carry it.
        let pq_tx_block = n42_chainspec::native::pq_tx_block(
            reth_chainspec::EthChainSpec::genesis(&*ctx.chain_spec()),
        )
        .map_err(|error| eyre::eyre!(error))?;
        if pq_tx_block.is_some() {
            validator_builder =
                validator_builder.with_custom_tx_type(n42_tx_types::FALCON_TX_TYPE_ID);
            info!(target: "n42::pool", pq_tx_block, "native 0x05 transaction admission");
        }
        // C2: Profile 1 has no blob transactions. With 0x50 off (Profile 1
        // has no `altSigTx`) the pool then admits exactly 0x00, 0x01, 0x02
        // and 0x04 (C1-C4); block import refuses the others as well
        // (`N42Consensus::validate_block_pre_execution`).
        let profile1 = n42_chainspec::profile1::genesis_declares_profile(
            reth_chainspec::EthChainSpec::genesis(&*ctx.chain_spec()),
        );
        if profile1 {
            validator_builder = validator_builder.no_eip4844();
            info!(target: "n42::pool", "profile 1: blob transactions are not admitted (C2)");
        }
        let mut validator = validator_builder
            .with_local_transactions_config(ctx.pool_config().local_transactions_config.clone())
            .set_tx_fee_cap(ctx.config().rpc.rpc_tx_fee_cap)
            .with_max_tx_input_bytes(ctx.config().txpool.max_tx_input_bytes)
            .with_max_tx_gas_limit(ctx.config().txpool.max_tx_gas_limit)
            .with_minimum_priority_fee(ctx.config().txpool.minimum_priority_fee)
            .build::<N42PooledTransaction, _>(blob_store.clone());
        // A transaction whose up-front cost overflows 256 bits is invalid
        // (execution refuses it, `n42_execution::upfront_cost`); reth's pool
        // saturates the cost, so it is refused here. On Profile 1 the
        // transactions no block can carry are refused as well
        // (`crate::p1_admission`, P1_INCLUDABILITY section 5.1 items 1, 7
        // and 8): every path into the pool runs this check, the reload of
        // the local transactions backup at start-up included.
        let mut rules = if profile1 {
            crate::p1_admission::Rules::profile1(crate::p1_admission::sender_code_from(
                ctx.provider().clone(),
            ))
        } else {
            crate::p1_admission::Rules::default()
        };
        rules.pq_tx_valid = pq_tx_block
            .map(|first| crate::p1_admission::pq_tx_valid_from(ctx.provider().clone(), first));
        crate::p1_admission::install(rules.clone());
        validator
            .set_additional_stateless_validation(crate::p1_admission::stateless_validation(rules));
        if profile1 {
            info!(target: "n42::pool",
                "profile 1: self-sponsored authorizations, legacy transactions without chain id and senders with code are not admitted");
        }
        let validator =
            TransactionValidationTaskExecutor::spawn(validator, pool_runtime, additional_tasks);

        let pool_config = idc_pool_config(&ctx.pool_config(), profile1);

        let pool = TxPoolBuilder::new(ctx)
            .with_validator(validator)
            .build_and_spawn_maintenance_task(blob_store, pool_config)?;

        // Section 5.1 item 8: an account a block gives code (a delegation
        // lands) loses its pooled transactions on that canonical update.
        if profile1 {
            use reth_chain_state::CanonStateSubscriptions as _;
            ctx.task_executor().spawn_critical_task(
                "profile 1 sender-code eviction",
                crate::p1_admission::evict_on_canonical_updates(
                    pool.clone(),
                    ctx.provider().canonical_state_stream(),
                ),
            );
        }

        Ok(pool)
    }
}

/// IDC-optimized pool configuration: higher limits for high-bandwidth, large-memory nodes.
///
/// With 2G gas limit and 2s slot, each block can hold ~95k txs.
/// Pool must buffer several blocks worth of txs during burst injection.
///
/// When `N42_LOW_MEMORY=1`, limits are reduced ~20× to save ~570 MB per node,
/// suitable for local multi-node testnets where memory is the bottleneck.
///
/// The pending listener holds as many hashes as the pending pool holds
/// transactions: a hash that finds it full is dropped, and the bridge that
/// broadcasts local transactions never sees it.
///
/// On Profile 1 a transaction from RPC is held to the same limits as one
/// from the network: the count per sender and the eviction by price.
pub(crate) fn idc_pool_config(base: &PoolConfig, profile1: bool) -> PoolConfig {
    let limits = idc_pool_limits(base);
    PoolConfig {
        local_transactions_config: LocalTransactionConfig {
            no_exemptions: profile1 || limits.local_transactions_config.no_exemptions,
            ..limits.local_transactions_config.clone()
        },
        pending_tx_listener_buffer_size: limits
            .pending_limit
            .max_txs
            .max(base.pending_tx_listener_buffer_size),
        ..limits
    }
}

fn idc_pool_limits(base: &PoolConfig) -> PoolConfig {
    let low_mem = std::env::var("N42_LOW_MEMORY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if low_mem {
        info!(target: "n42::pool", "LOW_MEMORY mode: pool limits reduced (5K txs, 10MB per subpool)");
        PoolConfig {
            pending_limit: SubPoolLimit {
                max_txs: 5_000,
                max_size: 10 * 1024 * 1024,
            },
            basefee_limit: SubPoolLimit {
                max_txs: 5_000,
                max_size: 10 * 1024 * 1024,
            },
            queued_limit: SubPoolLimit {
                max_txs: 5_000,
                max_size: 10 * 1024 * 1024,
            },
            blob_limit: SubPoolLimit {
                max_txs: 16,
                max_size: 4 * 1024 * 1024,
            },
            max_account_slots: 1_024,
            ..base.clone()
        }
    } else {
        let max_txs = adaptive_pool_limit_txs();
        let max_size = adaptive_pool_limit_size(max_txs);
        if max_txs != DEFAULT_POOL_MAX_TXS || max_size != DEFAULT_POOL_MAX_SIZE_BYTES {
            info!(
                target: "n42::pool",
                block_cap = configured_block_cap(),
                max_txs,
                max_size_mb = max_size / (1024 * 1024),
                "benchmark pool limits scaled for larger block cap"
            );
        }
        PoolConfig {
            pending_limit: SubPoolLimit { max_txs, max_size },
            basefee_limit: SubPoolLimit { max_txs, max_size },
            queued_limit: SubPoolLimit { max_txs, max_size },
            blob_limit: SubPoolLimit {
                max_txs: 256,
                max_size: 50 * 1024 * 1024,
            },
            max_account_slots: 16_384,
            ..base.clone()
        }
    }
}
