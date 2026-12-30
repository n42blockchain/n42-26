mod chainspec_parser;
mod cp1_anchor;
mod cp1_import;
#[cfg(all(feature = "jemalloc-prof", unix))]
mod heap_profile;
mod handover_export;
mod handover_start;
mod keystore;
mod p1_cli_intake;
#[cfg(feature = "pprof")]
mod pprof_capture;
mod rpc_forwarder;
mod rpc_pending_block;
mod secret_file;
mod stored_view;
mod void_start;

// jemalloc is unix-only; tikv-jemallocator is a target.'cfg(unix)' dependency,
// so the `feature = "jemalloc"` cfg is gated on `unix` to keep Windows builds happy.
#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use alloy_consensus::Header;
use alloy_genesis::Genesis;
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_rpc_types_engine::{ExecutionData, PayloadStatusEnum};
use clap::Parser;
use n42_chainspec::{ConsensusConfig, ValidatorInfo};
use n42_consensus::{
    ConsensusEngine, EpochManager, N42HeaderProfile, ValidatorSet, ValidatorSetResolver,
};
use n42_consensus_service::disk_guard;
use n42_consensus_service::el::ExecutionPath;
use n42_consensus_service::{
    ReplayExecutionPlan, bootstrap::Gov5BootstrapBundle, build_replay_execution_plan_with_profile,
    first_start, given_floor, void_views,
};
use n42_jmt::{EMPTY_CODE_HASH, PersistentSbmt, PersistentTwig};
use n42_network::NetworkService;
use n42_network::{
    FinalizedRangeVerification, ShardedStarHub, ShardedStarHubConfig, TransportConfig,
    build_interop_observer_swarm, build_interop_participant_swarm,
    build_swarm_with_validator_index, decode_finalized_range_stream,
    deterministic_validator_keypair, gov5_header_view, verify_finalized_range_stream,
};
use n42_node::attestation_store::AttestationStore;
use n42_node::consensus_state::configured_min_mobile_verifiers;
use n42_node::epoch_schedule::EpochSchedule;
use n42_node::mobile_bridge::MobileVerificationBridge;
use n42_node::mobile_evidence::spawn_mobile_evidence_writeback;
use n42_node::mobile_packet::mobile_packet_loop;
use n42_node::mobile_reward::MobileRewardManager;
use n42_node::persistence;
use n42_node::qmdb_state::{gov5_qmdb_genesis_tree, gov5_replay_execution_genesis};
use n42_node::qmdb_state_root::{
    DEFAULT_QMDB_REBASE_BLOCKS, DEFAULT_QMDB_REPLAY_DEPTH, Gov5QmdbStateRootStore,
};
use n42_node::stored_chain::StoredChain;
use n42_node::rpc::{N42ApiServer, N42RpcServer};
use n42_node::staking::StakingManager;
use n42_node::tx_bridge::TxPoolBridge;
use n42_node::{ConsensusOrchestrator, N42Node, ObserverOrchestrator, SharedConsensusState};
use n42_node::{configured_validator_peer_ids, expected_validator_peer_ids_with_policy};
use n42_primitives::BlsSecretKey;
use n42_twig_core::qmdb_compat::{
    QmdbPortableSnapshot, QmdbPortableVerification, verify_portable_stream,
};
use n42_zkproof::{MockProver, ProofScheduler, ProofStore};
use reth_chainspec::{
    ChainSpec, ChainSpecProvider, EthereumHardfork, EthereumHardforks, ForkCondition,
};
use reth_ethereum_cli::Cli;
use reth_node_core::args::{DefaultEngineValues, DefaultRpcServerArgs, RpcStateCacheArgs};
use reth_node_core::version::{
    RethCliVersionConsts, try_init_version_metadata, unknown_version_metadata,
};
use reth_primitives_traits::SealedHeader;
use reth_storage_api::{BlockHashReader, BlockNumReader, BlockReader, HeaderProvider};
use reth_transaction_pool::TransactionPool;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once, atomic::AtomicBool};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

/// E14 fork-choice tags of a Profile-1 node over reth: block links from the
/// Profile-1 header registry (the block being committed may not be canonical
/// yet) or else from reth, and the highest block reth has persisted (its
/// database tip until reth's first write in this run). The tags never fall
/// below reth's stored safe/finalized block at start (P after a CP1 bundle
/// start, the last run's tags after a restart).
fn profile1_fcu_tags<N>(
    provider: reth_provider::providers::BlockchainProvider<N>,
) -> n42_consensus_service::fcu_tags::ForkchoiceTags
where
    N: reth_provider::providers::ProviderNodeTypes<Primitives = n42_tx_types::N42Primitives>,
{
    let in_memory = provider.canonical_in_memory_state();
    let stored_safe = in_memory.get_safe_num_hash().map(|block| block.number);
    let stored_finalized = in_memory.get_finalized_num_hash().map(|block| block.number);
    let database = provider.clone();
    n42_consensus_service::fcu_tags::ForkchoiceTags::new(
        move |hash| {
            if let Some(header) = n42_consensus::remembered_profile1_header(hash) {
                return Some((header.header.number, header.header.parent_hash));
            }
            provider
                .header(*hash)
                .ok()
                .flatten()
                .map(|header| (header.number, header.parent_hash))
        },
        move || {
            in_memory
                .get_persisted_num_hash()
                .map(|block| (block.number, block.hash))
        },
    )
    .with_database_tip(move || {
        let provider = reth_provider::DatabaseProviderFactory::database_provider_ro(&database).ok()?;
        let number = provider.last_block_number().ok()?;
        let hash = provider.block_hash(number).ok()??;
        Some((number, hash))
    })
    .with_floor(stored_safe, stored_finalized)
}

/// The exact native encoding of the canonical header `hash` for serving: the
/// in-memory registry, else the durable header store (both keccak-checked by
/// `gov5_native_header_rlp`), else recovered from reth's header when an
/// encoding of it hashes to `hash` (gov5 shapes, or a 24-element Profile-1
/// header with the zero mobile-registry root). Never a header whose keccak
/// is not `hash`.
fn serving_native_header(header: &alloy_consensus::Header, hash: B256) -> Result<Vec<u8>, String> {
    if let Some(raw) = n42_consensus::gov5_native_header_rlp(&hash) {
        return Ok(raw.to_vec());
    }
    if let Some(native) = n42_consensus::Gov5NativeHeader::recover(header, hash) {
        return Ok(native.encode());
    }
    let profile1 = n42_chainspec::profile1::Profile1Header {
        header: header.clone(),
        mobile_registry_root: B256::ZERO,
    };
    if profile1.hash() == hash {
        return Ok(profile1.encode());
    }
    Err(format!(
        "native header {hash} is neither remembered, stored nor recoverable"
    ))
}

/// Makes the native header of `hash` resolvable by `encode_gov5_block_rlp`:
/// a header found only by recovery is remembered for it.
fn ensure_serving_native_header(header: &alloy_consensus::Header, hash: B256) -> Result<(), String> {
    if n42_consensus::gov5_native_header_rlp(&hash).is_none() {
        let raw = serving_native_header(header, hash)?;
        n42_consensus::remember_gov5_native_header(&raw);
    }
    Ok(())
}

/// Serve gov5 bodies-by-range from one consistent storage view per batch.
///
/// `block_by_number` and `block_hash` on the blockchain provider each take
/// their own snapshot, so a reorg or a persistence step between the two calls
/// could pair a body with another block's canonical hash;
/// `encode_gov5_block_rlp` would then reject the pair via its `hash_slow()`
/// check and the whole range would fail. A `ConsistentProvider` pins one
/// database read transaction plus one in-memory canonical snapshot for the
/// batch; it is dropped before the batch is written to the peer so the read
/// transaction never outlives the socket pacing.
fn gov5_canonical_block_reader<N>(
    provider: reth_provider::providers::BlockchainProvider<N>,
) -> n42_network::Gov5CanonicalBlockReader
where
    N: reth_provider::providers::ProviderNodeTypes<Primitives = n42_tx_types::N42Primitives>,
{
    let best_provider = provider.clone();
    let hash_provider = provider.clone();
    let header_provider = provider.clone();
    n42_network::Gov5CanonicalBlockReader::new_ranged(
        move || {
            best_provider
                .best_block_number()
                .map_err(|error| error.to_string())
        },
        move |numbers, take| {
            let view = provider
                .consistent_provider()
                .map_err(|error| error.to_string())?;
            for number in numbers {
                let Some(block) = view
                    .block_by_number(number)
                    .map_err(|error| error.to_string())?
                else {
                    break;
                };
                let block_hash = view
                    .block_hash(number)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| {
                        format!("canonical hash is missing for persisted block {number}")
                    })?;
                // Profile 1 (PR 8): the 24-element header is remembered by
                // hash or read from the durable header store; the reth header
                // does not hash to it in general.
                ensure_serving_native_header(&block.header, block_hash)?;
                let execution = ExecutionData::from_block_unchecked(block_hash, &block);
                drop(block);
                let rlp = n42_network::encode_gov5_block_rlp(&execution)
                    .map_err(|error| error.to_string())?;
                drop(execution);
                if !take(rlp) {
                    break;
                }
            }
            Ok(())
        },
    )
    // Headers only (bodies_by_range/2 HEADERS_ONLY, commit_qc/1): the exact
    // gov5/Profile-1 encoding, remembered by hash or recovered from reth's.
    .with_header_reader(move |numbers| {
        let view = header_provider
            .consistent_provider()
            .map_err(|error| error.to_string())?;
        let mut headers = Vec::with_capacity(numbers.size_hint().0);
        for number in numbers {
            let Some(header) = view
                .header_by_number(number)
                .map_err(|error| error.to_string())?
            else {
                break;
            };
            let hash = view
                .block_hash(number)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("canonical hash is missing for header {number}"))?;
            headers.push(serving_native_header(&header, hash)?);
        }
        Ok(headers)
    })
    .with_hash_reader(move |hash| {
        let view = hash_provider
            .consistent_provider()
            .map_err(|e| e.to_string())?;
        let Some(block) = view.block(hash.into()).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        if view
            .block_hash(block.header.number)
            .map_err(|e| e.to_string())?
            != Some(hash)
        {
            return Ok(None);
        }
        ensure_serving_native_header(&block.header, hash)?;
        let execution = ExecutionData::from_block_unchecked(hash, &block);
        drop(block);
        n42_network::encode_gov5_block_rlp(&execution)
            .map(Some)
            .map_err(|e| e.to_string())
    })
}

/// The serving reader of a consensus participant: ranges and commit_qc stop
/// at the committed tip, not at reth's head. A leader's build forkchoice
/// update makes its locked (prepare-certified, uncommitted) block canonical,
/// and an ahead build may extend it further, so `best_block_number` can run
/// ahead of what is committed. The tip starts at the persisted committed
/// block (`committed`, else genesis) and moves with each commit the
/// orchestrator reports.
fn gov5_committed_block_reader<N>(
    provider: reth_provider::providers::BlockchainProvider<N>,
    committed: Option<B256>,
) -> eyre::Result<n42_network::Gov5CanonicalBlockReader>
where
    N: reth_provider::providers::ProviderNodeTypes<Primitives = n42_tx_types::N42Primitives>,
{
    let start = match committed {
        Some(hash) => hash,
        None => provider
            .block_hash(0)?
            .ok_or_else(|| eyre::eyre!("genesis hash is missing"))?,
    };
    let number_provider = provider.clone();
    let reader = gov5_canonical_block_reader(provider).with_committed_resolver(move |hash| {
        let view = number_provider
            .consistent_provider()
            .map_err(|e| e.to_string())?;
        let Some(number) = view.block_number(hash).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        Ok((view.block_hash(number).map_err(|e| e.to_string())? == Some(hash)).then_some(number))
    });
    reader.note_committed(start);
    Ok(reader)
}

/// AM35: opens the block journal beside the vote log. Profile 1 always
/// journals; elsewhere `N42_BLOCK_JOURNAL=0` turns it off (with a warning).
/// Observers cast no votes and keep none.
fn open_block_journal(
    data_dir: &Path,
    profile1_node: bool,
    observer_mode: bool,
    db_sync_durable: bool,
) -> eyre::Result<Option<Arc<n42_consensus_service::block_journal::BlockJournal>>> {
    if observer_mode {
        return Ok(None);
    }
    let disabled = std::env::var("N42_BLOCK_JOURNAL")
        .is_ok_and(|value| matches!(value.as_str(), "0" | "false" | "off"));
    if disabled {
        if profile1_node {
            return Err(eyre::eyre!(
                "N42_BLOCK_JOURNAL=0 is refused on Profile 1: AM35 requires every R2 vote's block to be durable before the vote"
            ));
        }
        warn!(target: "n42::cli", "N42_BLOCK_JOURNAL=0: R2 votes no longer wait for their block to be durable; a whole-set power loss can halt the chain");
        return Ok(None);
    }
    if !db_sync_durable {
        return Err(eyre::eyre!(
            "--db.sync-mode other than Durable is refused: AM35 counts a block persisted by reth as durable only under a synced commit"
        ));
    }
    let path = data_dir.join(n42_consensus_service::block_journal::BLOCK_JOURNAL_FILE);
    let (journal, report) = n42_consensus_service::block_journal::BlockJournal::open(path.clone())
        .map_err(|error| eyre::eyre!("failed to open the block journal {}: {error}", path.display()))?;
    if report.truncated_bytes > 0 {
        warn!(
            target: "n42::cli",
            path = %path.display(),
            records = report.records,
            truncated_bytes = report.truncated_bytes,
            reason = report.truncation_reason.as_deref().unwrap_or_default(),
            "block journal: dropped a torn or damaged tail (an append that never returned)"
        );
    }
    info!(target: "n42::cli", path = %path.display(), records = report.records, "AM35 block journal opened");
    Ok(Some(Arc::new(journal)))
}

/// Profile 1: opens the durable native header store in the consensus data
/// directory and installs it behind the header registry, so headers of blocks
/// executed before a restart can still be served. Other profiles recover
/// their native headers from reth's and keep none.
fn open_native_header_store(
    data_dir: &Path,
    profile1_node: bool,
) -> eyre::Result<Option<Arc<n42_consensus_service::native_header_store::NativeHeaderStore>>> {
    use n42_consensus_service::native_header_store::{NATIVE_HEADER_STORE_FILE, NativeHeaderStore};
    if !profile1_node {
        return Ok(None);
    }
    let path = data_dir.join(NATIVE_HEADER_STORE_FILE);
    let (store, report) = NativeHeaderStore::open(&path).map_err(|error| {
        eyre::eyre!("failed to open the native header store {}: {error}", path.display())
    })?;
    if report.truncated_bytes > 0 {
        warn!(
            target: "n42::cli",
            path = %path.display(),
            records = report.records,
            truncated_bytes = report.truncated_bytes,
            reason = report.truncation_reason.as_deref().unwrap_or_default(),
            "native header store: dropped a torn or damaged tail"
        );
    }
    info!(
        target: "n42::cli",
        path = %path.display(),
        records = report.records,
        max_number = ?report.max_number,
        "Profile-1 native header store opened"
    );
    let store = Arc::new(store);
    n42_consensus::install_native_header_backend(store.clone());
    Ok(Some(store))
}

/// How far back a sweep looks: as far as the registry can hold.
const NATIVE_HEADER_SWEEP_BLOCKS: u64 = 8192;

/// Appends the native headers of `blocks` (number, hash) that the store lacks,
/// in one write: the remembered one, else the one made from reth's `header`,
/// as the registry may have let it go in a long stall. Returns (written, not
/// found).
fn persist_native_headers(
    store: &n42_consensus_service::native_header_store::NativeHeaderStore,
    blocks: impl IntoIterator<Item = (u64, B256)>,
    header: impl Fn(B256) -> Option<alloy_consensus::Header>,
) -> (usize, usize) {
    let mut batch: Vec<(u64, Arc<[u8]>)> = Vec::new();
    let mut missing = 0;
    for (number, hash) in blocks {
        if store.contains(&hash) {
            continue;
        }
        match n42_consensus::cached_gov5_native_header_rlp(&hash) {
            Some(raw) if alloy_primitives::keccak256(&raw) == hash => batch.push((number, raw)),
            _ => match header(hash).and_then(|header| serving_native_header(&header, hash).ok()) {
                Some(raw) => batch.push((number, raw.into())),
                None => missing += 1,
            },
        }
    }
    let written = match store.append_batch(batch.iter().map(|(number, raw)| (*number, raw.as_ref()))) {
        Ok(written) => written,
        Err(error) => {
            warn!(target: "n42::profile1", %error, headers = batch.len(), "native header store append failed");
            0
        }
    };
    (written, missing)
}

/// Keeps the native header store complete for the canonical chain: every
/// block reth makes canonical (live commits, range catch-up, AM35 journal
/// replay) has its header appended. A
/// lagged subscription and the start are covered by a sweep over the last
/// [`NATIVE_HEADER_SWEEP_BLOCKS`] canonical blocks.
fn spawn_native_header_persister<N>(
    store: Arc<n42_consensus_service::native_header_store::NativeHeaderStore>,
    provider: reth_provider::providers::BlockchainProvider<N>,
    task_executor: &reth_tasks::TaskExecutor,
) where
    N: reth_provider::providers::ProviderNodeTypes<Primitives = n42_tx_types::N42Primitives>,
{
    let mut canonical = reth_provider::CanonStateSubscriptions::subscribe_to_canonical_state(&provider);
    let sweep = move |store: &n42_consensus_service::native_header_store::NativeHeaderStore| {
        let Ok(best) = provider.best_block_number() else {
            return (0, 0);
        };
        let from = best.saturating_sub(NATIVE_HEADER_SWEEP_BLOCKS - 1);
        let blocks = (from..=best)
            .filter_map(|number| provider.block_hash(number).ok().flatten().map(|hash| (number, hash)))
            .collect::<Vec<_>>();
        persist_native_headers(store, blocks, |hash| provider.header(hash).ok().flatten())
    };
    task_executor.spawn_critical_task(
        "n42-profile1-native-header-store",
        Box::pin(async move {
            use tokio::sync::broadcast::error::RecvError;
            let (written, missing) = sweep(&store);
            info!(target: "n42::profile1", written, missing, stored = store.len(), "native header store: startup sweep");
            loop {
                let notification = match canonical.recv().await {
                    Ok(notification) => notification,
                    Err(RecvError::Closed) => break,
                    Err(RecvError::Lagged(missed)) => {
                        let (written, missing) = sweep(&store);
                        warn!(target: "n42::profile1", missed, written, missing, "native header store missed canonical notifications; swept the recent chain");
                        continue;
                    }
                };
                let committed = notification.committed();
                let (_, missing) = persist_native_headers(
                    &store,
                    committed
                        .blocks_iter()
                        .map(|block| (block.header().number, block.hash())),
                    |hash| {
                        committed
                            .blocks_iter()
                            .find(|block| block.hash() == hash)
                            .map(|block| block.header().clone())
                    },
                );
                if missing > 0 {
                    warn!(
                        target: "n42::profile1",
                        missing,
                        tip = committed.tip().header().number,
                        "native header store: canonical blocks whose native header is neither remembered nor made from reth's"
                    );
                }
            }
        }),
    );
}

fn env_bool(name: &str) -> bool {
    std::env::var(name)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn validate_immediate_persistence(
    persistence_threshold: u64,
    state_masking_blocks: u64,
    memory_block_buffer_target: u64,
) -> Result<(), String> {
    if persistence_threshold == 0 && state_masking_blocks == 0 && memory_block_buffer_target == 0 {
        return Ok(());
    }
    Err(format!(
        "N42 requires immediate persistence (threshold=0, state masking=0, memory buffer=0); got threshold={persistence_threshold}, state masking={state_masking_blocks}, memory buffer={memory_block_buffer_target}"
    ))
}

fn authenticated_native_producer_head(
    header: alloy_consensus::Header,
    expected_hash: alloy_primitives::B256,
) -> eyre::Result<n42_consensus::Gov5NativeHeader> {
    let with_zero_registry = n42_consensus::Gov5NativeHeader {
        header: header.clone(),
        mobile_registry_root: Some(alloy_primitives::B256::ZERO),
    };
    if with_zero_registry.hash() == expected_hash {
        return Ok(with_zero_registry);
    }
    // Gov5's genesis omits the registry field, and so does every header of a
    // chain run by Gov5 since it moved the root behind Glamsterdam. Either is
    // authenticated by its exact native hash, like the zero-registry form.
    let without_registry = n42_consensus::Gov5NativeHeader {
        header,
        mobile_registry_root: None,
    };
    if without_registry.hash() == expected_hash {
        return Ok(without_registry);
    }
    Err(eyre::eyre!(
        "native producer requires a head authenticated with a zero registry root or none"
    ))
}

fn env_parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|s| s.parse().ok())
}

/// Gov5 H2 blocks are proof-of-stake-style execution blocks and never receive an Ethereum PoW
/// block reward. The source genesis predates the standard Paris fields, so make that execution
/// rule explicit without changing the authenticated Gov5 genesis header.
fn activate_gov5_pos_execution(chain: &mut ChainSpec) {
    chain.hardforks.insert(
        EthereumHardfork::Paris,
        ForkCondition::TTD {
            activation_block_number: 0,
            fork_block: Some(0),
            total_difficulty: U256::ZERO,
        },
    );
    chain.paris_block_and_final_difficulty = Some((0, U256::ZERO));
    chain.genesis.config.terminal_total_difficulty = Some(U256::ZERO);
    chain.genesis.config.merge_netsplit_block = Some(0);
    debug_assert!(chain.is_paris_active_at_block(0));
}

/// gov5 runs Prague from its `pectraTime` (EIP-2935 history storage, the
/// EIP-7002/7251 end-of-block system calls, EIP-7702), which the chain-94
/// genesis file carries under a name reth does not read. The QMDB root of every
/// gov5 block includes those writes, so a member that recomputes roots must run
/// the same fork: `N42_GOV5_PRAGUE_TIME=<unix seconds>` activates it. Recorded
/// chain-94 blocks 13,560,376..13,565,343 reproduce their roots only with it.
fn apply_gov5_prague_time(chain: &mut ChainSpec) -> Option<u64> {
    let prague_time = env_parse::<u64>("N42_GOV5_PRAGUE_TIME")?;
    chain.hardforks.insert(
        EthereumHardfork::Prague,
        ForkCondition::Timestamp(prague_time),
    );
    chain.genesis.config.prague_time = Some(prague_time);
    Some(prague_time)
}

fn resolve_observer_genesis_hash(
    local_genesis_hash: B256,
    configured_hash: Option<&str>,
) -> eyre::Result<B256> {
    let Some(configured_hash) = configured_hash else {
        return Ok(local_genesis_hash);
    };

    configured_hash.parse::<B256>().map_err(|error| {
        eyre::eyre!("N42_INTEROP_GENESIS_HASH must be a 32-byte 0x-prefixed hash: {error}")
    })
}

/// The parallel import of other nodes' blocks, when `N42_PARALLEL_IMPORT=1`.
/// The follower import reading a block's parent from the provider when it
/// is canonical or persisted, and otherwise from the engine tree, which
/// holds a block from the moment it has validated it: the state the engine's
/// own validation of the next block reads. A hash neither knows has no
/// state here.
/// Range catch-up (devlog-195 Stage 2): the pool that verifies senders
/// ahead of the engine into the caches its payload conversion reads.
/// `None` when the pool cannot be built; the engine then recovers them.
fn range_sender_warmup(
    cache: Option<n42_execution::SenderRecoveryCache>,
) -> Option<std::sync::Arc<n42_execution::SenderWarmup>> {
    let threads = n42_execution::SenderWarmup::threads_from_env();
    match n42_execution::SenderWarmup::new(cache, threads) {
        Ok(warmup) => {
            info!(target: "n42::cli", threads, "range catch-up sender warm-up pool ready");
            Some(std::sync::Arc::new(warmup))
        }
        Err(error) => {
            warn!(target: "n42::cli", %error, "range catch-up sender warm-up pool unavailable");
            None
        }
    }
}

fn follower_import<N>(
    config: n42_execution::N42EvmConfig,
    provider: reth_provider::providers::BlockchainProvider<N>,
) -> Option<n42_node::el::FollowerImport>
where
    N: reth_provider::providers::ProviderNodeTypes,
{
    n42_node::el::FollowerImport::configured(config, move |hash| {
        use reth_provider::StateProviderFactory as _;
        if let Ok(state) = provider.state_by_block_hash(hash) {
            metrics::counter!("n42_parallel_import_parent_state_total", "source" => "provider")
                .increment(1);
            return Some(state);
        }
        let state = provider.executed_state_by_block_hash(hash).ok().flatten()?;
        metrics::counter!("n42_parallel_import_parent_state_total", "source" => "engine-tree")
            .increment(1);
        Some(state)
    })
}

/// Profile 1 (design 3.4): the deferred proposal check over the parent's
/// post-state, from reth's persisted state or its engine tree.
fn profile1_deferred_checker<N>(
    provider: reth_provider::providers::BlockchainProvider<N>,
) -> n42_node::el::DeferredChecker
where
    N: reth_provider::providers::ProviderNodeTypes<ChainSpec = reth_chainspec::ChainSpec>,
{
    use reth_chainspec::ChainSpecProvider as _;
    let chain_spec = provider.chain_spec();
    n42_node::el::DeferredChecker::new(chain_spec, move |hash| {
        use reth_provider::StateProviderFactory as _;
        if let Ok(state) = provider.state_by_block_hash(hash) {
            return Some(state);
        }
        provider.executed_state_by_block_hash(hash).ok().flatten()
    })
}

fn resolve_header_profile(
    gov5_interop_mode: bool,
    gov5_profile_requested: bool,
    interop_genesis_hash: Option<&str>,
) -> eyre::Result<N42HeaderProfile> {
    if !gov5_profile_requested {
        return Ok(N42HeaderProfile::Ethereum);
    }
    if !gov5_interop_mode {
        return Err(eyre::eyre!(
            "N42_GOV5_HEADER_PROFILE requires observer or H2-v4 participant mode"
        ));
    }
    if interop_genesis_hash.is_none() {
        return Err(eyre::eyre!(
            "N42_INTEROP_GENESIS_HASH is required with N42_GOV5_HEADER_PROFILE"
        ));
    }
    Ok(N42HeaderProfile::Gov5H2)
}

const fn bootstrap_bundle_mode_allowed(
    observer_mode: bool,
    h2_v4_participant: bool,
    header_profile: N42HeaderProfile,
) -> bool {
    (observer_mode || h2_v4_participant) && matches!(header_profile, N42HeaderProfile::Gov5H2)
}

fn verify_observer_qmdb_bootstrap(
    path: &Path,
    chain_id: u64,
    genesis_hash: B256,
    expected_block: u64,
    expected_block_hash: B256,
    expected_root: B256,
) -> eyre::Result<QmdbPortableVerification> {
    let file = File::open(path).map_err(|error| {
        eyre::eyre!(
            "failed to open N42_QMDB_BOOTSTRAP {}: {error}",
            path.display()
        )
    })?;
    let expected_genesis: [u8; 32] = genesis_hash.into();
    let verified = verify_portable_stream(BufReader::new(file), chain_id, &expected_genesis)
        .map_err(|error| eyre::eyre!("invalid QMDB bootstrap {}: {error}", path.display()))?;
    if verified.block_number != expected_block {
        return Err(eyre::eyre!(
            "QMDB bootstrap block {} does not equal N42_QMDB_BOOTSTRAP_BLOCK {expected_block}",
            verified.block_number
        ));
    }
    if verified.block_hash.as_slice() != expected_block_hash.as_slice() {
        return Err(eyre::eyre!(
            "QMDB bootstrap block hash does not equal N42_QMDB_BOOTSTRAP_BLOCK_HASH"
        ));
    }
    if verified.root.as_slice() != expected_root.as_slice() {
        return Err(eyre::eyre!(
            "QMDB bootstrap root does not equal N42_QMDB_BOOTSTRAP_ROOT"
        ));
    }
    Ok(verified)
}

const DEFAULT_QMDB_EXECUTION_MAX_SLOTS: u64 = 1_000_000;
const HARD_QMDB_EXECUTION_MAX_SLOTS: u64 = 4_000_000;
const DEFAULT_QMDB_EXECUTION_MAX_BYTES: u64 = 512 * 1024 * 1024;
const HARD_QMDB_EXECUTION_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

struct QmdbExecutionBootstrap {
    store: Arc<Gov5QmdbStateRootStore>,
    checkpoint: QmdbPortableVerification,
    base_block_number: u64,
    base_block_hash: B256,
    base_root: B256,
    /// The block a CP1 node was imported at; its base may be above that.
    cp1_pivot: Option<(u64, B256, B256)>,
    genesis_header: Header,
    execution_genesis: Genesis,
    execution_profile: &'static str,
}

fn portable_has_genesis_prefix(
    portable: &QmdbPortableSnapshot,
    snapshot: &n42_twig_core::qmdb_compat::QmdbSnapshot,
) -> bool {
    portable.slots.entries.len() >= snapshot.entries.len()
        && portable
            .slots
            .entries
            .iter()
            .zip(&snapshot.entries)
            .enumerate()
            .all(|(slot, (checkpoint_entry, base_entry))| {
                checkpoint_entry.slot == slot as u64
                    && checkpoint_entry.key == base_entry.key
                    && checkpoint_entry.value == base_entry.value
                    && checkpoint_entry.active == base_entry.active
            })
}

/// Materialize a bounded portable checkpoint only after streaming authentication. Full-archive
/// snapshots remain on the streaming verifier path; this function refuses them before allocating.
#[allow(clippy::too_many_arguments)]
fn load_qmdb_execution_checkpoint(
    path: &Path,
    chain_id: u64,
    genesis_hash: B256,
    expected_block: u64,
    expected_block_hash: B256,
    expected_root: B256,
    max_slots: u64,
    max_bytes: u64,
) -> eyre::Result<(QmdbPortableSnapshot, QmdbPortableVerification)> {
    if max_slots > HARD_QMDB_EXECUTION_MAX_SLOTS {
        return Err(eyre::eyre!(
            "N42_QMDB_EXECUTION_MAX_SLOTS exceeds hard limit {HARD_QMDB_EXECUTION_MAX_SLOTS}"
        ));
    }
    if max_bytes > HARD_QMDB_EXECUTION_MAX_BYTES {
        return Err(eyre::eyre!(
            "N42_QMDB_EXECUTION_MAX_BYTES exceeds hard limit {HARD_QMDB_EXECUTION_MAX_BYTES}"
        ));
    }
    let verified = verify_observer_qmdb_bootstrap(
        path,
        chain_id,
        genesis_hash,
        expected_block,
        expected_block_hash,
        expected_root,
    )?;
    if verified.next_slot > max_slots {
        return Err(eyre::eyre!(
            "QMDB execution checkpoint has {} slots; configured materialization limit is {max_slots}",
            verified.next_slot
        ));
    }
    let file_size = std::fs::metadata(path)
        .map_err(|error| eyre::eyre!("failed to stat QMDB checkpoint {}: {error}", path.display()))?
        .len();
    if file_size > max_bytes {
        return Err(eyre::eyre!(
            "QMDB execution checkpoint is {file_size} bytes; configured limit is {max_bytes}"
        ));
    }
    let encoded = std::fs::read(path).map_err(|error| {
        eyre::eyre!("failed to read QMDB checkpoint {}: {error}", path.display())
    })?;
    let portable = QmdbPortableSnapshot::decode(&encoded)
        .map_err(|error| eyre::eyre!("failed to decode QMDB checkpoint: {error}"))?;
    let expected_genesis: [u8; 32] = genesis_hash.into();
    portable
        .verify_and_build(chain_id, &expected_genesis)
        .map_err(|error| eyre::eyre!("failed to materialize QMDB checkpoint: {error}"))?;
    Ok((portable, verified))
}

/// Profile 1: block zero of the genesis file is the QMDB execution base. The
/// tree is the genesis alloc's (`n42_chainspec::profile1::qmdb_genesis_tree`),
/// whose root the Profile-1 genesis header already commits; no external
/// checkpoint or range is read.
fn load_profile1_execution_base(
    genesis: &Genesis,
    chain_id: u64,
    genesis_header: Header,
    genesis_hash: B256,
    branch_state_path: &Path,
    stored_chain: &Result<StoredChain, String>,
) -> eyre::Result<QmdbExecutionBootstrap> {
    // CP1: `n42-init-snapshot` started this node at a committed pivot.
    let data_dir = branch_state_path.parent().unwrap_or(Path::new("."));
    if let Some(anchor) = cp1_anchor::Cp1Anchor::read(data_dir)? {
        return load_profile1_cp1_base(
            genesis,
            chain_id,
            genesis_header,
            genesis_hash,
            branch_state_path,
            &anchor,
            stored_chain,
        );
    }
    let tree = gov5_qmdb_genesis_tree(genesis)
        .map_err(|error| eyre::eyre!("failed to build the Profile-1 QMDB genesis state: {error}"))?;
    let root = B256::from(tree.root());
    if root != genesis_header.state_root {
        return Err(eyre::eyre!(
            "the genesis alloc gives QMDB root {root}, the Profile-1 genesis header commits {}",
            genesis_header.state_root
        ));
    }
    let checkpoint = QmdbPortableVerification {
        chain_id,
        genesis_hash: genesis_hash.0,
        block_number: 0,
        block_hash: genesis_hash.0,
        root: root.0,
        next_slot: tree.next_slot(),
        live_count: tree.next_slot(),
    };
    let store = Gov5QmdbStateRootStore::persistent(
        genesis_hash,
        root,
        tree.snapshot(),
        DEFAULT_QMDB_REPLAY_DEPTH,
        branch_state_path.to_path_buf(),
    )
    .map_err(|error| eyre::eyre!("failed to initialize the Profile-1 QMDB store: {error}"))?;
    // A10/AM25: header N carries N−1's execution result; the registry of
    // results lives beside the QMDB state, genesis seeded with its own fields.
    let executed_fields_log = branch_state_path.with_file_name("executed_fields.log");
    let loaded = n42_consensus::install_executed_fields_log(
        &executed_fields_log,
        genesis_hash,
        &genesis_header,
    )
    .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    info!(target: "n42::profile1", %genesis_hash, %root, executed_fields_loaded = loaded, "QMDB execution base: the genesis alloc");
    Ok(QmdbExecutionBootstrap {
        store: Arc::new(store),
        checkpoint,
        base_block_number: 0,
        base_block_hash: genesis_hash,
        base_root: root,
        cp1_pivot: None,
        genesis_header,
        execution_genesis: genesis.clone(),
        execution_profile: "profile1",
    })
}

/// Profile 1 after a CP1 init (`cp1-anchor.json` in the data directory):
/// the QMDB execution base is the pivot P, whose tree `n42-init-snapshot`
/// verified against header(P+1).stateRoot under a Commit QC of the genesis
/// set and wrote as the base file. P's executed fields (carried by header
/// P+1) were filed by the same init and stay pinned in the log; without them
/// the first import of P+1 could not be checked, so their absence refuses
/// the start ([`cp1_anchor::install_cp1_executed_fields`]).
fn load_profile1_cp1_base(
    genesis: &Genesis,
    chain_id: u64,
    genesis_header: Header,
    genesis_hash: B256,
    branch_state_path: &Path,
    anchor: &cp1_anchor::Cp1Anchor,
    stored_chain: &Result<StoredChain, String>,
) -> eyre::Result<QmdbExecutionBootstrap> {
    // An unreadable marker is refused or healed further on; here it counts as none.
    let committed =
        persistence::load_committed_head(&branch_state_path.with_file_name("vote_log.bin"))
            .ok()
            .flatten()
            .map(|qc| qc.block_hash);
    let (store, start) = cp1_anchor::open_cp1_qmdb_store(
        anchor,
        chain_id,
        genesis_hash,
        branch_state_path,
        committed,
        &|base, committed| match stored_chain {
            Ok(chain) => chain.carries(base, committed),
            // Reth repairs its files after a crash only when it opens them. A block the
            // committed head descends from is on its chain all the same.
            Err(_) if committed => Ok(()),
            Err(error) => Err(format!("reth's files cannot be read yet: {error}")),
        },
    )
    .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    let base = start.base;
    info!(
        target: "n42::profile1",
        block = base.identity.block_number,
        hash = %base.hash,
        root = %base.root,
        from = if start.from_export { "an export" } else { "the imported snapshot" },
        blocks_above = start.above,
        blocks_to_the_limit = start.room,
        "QMDB base of this start"
    );
    for refused in &start.refused {
        info!(target: "n42::profile1", "QMDB export not taken as the base: {refused}");
    }
    if start.room as u64 <= 4 * DEFAULT_QMDB_REBASE_BLOCKS {
        warn!(
            target: "n42::profile1",
            blocks_to_the_limit = start.room,
            "the QMDB log is close to its limit above the base: this node stops taking blocks there unless a start finds an export it can take"
        );
    }
    // P's fields are pinned in the log (never evicted nor compacted away);
    // a log that lost them is repaired from header P+1, else the start is
    // refused (devlog-239).
    let loaded = cp1_anchor::install_cp1_executed_fields(
        anchor,
        genesis_hash,
        &genesis_header,
        &branch_state_path.with_file_name("executed_fields.log"),
        &branch_state_path.with_file_name(
            n42_consensus_service::native_header_store::NATIVE_HEADER_STORE_FILE,
        ),
    )?;
    let (live, next_slot, _) = store
        .tree_stats()
        .map_err(|error| eyre::eyre!("QMDB store: {error}"))?;
    info!(
        target: "n42::profile1",
        pivot = anchor.pivot_number,
        pivot_hash = %anchor.pivot_hash,
        root = %anchor.post_state_root,
        anchor_block = anchor.anchor_block_number,
        q = anchor.q,
        live,
        executed_fields_loaded = loaded,
        "QMDB execution: the CP1 pivot"
    );
    Ok(QmdbExecutionBootstrap {
        store: Arc::new(store),
        checkpoint: QmdbPortableVerification {
            chain_id,
            genesis_hash: genesis_hash.0,
            block_number: base.identity.block_number,
            block_hash: base.hash.0,
            root: base.root.0,
            next_slot,
            live_count: live as u64,
        },
        base_block_number: base.identity.block_number,
        base_block_hash: base.hash,
        base_root: base.root,
        cp1_pivot: Some((anchor.pivot_number, anchor.pivot_hash, anchor.post_state_root)),
        genesis_header,
        execution_genesis: genesis.clone(),
        execution_profile: "profile1-cp1",
    })
}

/// Establish block zero as the execution base by binding four independently checked views of it:
/// the configured alloc, Gov5's authenticated genesis header, the portable history prefix, and the
/// checkpoint's full QMDB commitment.
#[allow(clippy::too_many_arguments)]
fn load_gov5_genesis_execution_bootstrap(
    checkpoint_path: &Path,
    genesis_range_path: &Path,
    genesis: &Genesis,
    chain_id: u64,
    genesis_hash: B256,
    expected_block: u64,
    expected_block_hash: B256,
    expected_root: B256,
    max_slots: u64,
    max_bytes: u64,
    start_at_checkpoint: bool,
    branch_state_path: &Path,
    max_replay_depth: usize,
) -> eyre::Result<QmdbExecutionBootstrap> {
    let (portable, checkpoint) = load_qmdb_execution_checkpoint(
        checkpoint_path,
        chain_id,
        genesis_hash,
        expected_block,
        expected_block_hash,
        expected_root,
        max_slots,
        max_bytes,
    )?;
    let range_file = File::open(genesis_range_path).map_err(|error| {
        eyre::eyre!(
            "failed to open Gov5 genesis range {}: {error}",
            genesis_range_path.display()
        )
    })?;
    let range = decode_finalized_range_stream(BufReader::new(range_file), chain_id, genesis_hash)
        .map_err(|error| eyre::eyre!("failed to verify Gov5 genesis range: {error}"))?;
    let genesis_entry = range
        .entries()
        .first()
        .filter(|entry| entry.number() == 0 && entry.block_hash() == genesis_hash)
        .ok_or_else(|| {
            eyre::eyre!("Gov5 genesis range must start with the configured block zero")
        })?;
    if genesis_entry.parent_hash() != B256::ZERO
        || !genesis_entry.transactions().is_empty()
        || !genesis_entry.receipts().is_empty()
    {
        return Err(eyre::eyre!(
            "Gov5 block zero must have zero parent and empty body/receipts"
        ));
    }

    let header_genesis_tree = gov5_qmdb_genesis_tree(genesis)
        .map_err(|error| eyre::eyre!("failed to build Gov5 QMDB genesis state: {error}"))?;
    let header_genesis_root = B256::from(header_genesis_tree.root());
    if header_genesis_root != genesis_entry.state_root() {
        return Err(eyre::eyre!(
            "configured genesis alloc produces QMDB root {header_genesis_root}, but authenticated Gov5 block zero commits {}",
            genesis_entry.state_root()
        ));
    }
    let replay_execution_genesis = gov5_replay_execution_genesis(genesis);
    let replay_genesis_tree =
        gov5_qmdb_genesis_tree(&replay_execution_genesis).map_err(|error| {
            eyre::eyre!("failed to build Gov5 replay-v2 execution genesis state: {error}")
        })?;
    let native_snapshot = header_genesis_tree.snapshot();
    let replay_snapshot = replay_genesis_tree.snapshot();
    // replay-v2 appends its execution overlay after sealing block zero, so both profiles share
    // the native prefix. Test the longer replay prefix first; otherwise a replay checkpoint would
    // be misclassified as native. The portable log is authenticated and positional, making this
    // profile selection deterministic rather than a caller-controlled bypass.
    let (execution_genesis, genesis_tree, execution_profile) = if portable_has_genesis_prefix(
        &portable,
        &replay_snapshot,
    ) {
        (replay_execution_genesis, replay_genesis_tree, "replay-v2")
    } else if portable_has_genesis_prefix(&portable, &native_snapshot) {
        (genesis.clone(), header_genesis_tree, "native")
    } else {
        return Err(eyre::eyre!(
            "QMDB checkpoint matches neither the native nor replay-v2 authenticated genesis prefix"
        ));
    };
    let base_root = B256::from(genesis_tree.root());
    let base_snapshot = genesis_tree.snapshot();
    let (store_base_number, store_base_hash, store_base_root, store_base_snapshot) =
        if start_at_checkpoint {
            let checkpoint_tree = portable
                .verify_and_build(chain_id, &genesis_hash.into())
                .map_err(|error| eyre::eyre!("failed to rebuild QMDB checkpoint base: {error}"))?;
            (
                checkpoint.block_number,
                B256::from(checkpoint.block_hash),
                B256::from(checkpoint.root),
                checkpoint_tree.snapshot(),
            )
        } else {
            (0, genesis_hash, base_root, base_snapshot)
        };
    let store = Gov5QmdbStateRootStore::persistent(
        store_base_hash,
        store_base_root,
        store_base_snapshot,
        max_replay_depth,
        branch_state_path.to_path_buf(),
    )
    .map_err(|error| eyre::eyre!("failed to initialize QMDB genesis store: {error}"))?;
    Ok(QmdbExecutionBootstrap {
        store: Arc::new(store),
        checkpoint,
        base_block_number: store_base_number,
        base_block_hash: store_base_hash,
        base_root: store_base_root,
        cp1_pivot: None,
        genesis_header: genesis_entry.header().clone(),
        execution_genesis,
        execution_profile,
    })
}

/// Establish a gov5 applied head as the execution base from a leaf-form (v2)
/// QMDB export — the only snapshot a fleet node that reclaims dead entry rows
/// can write (chain 94: 63 M slots, 6 M live). The split commitment is
/// rebuilt (every twig's leaves folded against its frozen leaf root, every
/// live entry against its leaf, the upper root against the header), bound to
/// the chain (chain id, genesis, the genesis allocation's leaf prefix in twig
/// zero) and, when the caller names one, to an expected (block, hash, root).
/// Once verified the tree is written back next to the branch checkpoint in
/// its hollow form (sealed twigs as leaf root plus bits, ~ 700 MB for chain
/// 94), and later starts read that file instead of the export.
#[allow(clippy::too_many_arguments)]
fn load_gov5_leaf_form_execution_bootstrap(
    leaf_form_path: Option<&Path>,
    genesis_range_path: &Path,
    genesis: &Genesis,
    chain_id: u64,
    genesis_hash: B256,
    expected: Option<(u64, B256, B256)>,
    branch_state_path: &Path,
    max_replay_depth: usize,
) -> eyre::Result<QmdbExecutionBootstrap> {
    use n42_node::qmdb_state_root::{QmdbBaseIdentity, base_file_path};
    use n42_twig_core::hash_leaf;

    let header_genesis_tree = gov5_qmdb_genesis_tree(genesis)
        .map_err(|error| eyre::eyre!("failed to build Gov5 QMDB genesis state: {error}"))?;
    let replay_execution_genesis = gov5_replay_execution_genesis(genesis);
    let replay_genesis_tree =
        gov5_qmdb_genesis_tree(&replay_execution_genesis).map_err(|error| {
            eyre::eyre!("failed to build Gov5 replay-v2 execution genesis state: {error}")
        })?;
    let prefix_count = header_genesis_tree
        .snapshot()
        .entries
        .len()
        .max(replay_genesis_tree.snapshot().entries.len());

    let base_file = base_file_path(branch_state_path);
    let (source, from_base_file) = if base_file.is_file() {
        (base_file.clone(), true)
    } else {
        let path = leaf_form_path.ok_or_else(|| {
            eyre::eyre!(
                "no QMDB base file at {} and N42_GOV5_QMDB_LEAF_FORM is not set",
                base_file.display()
            )
        })?;
        (path.to_path_buf(), false)
    };
    let started = std::time::Instant::now();
    let (tree, header) = Gov5QmdbStateRootStore::read_base_file_with_prefix(&source, prefix_count)
        .map_err(|error| {
            eyre::eyre!(
                "failed to load QMDB leaf form {}: {error}",
                source.display()
            )
        })?;
    if header.chain_id != chain_id || B256::from(header.genesis_hash) != genesis_hash {
        return Err(eyre::eyre!(
            "QMDB leaf form {} belongs to chain {} / genesis {}, not chain {chain_id} / {genesis_hash}",
            source.display(),
            header.chain_id,
            B256::from(header.genesis_hash)
        ));
    }
    let base_block_hash = B256::from(header.block_hash);
    let base_root = B256::from(header.root);
    if let Some((block, hash, root)) = expected
        && (header.block_number != block || base_block_hash != hash || base_root != root)
    {
        return Err(eyre::eyre!(
            "QMDB leaf form {} is block {} ({base_block_hash}, root {base_root}); expected block {block} ({hash}, root {root})",
            source.display(),
            header.block_number
        ));
    }

    let range_file = File::open(genesis_range_path).map_err(|error| {
        eyre::eyre!(
            "failed to open Gov5 genesis range {}: {error}",
            genesis_range_path.display()
        )
    })?;
    let range = decode_finalized_range_stream(BufReader::new(range_file), chain_id, genesis_hash)
        .map_err(|error| eyre::eyre!("failed to verify Gov5 genesis range: {error}"))?;
    let genesis_entry = range
        .entries()
        .first()
        .filter(|entry| entry.number() == 0 && entry.block_hash() == genesis_hash)
        .ok_or_else(|| {
            eyre::eyre!("Gov5 genesis range must start with the configured block zero")
        })?;
    let header_genesis_root = B256::from(header_genesis_tree.root());
    if header_genesis_root != genesis_entry.state_root() {
        return Err(eyre::eyre!(
            "configured genesis alloc produces QMDB root {header_genesis_root}, but authenticated Gov5 block zero commits {}",
            genesis_entry.state_root()
        ));
    }
    // The leaf hashes of twig zero are frozen forever, so the first slots of
    // the export identify the allocation the chain was seeded from, exactly
    // as the positional prefix did for the v1 snapshot. A base file written
    // by this node carries no twig-zero leaves; the check ran when the export
    // it came from was verified.
    let prefix_matches = |snapshot: &n42_twig_core::qmdb_compat::QmdbSnapshot| -> bool {
        header.genesis_prefix_leaves.len() >= snapshot.entries.len()
            && snapshot
                .entries
                .iter()
                .zip(&header.genesis_prefix_leaves)
                .all(|(entry, leaf)| hash_leaf(&entry.key, &entry.value) == *leaf)
    };
    let (execution_genesis, execution_profile) = if header.genesis_prefix_leaves.is_empty() {
        if !from_base_file {
            return Err(eyre::eyre!(
                "QMDB leaf form {} carries no twig-zero leaves; the genesis prefix cannot be checked",
                source.display()
            ));
        }
        // The profile was resolved when the export was verified; the fleet
        // profile is recorded by the persisted execution genesis.
        let profile =
            std::env::var("N42_GOV5_QMDB_EXECUTION_PROFILE").unwrap_or_else(|_| "native".into());
        match profile.as_str() {
            "replay-v2" => (replay_execution_genesis, "replay-v2"),
            _ => (genesis.clone(), "native"),
        }
    } else if prefix_matches(&replay_genesis_tree.snapshot()) {
        (replay_execution_genesis, "replay-v2")
    } else if prefix_matches(&header_genesis_tree.snapshot()) {
        (genesis.clone(), "native")
    } else {
        return Err(eyre::eyre!(
            "QMDB leaf form matches neither the native nor replay-v2 authenticated genesis prefix"
        ));
    };
    let store = Gov5QmdbStateRootStore::persistent_from_leaf_tree(
        base_block_hash,
        base_root,
        tree,
        max_replay_depth,
        branch_state_path.to_path_buf(),
    )
    .map_err(|error| eyre::eyre!("failed to initialize QMDB leaf-form store: {error}"))?
    .with_identity(QmdbBaseIdentity {
        chain_id,
        genesis_hash,
        block_number: header.block_number,
    });
    let (live, next_slot, twigs) = store
        .tree_stats()
        .map_err(|error| eyre::eyre!("QMDB store: {error}"))?;
    info!(
        target: "n42::cli",
        source = %source.display(),
        from_base_file,
        block = header.block_number,
        %base_block_hash,
        %base_root,
        live,
        next_slot,
        twigs,
        execution_profile,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "QMDB split commitment rebuilt from the leaf form and verified against its root"
    );
    if !from_base_file {
        let written = std::time::Instant::now();
        match store.write_base_file() {
            Ok(Some((at, number))) => info!(
                target: "n42::cli",
                path = %base_file.display(),
                block = number,
                %at,
                elapsed_ms = written.elapsed().as_millis() as u64,
                "QMDB base file written; later starts read it instead of the export"
            ),
            Ok(None) => {}
            Err(error) => {
                warn!(target: "n42::cli", %error, "QMDB base file could not be written; the export stays required")
            }
        }
    }
    Ok(QmdbExecutionBootstrap {
        store: Arc::new(store),
        checkpoint: QmdbPortableVerification {
            chain_id,
            genesis_hash: genesis_hash.0,
            block_number: header.block_number,
            block_hash: header.block_hash,
            root: header.root,
            next_slot: header.next_slot,
            live_count: header.live,
        },
        base_block_number: header.block_number,
        base_block_hash,
        base_root,
        cp1_pivot: None,
        genesis_header: genesis_entry.header().clone(),
        execution_genesis,
        execution_profile,
    })
}

fn required_observer_env<T>(name: &str) -> eyre::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let value = std::env::var(name)
        .map_err(|_| eyre::eyre!("{name} is required when N42_QMDB_BOOTSTRAP is set"))?;
    value
        .parse::<T>()
        .map_err(|error| eyre::eyre!("invalid {name}: {error}"))
}

fn ensure_finalized_range_matches_qmdb(
    range: &FinalizedRangeVerification,
    checkpoint: &QmdbPortableVerification,
) -> eyre::Result<()> {
    if range.to_block != checkpoint.block_number
        || range.last_block_hash != B256::from(checkpoint.block_hash)
        || range.last_state_root != B256::from(checkpoint.root)
    {
        return Err(eyre::eyre!(
            "finalized range head does not match QMDB bootstrap checkpoint"
        ));
    }
    Ok(())
}

fn historical_replay_fcu_interval() -> usize {
    // Four matches Reth's default maximum downloaded-block execution batch.
    // Keep an explicit upper bound so an operator cannot accidentally turn a
    // sequential canonical replay into an unbounded in-memory side chain.
    env_parse::<usize>("N42_GOV5_REPLAY_FCU_INTERVAL")
        .unwrap_or(4)
        .clamp(1, 16)
}

fn historical_replay_checkpoint_due(position: usize, total: usize, interval: usize) -> bool {
    debug_assert!(position > 0 && position <= total && interval > 0);
    position.is_multiple_of(interval) || position == total
}

async fn import_authenticated_replay_plan(
    execution: &dyn n42_node::el::ExecutionLayer,
    plan: &ReplayExecutionPlan,
    fcu_tags: Option<&n42_consensus_service::fcu_tags::ForkchoiceTags>,
) -> eyre::Result<B256> {
    let verification = plan.verification();
    let replay_started = std::time::Instant::now();
    let fcu_interval = historical_replay_fcu_interval();
    let payload_count = plan.payloads().len();
    let mut finalized_batches = 0u64;
    let mut imported_head = verification.first_parent_hash;
    for (index, payload) in plan.payloads().iter().enumerate() {
        let block_number = payload.block_number();
        let block_hash = payload.block_hash();
        if payload.parent_hash() != imported_head {
            return Err(eyre::eyre!(
                "authenticated replay plan broke parent linkage at block {block_number}"
            ));
        }
        let status = execution
            .new_payload_for(ExecutionPath::HISTORICAL_SEQUENTIAL, payload.clone())
            .await
            .map_err(|error| {
                eyre::eyre!(
                    "new_payload failed for replay block {block_number}/{block_hash}: {error}"
                )
            })?;
        if !matches!(status.status, PayloadStatusEnum::Valid)
            || status.latest_valid_hash != Some(block_hash)
        {
            return Err(eyre::eyre!(
                "replay block {block_number}/{block_hash} was not deterministically Valid: status={:?} latest_valid_hash={:?}",
                status.status,
                status.latest_valid_hash
            ));
        }
        imported_head = block_hash;

        // Historical canonical replay is ordered, but it does not need one
        // Engine FCU per block. Stage a small, bounded chain in the engine tree
        // and publish it in deterministic checkpoints. This is intentionally
        // separate from the fully parallel, read-only `../pevm` replay path and
        // from live consensus finalization. The final partial batch is always
        // published, limiting restart rework to at most `fcu_interval - 1`.
        let batch_end = historical_replay_checkpoint_due(index + 1, payload_count, fcu_interval);
        if batch_end {
            let forkchoice = execution
                .fork_choice_updated_for(
                    ExecutionPath::HISTORICAL_SEQUENTIAL,
                    n42_consensus_service::fcu_tags::forkchoice_state(
                        fcu_tags,
                        block_hash,
                        block_hash,
                    ),
                )
                .await
                .map_err(|error| {
                    eyre::eyre!(
                        "fork_choice_updated failed for replay checkpoint {block_number}/{block_hash}: {error}"
                    )
                })?;
            if !matches!(forkchoice.payload_status.status, PayloadStatusEnum::Valid)
                || forkchoice.payload_status.latest_valid_hash != Some(block_hash)
            {
                return Err(eyre::eyre!(
                    "replay forkchoice did not finalize checkpoint {block_number}/{block_hash}: status={:?} latest_valid_hash={:?}",
                    forkchoice.payload_status.status,
                    forkchoice.payload_status.latest_valid_hash
                ));
            }
            finalized_batches += 1;
            info!(
                target: "n42::cli",
                block = block_number,
                %block_hash,
                fcu_interval,
                "finalized authenticated gov5 sequential replay checkpoint"
            );
        }
    }
    if imported_head != verification.last_block_hash {
        return Err(eyre::eyre!(
            "replay import ended at {imported_head}, expected {}",
            verification.last_block_hash
        ));
    }
    let elapsed = replay_started.elapsed();
    metrics::histogram!(
        "n42_evm_path_duration_ms",
        "path" => ExecutionPath::HISTORICAL_SEQUENTIAL.label(),
        "phase" => "complete_replay",
    )
    .record(elapsed.as_secs_f64() * 1_000.0);
    metrics::counter!("n42_historical_sequential_replay_blocks_total")
        .increment(payload_count as u64);
    metrics::counter!("n42_historical_sequential_replay_fcu_batches_total")
        .increment(finalized_batches);
    info!(
        target: "n42::cli",
        blocks = payload_count,
        finalized_batches,
        fcu_interval,
        elapsed_ms = elapsed.as_millis() as u64,
        blocks_per_second = payload_count as f64 / elapsed.as_secs_f64().max(f64::EPSILON),
        "authenticated gov5 sequential historical replay completed"
    );
    Ok(imported_head)
}

fn override_timeout_from_env(name: &str, target: &mut u64) {
    if let Some(ms) = env_parse::<u64>(name) {
        info!(target: "n42::cli", env = name, value = ms, "overriding timeout from env");
        *target = ms;
    } else if std::env::var(name).is_ok() {
        warn!(target: "n42::cli", env = name, "env var is not a valid u64, ignoring");
    }
}

/// The peer ids named in `N42_TRUSTED_PEERS` (entries with `/p2p/<id>`).
fn trusted_peer_ids() -> Vec<libp2p::PeerId> {
    std::env::var("N42_TRUSTED_PEERS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|entry| entry.trim().parse::<libp2p::Multiaddr>().ok())
        .filter_map(|addr| {
            addr.iter().find_map(|proto| match proto {
                libp2p::multiaddr::Protocol::P2p(peer_id) => Some(peer_id),
                _ => None,
            })
        })
        .collect()
}

/// Connects to trusted peers specified in the `N42_TRUSTED_PEERS` environment variable.
///
/// The variable should contain a comma-separated list of libp2p multiaddrs.
/// Each peer is dialed and registered for automatic reconnection + Kademlia.
fn connect_trusted_peers(net_handle: &n42_network::NetworkHandle) {
    let trusted_peers_str = std::env::var("N42_TRUSTED_PEERS").unwrap_or_default();
    for peer_addr_str in trusted_peers_str
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match peer_addr_str.parse::<libp2p::Multiaddr>() {
            Ok(addr) => {
                let maybe_peer_id = addr.iter().find_map(|proto| match proto {
                    libp2p::multiaddr::Protocol::P2p(peer_id) => Some(peer_id),
                    _ => None,
                });

                if let Err(e) = net_handle.dial(addr.clone()) {
                    warn!(target: "n42::cli", error = %e, %addr, "failed to dial trusted peer");
                } else {
                    info!(target: "n42::cli", %addr, "dialing trusted peer");
                }

                if let Some(peer_id) = maybe_peer_id {
                    if let Err(e) = net_handle.register_peer(peer_id, vec![addr.clone()], true) {
                        warn!(target: "n42::cli", error = %e, "failed to register trusted peer for reconnection");
                    }
                    if let Err(e) = net_handle.add_kademlia_peer(peer_id, vec![addr]) {
                        warn!(target: "n42::cli", error = %e, "failed to add trusted peer to kademlia");
                    }
                } else {
                    warn!(
                        target: "n42::cli",
                        addr = peer_addr_str,
                        "trusted peer multiaddr is missing /p2p/<peer_id>; dialing once but skipping reconnection and kademlia registration"
                    );
                }
            }
            Err(e) => {
                warn!(target: "n42::cli", error = %e, addr = peer_addr_str, "invalid trusted peer multiaddr");
            }
        }
    }
}

/// Opens the TCP/Noise/Yamux listener used by gov5. TCP and QUIC may safely
/// share the same numeric port; deployments can override it when their legacy
/// gov5 topology already reserves a separate TCP port.
/// AM6 entry form: `N42_FOLLOWER_MODE=1` runs this node as a Profile-1
/// follower, a verifying non-validator. Only a Profile-1 genesis has it; it
/// excludes the observer, and a follower holds no validator key.
fn resolve_follower_mode(
    requested: bool,
    profile1: bool,
    observer: bool,
    validator_key_configured: bool,
) -> eyre::Result<bool> {
    if !requested {
        return Ok(false);
    }
    if !profile1 {
        return Err(eyre::eyre!("N42_FOLLOWER_MODE is a Profile-1 entry form (AM6); this genesis declares no profile"));
    }
    if observer {
        return Err(eyre::eyre!("N42_FOLLOWER_MODE and N42_OBSERVER_MODE are mutually exclusive"));
    }
    if validator_key_configured {
        return Err(eyre::eyre!(
            "a Profile-1 follower holds no validator key: unset N42_VALIDATOR_KEY and N42_KEYSTORE_PATH"
        ));
    }
    Ok(true)
}

/// A node with no validator key falls back to a random BLS key, which is in
/// no validator set. On Profile 1 that silently turns a mis-configured
/// validator into a non-voting node and shrinks the live quorum margin, so
/// only the keyless roles (follower, observer) may start without a key there.
fn ensure_random_key_allowed(profile1: bool, observer: bool) -> eyre::Result<()> {
    if profile1 && !observer {
        return Err(eyre::eyre!(
            "no validator key configured on a Profile-1 genesis: set N42_VALIDATOR_KEY=@<file> or \
             N42_KEYSTORE_PATH (with N42_KEYSTORE_PASSWORD), or N42_FOLLOWER_MODE=1 for a non-voting node"
        ));
    }
    Ok(())
}

/// An observer is no H2-v4 participant. Every Profile-1 node is one, so there is
/// no observer on Profile 1: its keyless node is the follower.
fn ensure_observer_takes_no_part(observer: bool, participant: bool) -> eyre::Result<()> {
    if observer && participant {
        return Err(eyre::eyre!(
            "N42_OBSERVER_MODE and N42_GOV5_H2_PARTICIPANT are mutually exclusive"
        ));
    }
    Ok(())
}

/// Profile 1 (agreed with n42-rs): a validator on a multi-validator
/// Profile-1 genesis without any `p2p_peer_id` binding trusts BLS-signed
/// H2-v4 messages instead of transport ids, as the follower does. Mixed
/// geneses list validators as `{address, blsKey}` only, and gov5/n42-rs do
/// not send n42-26's authentication frame. `N42_ALLOW_DETERMINISTIC_P2P=1`
/// keeps the n42-26-only deterministic identities; other chains are
/// unchanged.
fn profile1_unbound_validator(
    profile1: bool,
    observer_or_follower: bool,
    validator_count: usize,
    no_bindings: bool,
    deterministic_opt_in: bool,
) -> bool {
    profile1 && !observer_or_follower && validator_count > 1 && no_bindings && !deterministic_opt_in
}

fn listen_gov5_tcp(net_service: &mut NetworkService, default_port: u16) -> eyre::Result<()> {
    let tcp_port = env_parse("N42_GOV5_TCP_PORT").unwrap_or(default_port);
    let listen_ip = n42_listen_ip()?;
    let listen_addr: libp2p::Multiaddr = format!("/ip4/{listen_ip}/tcp/{tcp_port}")
        .parse()
        .map_err(|error| eyre::eyre!("failed to parse Gov5 TCP listen address: {error}"))?;
    if let Err(error) = net_service.listen_on(listen_addr.clone()) {
        warn!(
            target: "n42::cli",
            %error,
            %listen_addr,
            "failed to listen on Gov5 TCP P2P address"
        );
    } else {
        info!(
            target: "n42::cli",
            %listen_addr,
            "Gov5 TCP/Noise/Yamux P2P listening"
        );
    }
    Ok(())
}

/// Profile 1 only: `N42_STARHUB_PORT=0` switches the mobile hub off. On the
/// other product lines port 0 keeps its old meaning (an OS-chosen port).
/// AM50 item 7 as code (PR #170 second review, item 4): on Profile 1
/// (fixed membership, H2-v4) every restored lock and committed QC can be
/// checked, so a restart that marked one unverified means the node runs
/// under rules Profile 1 does not have: the start is refused.
fn refuse_profile1_unverified_restart(
    profile1_node: bool,
    restart: &n42_consensus::RestartView,
    record_marked: bool,
) -> eyre::Result<()> {
    if !profile1_node {
        return Ok(());
    }
    // n42-52's format ruling, condition 1: Profile 1 ignores the lock
    // extension's fields, but a record that marks its lock unverified at
    // restore refuses the start.
    if record_marked {
        return Err(eyre::eyre!(
            "refusing to start: profile 1: AM50: the durable lock record (locked_qc.bin) marks its lock unverified at restore; Profile 1 never marks a lock, so the record is not this chain's or is damaged"
        ));
    }
    if restart.unverified_lock.is_some() || restart.unverified_committed.is_some() {
        return Err(eyre::eyre!(
            "refusing to start: profile 1: AM50 item 7: a restored QC could not be checked (unverified lock {:?}, unverified committed QC {:?}); Profile 1 has fixed membership and H2-v4 signing, so every restored QC must be checkable",
            restart.unverified_lock,
            restart.unverified_committed
        ));
    }
    Ok(())
}

/// Whether the connection allowlist runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllowlistGate {
    /// No list configured.
    Off,
    /// A list on a node that is not a Profile-1 validator (WARN).
    Ignored,
    /// The list runs.
    On,
}

/// A list on a Profile-1 validator runs; it requires `N42_P2P_KEY` (peers
/// pin this node's peer id; a random identity would be refused by every
/// list after each restart). A Profile-1 validator without a list does not
/// start: any peer that reaches its port could fill its consensus lane. A
/// test network says so with `N42_PEER_ALLOWLIST_OFF=1`.
fn allowlist_gate(
    profile1_validator: bool,
    list_empty: bool,
    p2p_key_set: bool,
    switched_off: bool,
) -> eyre::Result<AllowlistGate> {
    match (profile1_validator, list_empty) {
        (true, false) if switched_off => Err(eyre::eyre!(
            "N42_PEER_ALLOWLIST_OFF is set together with a peer allowlist: remove one of them"
        )),
        (true, true) if !switched_off => Err(eyre::eyre!(
            "a Profile-1 validator needs the peer allowlist: set N42_PEER_ALLOWLIST_MEMBERS (every validator as <index>=<peer id>); only a test network may start without it, with N42_PEER_ALLOWLIST_OFF=1"
        )),
        (_, true) => Ok(AllowlistGate::Off),
        (false, false) => Ok(AllowlistGate::Ignored),
        (true, false) if !p2p_key_set => Err(eyre::eyre!(
            "peer allowlist configured without N42_P2P_KEY: the peer id would change at every start"
        )),
        (true, false) => Ok(AllowlistGate::On),
    }
}

/// Second review point 1: behind the allowlist, the mobile StarHub (a
/// second, unfiltered endpoint) starts only when `N42_STARHUB_PORT` is set
/// explicitly.
fn starhub_off_behind_allowlist(allowlist_on: bool, port_set: bool) -> bool {
    allowlist_on && !port_set
}

fn starhub_disabled(profile1_node: bool, starhub_port: u16) -> bool {
    profile1_node && starhub_port == 0
}

/// The mobile hub port from `N42_STARHUB_PORT` (`raw`); 9443 when unset.
/// On Profile 1 a value that is not a port stops the start: an operator who
/// wrote `off` must not get a listener on the default port. The other
/// product lines keep falling back to the default.
fn starhub_port(profile1_node: bool, raw: Option<&std::ffi::OsStr>) -> eyre::Result<u16> {
    const DEFAULT: u16 = 9443;
    let Some(raw) = raw else {
        return Ok(DEFAULT);
    };
    let port = raw
        .to_str()
        .ok_or_else(|| "not Unicode".to_owned())
        .and_then(|text| text.parse::<u16>().map_err(|error| error.to_string()));
    match port {
        Ok(port) => Ok(port),
        Err(error) if profile1_node => Err(eyre::eyre!(
            "N42_STARHUB_PORT={raw:?} is not a port ({error}); use 0 to switch the mobile hub off"
        )),
        Err(_) => Ok(DEFAULT),
    }
}

fn n42_listen_ip() -> eyre::Result<std::net::Ipv4Addr> {
    std::env::var("N42_LISTEN_IP")
        .unwrap_or_else(|_| "0.0.0.0".into())
        .parse()
        .map_err(|error| eyre::eyre!("invalid N42_LISTEN_IP: {error}"))
}

/// AM5: a Profile-1 chain runs its genesis validator set in every epoch, and
/// both header gates check every block against that set. An
/// `epoch_schedule.json` would stage another set at an epoch boundary
/// directly in the epoch manager (past the engine's refusal of staged
/// changes), and this node would then refuse its own chain's blocks; the
/// node does not start with one.
fn refuse_profile1_epoch_schedule(
    profile1_node: bool,
    epoch_schedule_path: &std::path::Path,
) -> eyre::Result<()> {
    if profile1_node && epoch_schedule_path.exists() {
        return Err(eyre::eyre!(
            "refusing to start: {} stages validator sets by epoch, and a Profile-1 chain runs its genesis set in every epoch (AM5); remove the file",
            epoch_schedule_path.display()
        ));
    }
    Ok(())
}

/// AM5: a Profile-1 node restores nothing from a consensus snapshot that
/// names another validator set than the genesis set, as its current set or
/// as a staged transition ([`persistence::profile1_snapshot_names_genesis_set`]
/// says what is compared). The snapshot's current set would otherwise
/// become the verify set of every view, and a staged one would replace it
/// at the next epoch boundary, past the engine's refusals. A node the chain
/// itself wrote the snapshot of always passes: it only ever stores the
/// genesis set and stages nothing.
fn refuse_profile1_foreign_snapshot_set(
    profile1_node: bool,
    genesis_set: &ValidatorSet,
    snapshot: Option<&persistence::ConsensusSnapshot>,
    state_file: &std::path::Path,
) -> eyre::Result<()> {
    let (true, Some(snapshot)) = (profile1_node, snapshot) else {
        return Ok(());
    };
    persistence::profile1_snapshot_names_genesis_set(
        &genesis_set.validator_infos(),
        genesis_set.fault_tolerance(),
        snapshot,
    )
    .map_err(|reason| {
        eyre::eyre!(
            "refusing to start: {} does not belong to this chain: {reason}; a Profile-1 chain runs its genesis set in every epoch (AM5). If the file is not this node's, start with this node's own, latest data directory. Never put an older copy of a consensus file or directory back",
            state_file.display()
        )
    })
}

/// [`build_epoch_manager_for`] with the membership of a Profile-1 chain
/// declared fixed (AM5, AM40: every epoch's set is the genesis set).
fn build_epoch_manager(
    initial_validator_set: &ValidatorSet,
    initial_validator_infos: &[ValidatorInfo],
    epoch_length: u64,
    max_historical_epochs: usize,
    recovery_epoch_schedule: Option<&EpochSchedule>,
    recovered_view: Option<u64>,
    snapshot_current_epoch: Option<&(u64, Vec<ValidatorInfo>, u32)>,
) -> eyre::Result<EpochManager> {
    let mut manager = build_epoch_manager_for(
        initial_validator_set,
        initial_validator_infos,
        epoch_length,
        max_historical_epochs,
        recovery_epoch_schedule,
        recovered_view,
        snapshot_current_epoch,
    )?;
    manager.set_fixed_membership(n42_chainspec::profile1::profile1_config().is_some());
    Ok(manager)
}

fn build_epoch_manager_for(
    initial_validator_set: &ValidatorSet,
    initial_validator_infos: &[ValidatorInfo],
    epoch_length: u64,
    max_historical_epochs: usize,
    recovery_epoch_schedule: Option<&EpochSchedule>,
    recovered_view: Option<u64>,
    snapshot_current_epoch: Option<&(u64, Vec<ValidatorInfo>, u32)>,
) -> eyre::Result<EpochManager> {
    if epoch_length == 0 {
        return Ok(EpochManager::new(initial_validator_set.clone()));
    }

    let current_epoch = recovered_view
        .map(|view| view.saturating_sub(1) / epoch_length)
        .unwrap_or(0);

    // If the snapshot recorded the live validator set, use it directly. This
    // ensures that a dynamic `proposeAddValidator` survives restart even when
    // `epoch_schedule.json` has not been updated. Older snapshots may have kept
    // `snap_epoch` at 0 across unchanged boundaries while `current_view` already
    // belongs to a later mathematical epoch; migrate the epoch number but never
    // discard the snapshot's authoritative active membership.
    if let Some((snap_epoch, snap_validators, snap_ft)) = snapshot_current_epoch
        && !snap_validators.is_empty()
    {
        let vs = ValidatorSet::try_new(snap_validators, *snap_ft)
            .map_err(|e| eyre::eyre!("snapshot current_epoch_validators invalid: {e}"))?;
        if *snap_epoch != current_epoch {
            tracing::warn!(
                snapshot_epoch = snap_epoch,
                recovered_view_epoch = current_epoch,
                "migrating legacy snapshot epoch number while preserving its validator set"
            );
        }
        tracing::info!(
            epoch = current_epoch,
            validators = snap_validators.len(),
            "restored current epoch validator set from snapshot"
        );
        return Ok(EpochManager::from_epoch_with_history(
            vs,
            epoch_length,
            current_epoch,
            max_historical_epochs,
        ));
    }

    if let Some(schedule) = recovery_epoch_schedule {
        let recovery_window = schedule.recovery_window(
            initial_validator_infos,
            initial_validator_set.fault_tolerance(),
            current_epoch,
            3,
        );
        EpochManager::from_schedule_with_history(
            epoch_length,
            &recovery_window,
            max_historical_epochs,
        )
        .map_err(|e| eyre::eyre!("failed to reconstruct epoch manager from schedule: {e}"))
    } else if current_epoch > 0 {
        Ok(EpochManager::from_epoch_with_history(
            initial_validator_set.clone(),
            epoch_length,
            current_epoch,
            max_historical_epochs,
        ))
    } else {
        Ok(EpochManager::with_epoch_length_and_history(
            initial_validator_set.clone(),
            epoch_length,
            max_historical_epochs,
        ))
    }
}

fn build_validator_set_resolver(
    initial_validator_infos: Vec<ValidatorInfo>,
    initial_fault_tolerance: u32,
    epoch_length: u64,
    epoch_schedule: Option<EpochSchedule>,
) -> ValidatorSetResolver {
    Arc::new(move |view: u64| {
        // `checked_div` returns None when epoch_length == 0 (epochs disabled).
        let epoch_opt = view.saturating_sub(1).checked_div(epoch_length);
        let (validators, fault_tolerance) = if let Some(epoch) = epoch_opt {
            epoch_schedule
                .as_ref()
                .map(|schedule| {
                    schedule.active_config_for_epoch(
                        epoch,
                        initial_validator_infos.as_slice(),
                        initial_fault_tolerance,
                    )
                })
                .unwrap_or((initial_validator_infos.as_slice(), initial_fault_tolerance))
        } else {
            (initial_validator_infos.as_slice(), initial_fault_tolerance)
        };

        ValidatorSet::try_new(validators, fault_tolerance)
            .ok()
            .map(Arc::new)
    })
}

fn derive_ed25519_keypair(index: u32) -> eyre::Result<libp2p::identity::Keypair> {
    static WARN_DETERMINISTIC_P2P_IDENTITY: Once = Once::new();
    WARN_DETERMINISTIC_P2P_IDENTITY.call_once(|| {
        warn!(
            target: "n42::cli",
            "validator libp2p identities are still deterministically derived from public validator indices; this is not sufficient for production-grade peer authentication"
        );
    });
    deterministic_validator_keypair(index)
}

/// Resolves a hex secret from `variable`: inline hex, or `@<path>` naming a
/// private file (mode 0600 or 0400, owned by the node's uid). Inline hex
/// leaves the secret in the process environment, so it logs a WARN.
fn read_secret_hex(variable: &str, configured: &str) -> eyre::Result<String> {
    let (value, from_file) =
        secret_file::resolve_secret(variable, configured).map_err(|error| eyre::eyre!(error))?;
    if !from_file {
        warn!(
            target: "n42::cli",
            "{variable} holds the key inline in the environment; use an @file reference (mode 0600) outside tests"
        );
    }
    let value = value.trim();
    if value.is_empty() {
        return Err(eyre::eyre!("{variable} is empty"));
    }
    Ok(value.to_owned())
}

fn load_explicit_p2p_keypair(
    expected_peer_id: Option<libp2p::PeerId>,
) -> eyre::Result<Option<libp2p::identity::Keypair>> {
    let Ok(configured_key) = std::env::var("N42_P2P_KEY") else {
        return Ok(None);
    };
    let hex_key = read_secret_hex("N42_P2P_KEY", &configured_key)?;

    let bytes = hex::decode(&hex_key)
        .map_err(|error| eyre::eyre!("N42_P2P_KEY must be valid hex: {error}"))?;
    let key_bytes: [u8; 32] = bytes.try_into().map_err(|value: Vec<u8>| {
        eyre::eyre!("N42_P2P_KEY must be exactly 32 bytes, got {}", value.len())
    })?;

    let mut ed25519_bytes = key_bytes;
    let ed25519 =
        libp2p::identity::ed25519::SecretKey::try_from_bytes(&mut ed25519_bytes).map(|secret| {
            libp2p::identity::Keypair::from(libp2p::identity::ed25519::Keypair::from(secret))
        });
    if let Ok(keypair) = ed25519
        && expected_peer_id.is_none_or(|expected| keypair.public().to_peer_id() == expected)
    {
        return Ok(Some(keypair));
    }

    // Gov5 validator identities use the historical secp256k1 libp2p key
    // format (16U... PeerIds). Supporting the same 32-byte secret is required
    // for an in-place client replacement without changing the authenticated
    // validator-to-PeerId binding.
    let mut secp256k1_bytes = key_bytes;
    if let Ok(secret) = libp2p::identity::secp256k1::SecretKey::try_from_bytes(&mut secp256k1_bytes)
    {
        let keypair =
            libp2p::identity::Keypair::from(libp2p::identity::secp256k1::Keypair::from(secret));
        if expected_peer_id.is_none_or(|expected| keypair.public().to_peer_id() == expected) {
            return Ok(Some(keypair));
        }
    }

    Err(eyre::eyre!(
        "N42_P2P_KEY does not derive the configured validator PeerId as ed25519 or secp256k1"
    ))
}

fn resolve_validator_p2p_keypair(
    validator_index: u32,
    expected_peer_id: Option<libp2p::PeerId>,
) -> eyre::Result<libp2p::identity::Keypair> {
    let keypair = if let Some(keypair) = load_explicit_p2p_keypair(expected_peer_id)? {
        keypair
    } else if expected_peer_id.is_some() {
        return Err(eyre::eyre!(
            "validator {validator_index} has configured p2p_peer_id but N42_P2P_KEY is not set"
        ));
    } else {
        derive_ed25519_keypair(validator_index)?
    };

    let local_peer_id = keypair.public().to_peer_id();
    if let Some(expected_peer_id) = expected_peer_id
        && local_peer_id != expected_peer_id
    {
        return Err(eyre::eyre!(
            "local libp2p identity mismatch for validator {validator_index}: expected {expected_peer_id}, got {local_peer_id}"
        ));
    }

    Ok(keypair)
}

/// Resolves the chain's leader tenure and rotate-on-timeout activation from
/// the genesis `config.hotstuff` (with the bench env overrides) and installs
/// them for the whole process, before any consensus component exists, so the
/// engine, the H2-v4 verifier and the orchestrator all use one value.
/// The canonical headers below `head_number`, oldest first, as far back as
/// the B1 ancestry walk looks. Missing entries are skipped.
fn profile1_gate_ancestors<P>(provider: &P, head_number: u64) -> Vec<(B256, alloy_consensus::Header)>
where
    P: BlockHashReader + HeaderProvider<Header = alloy_consensus::Header>,
{
    let depth = n42_consensus_service::profile1_header::PROFILE1_ANCESTRY_DEPTH as u64;
    (head_number.saturating_sub(depth)..head_number)
        .filter_map(|number| {
            let hash = provider.block_hash(number).ok().flatten()?;
            let header = provider.header_by_number(number).ok().flatten()?;
            Some((hash, header))
        })
        .collect()
}

/// Profile 1: the header gate of the orchestrator or observer, seeded with
/// the genesis header and, after a restart, with the durable head. Reth stores
/// the alloy view of a header; the head is trusted only when its 24-element
/// form with a zero registry root hashes to the durable head hash (the only
/// registry root a Profile-1 chain has today). Otherwise the gate starts from
/// genesis and admits nothing until the head's header is supplied again.
fn profile1_import_gate(
    genesis: &alloy_genesis::Genesis,
    config: &n42_chainspec::profile1::Profile1Config,
    head: Option<(B256, alloy_consensus::Header)>,
    ancestors: Vec<(B256, alloy_consensus::Header)>,
) -> eyre::Result<n42_consensus_service::profile1_header::Profile1ImportGate> {
    let genesis_header = n42_chainspec::profile1::profile1_genesis_header(genesis, config)
        .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    n42_consensus::remember_gov5_native_header(&genesis_header.encode());
    let mut gate =
        n42_consensus_service::profile1_header::Profile1ImportGate::new(config, genesis_header)
            .map_err(|error| eyre::eyre!("refusing to start: profile 1 header gate: {error}"))?;
    // B1: the head's recent ancestors, oldest first, so the ancestry walk of
    // the first blocks after a restart does not stop at the head. Each is
    // trusted only when its zero-root 24-element form hashes to the canonical
    // hash; one that does not is skipped (the walk is undecided there).
    let mut seeded_ancestors = 0usize;
    for (hash, header) in ancestors.into_iter().filter(|(_, header)| header.number > 0) {
        let ancestor = n42_chainspec::profile1::Profile1Header {
            header,
            mobile_registry_root: B256::ZERO,
        };
        if ancestor.hash() != hash {
            continue;
        }
        gate.seed(ancestor);
        seeded_ancestors += 1;
    }
    if seeded_ancestors > 0 {
        info!(target: "n42::profile1", seeded_ancestors, "profile 1 header gate seeded with the head's canonical ancestors");
    }
    if let Some((hash, header)) = head
        && header.number > 0
    {
        let head = n42_chainspec::profile1::Profile1Header {
            header,
            mobile_registry_root: B256::ZERO,
        };
        if head.hash() == hash {
            // The leader's build and the engine bind the head by its encoding.
            n42_consensus::remember_gov5_native_header(&head.encode());
            gate.seed(head);
        } else {
            tracing::warn!(
                target: "n42::profile1",
                %hash,
                "durable head is not a 24-element header with a zero registry root; the header gate starts from genesis"
            );
        }
    }
    info!(target: "n42::profile1", genesis_hash = %gate.identity().genesis_hash, "profile 1 header gate installed on every import path and the Round-1 vote");
    Ok(gate)
}

/// AM39 at `init` and node start: a Profile-1 genesis must carry the
/// configDigest of its parsed config in `extraData`. Other chains pass.
fn refuse_pre_am39_profile1_start(genesis: &alloy_genesis::Genesis) -> eyre::Result<()> {
    if n42_chainspec::profile1::genesis_declares_profile(genesis) {
        n42_chainspec::profile1::check_profile1_start_genesis(genesis)
            .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
        for address in n42_chainspec::profile1::storage_without_code(genesis) {
            warn!(target: "n42::profile1", %address, "the genesis has an account with storage, nonce 0 and no code");
        }
    }
    Ok(())
}

/// AM39 at node start: the stored block-0 header carries the configDigest of
/// the config this node runs with and is the Profile-1 genesis header of the
/// `--chain` genesis (reth's start-up compares hashes only).
fn check_profile1_stored_genesis<P>(
    provider: &P,
    genesis: &alloy_genesis::Genesis,
    config: &n42_chainspec::profile1::Profile1Config,
) -> eyre::Result<()>
where
    P: HeaderProvider<Header = Header> + BlockHashReader,
{
    let refuse = |error: n42_chainspec::profile1::Profile1GenesisError| {
        eyre::eyre!("refusing to start: {error}")
    };
    let digest = n42_chainspec::profile1::check_profile1_start_genesis(genesis).map_err(refuse)?;
    let expected = n42_chainspec::profile1::profile1_genesis_header(genesis, config)
        .map_err(refuse)?
        .hash();
    let stored_hash = provider
        .block_hash(0)?
        .ok_or_else(|| eyre::eyre!("refusing to start: no stored header 0"))?;
    let stored = provider
        .header_by_number(0)?
        .ok_or_else(|| eyre::eyre!("refusing to start: no stored header 0"))?;
    n42_chainspec::profile1::check_profile1_stored_genesis(stored_hash, &stored, digest, expected)
        .map_err(refuse)
}

/// V14-4: on a Profile-1 genesis, refuses an environment that sets any
/// `N42_*` or `TWIG_*` name outside the allowlist. Runs for every command that
/// may open a datadir, before it runs (`node` checks again when it installs
/// the profile). A genesis without a profile is not checked.
fn refuse_profile1_env_for(genesis: &alloy_genesis::Genesis) -> eyre::Result<()> {
    let resolved = n42_chainspec::profile1::resolve_genesis_profile(genesis)
        .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    if resolved.is_some() {
        n42_chainspec::profile1::refuse_profile1_env()
            .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    }
    Ok(())
}

/// Resolves the genesis production profile (`config.n42Profile`, mixed
/// production standard P2) and installs it for the whole process. On Profile 1
/// a node refuses to start when the environment sets a consensus value the
/// genesis owns (J4, AM10). A genesis without the field keeps today's rules.
fn install_genesis_profile(
    genesis: &alloy_genesis::Genesis,
) -> eyre::Result<Option<n42_chainspec::profile1::Profile1Config>> {
    let resolved = n42_chainspec::profile1::resolve_genesis_profile(genesis)
        .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    if resolved.is_some() {
        refuse_pre_am39_profile1_start(genesis)?;
        n42_chainspec::profile1::refuse_profile1_env()
            .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    }
    let profile = resolved.as_ref().map(|(profile, _)| *profile);
    n42_chainspec::profile1::install_n42_profile(profile).map_err(|installed| {
        eyre::eyre!(
            "refusing to start: profile {installed:?} was already in force before the genesis one {profile:?}"
        )
    })?;
    if let Some((_, config)) = &resolved {
        if !n42_chainspec::profile1::install_profile1_config(config.clone()) {
            return Err(eyre::eyre!(
                "refusing to start: a profile 1 configuration was already installed"
            ));
        }
        info!(
            target: "n42::cli",
            chain_id = config.chain_id,
            validators = config.validators.len(),
            leader_tenure = config.leader_tenure,
            epoch_length = config.epoch_length,
            block_interval_ms = config.block_interval_ms,
            "N42 production profile 1"
        );
    }
    Ok(resolved.map(|(_, config)| config))
}

fn install_genesis_leader_schedule(genesis: &alloy_genesis::Genesis) -> eyre::Result<()> {
    let resolved = n42_consensus::LeaderSchedule::resolve_for_genesis(genesis)
        .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    for note in &resolved.notes {
        warn!(target: "n42::cli", "leader schedule bench override: {note}");
    }
    n42_consensus::install_leader_schedule(resolved.schedule).map_err(|installed| {
        eyre::eyre!(
            "refusing to start: leader schedule {:?} was already in force before the genesis one {:?}",
            installed,
            resolved.schedule
        )
    })?;
    info!(
        target: "n42::cli",
        tenure = resolved.schedule.tenure,
        rotate_on_timeout_from = ?resolved.schedule.rotate_on_timeout_from,
        genesis_tenure = resolved.genesis.tenure,
        genesis_rotate_on_timeout_from = ?resolved.genesis.rotate_on_timeout_from,
        "leader schedule"
    );
    Ok(())
}

/// Default size of reth's cross-block execution cache, in MiB.
const N42_CROSS_BLOCK_CACHE_MIB: usize = 1024;

/// Default byte budget of reth's RPC block cache (`--rpc-cache.max-blocks-bytes`).
const N42_RPC_BLOCK_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Default byte budget of reth's RPC receipts cache (`--rpc-cache.max-receipts-bytes`).
const N42_RPC_RECEIPT_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// reth's RPC state cache with N42 byte budgets.
///
/// reth inserts every new canonical block and its receipts into this cache
/// whether or not any RPC client asks for them, and keeps each entry until it
/// has gone an hour without a hit, bounded only by 1000 blocks / 2 GiB and
/// 500 receipt sets / 1 GiB. At 8 s slots the hour is ~450 blocks, so under
/// load the heap grows for the first hour and then plateaus at a level set by
/// block size (devlog-200: about +0.24 GiB at 1200 tx/slot, +1.8 GiB at
/// 8000 tx/slot). The budgets are reth's own size estimate, which measured
/// ~0.7x of the real heap, so 64 MiB holds ~200 blocks of 1200 transfers.
/// That keeps recent blocks hot for RPC and bounds the cache regardless of
/// block size; the `--rpc-cache.*` flags override these defaults.
fn n42_rpc_state_cache_defaults() -> RpcStateCacheArgs {
    RpcStateCacheArgs {
        max_blocks_bytes: N42_RPC_BLOCK_CACHE_BYTES,
        max_receipts_bytes: N42_RPC_RECEIPT_CACHE_BYTES,
        ..RpcStateCacheArgs::default()
    }
}

/// Upper bound on how many of reth's persisted canonical blocks above a
/// rewound consensus head are handed to catch-up (see
/// `ConsensusService::with_persisted_canonical_suffix`).
const PERSISTED_SUFFIX_MAX_BLOCKS: u64 = 4096;

/// HTTP request-body encodings the RPC server accepts by default.
fn n42_http_decompression_defaults() -> Vec<String> {
    vec!["gzip".to_owned(), "deflate".to_owned()]
}

fn main() {
    // Install a global panic hook so that panics in ANY thread or tokio task
    // produce visible output on stderr.  Without this, panics in non-critical
    // `tokio::spawn` tasks silently disappear (the JoinHandle is dropped and
    // nobody observes the error).  This is the primary defence against the
    // "node crashed with no logs" failure mode.
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        // Capture backtrace regardless of RUST_BACKTRACE setting.
        let bt = std::backtrace::Backtrace::force_capture();
        eprintln!("\n!!! PANIC in thread '{name}' !!!\n{info}\n\nBacktrace:\n{bt}\n");
    }));

    if std::env::var_os("RUST_BACKTRACE").is_none() {
        // SAFETY: Called from main() before any threads are spawned.
        unsafe { std::env::set_var("RUST_BACKTRACE", "1") };
    }
    // The node's threads run with 8 MiB of stack unless the operator sets it.
    if std::env::var_os("RUST_MIN_STACK").is_none() {
        // SAFETY: as above, no other thread runs yet.
        unsafe { std::env::set_var("RUST_MIN_STACK", "8388608") };
    }
    // What `engine_getClientVersionV1` names as commit.
    let _ = try_init_version_metadata(RethCliVersionConsts {
        vergen_git_sha: env!("N42_COMMIT").into(),
        ..unknown_version_metadata()
    });

    // Reads one directory and starts no node.
    if std::env::args_os().nth(1).is_some_and(|arg| arg == handover_export::COMMAND) {
        if let Err(error) = handover_export::run(std::env::args_os()) {
            eprintln!("Error: {error}");
            std::process::exit(1);
        }
        return;
    }

    // A trusting ingest (shard verification, frame gateways, an ingest server
    // bound off loopback) lets transactions in under senders no signature
    // check here established: benchmark probes, refused unless the operator
    // acknowledges them with N42_BENCH_UNSAFE=1.
    let ingest_enabled =
        std::env::var_os("N42_INGEST_PORT").is_some() || std::env::var_os("N42_INJECT_PORT").is_some();
    let ingest_bind = std::env::var("N42_INGEST_BIND").ok().filter(|_| ingest_enabled);
    if let Some(refusal) = n42_tx_types::trusting_ingest_refusal(
        n42_tx_types::ingest_verify_mode(),
        std::env::var_os("N42_FRAME_GATEWAYS").is_some(),
        ingest_bind.as_deref(),
        std::env::var("N42_BENCH_UNSAFE").ok().as_deref(),
    ) {
        eprintln!("error: {refusal}");
        std::process::exit(2);
    }

    // After the environment is final: the watcher is the first extra thread.
    #[cfg(feature = "pprof")]
    pprof_capture::spawn_from_env(
        std::env::var_os("N42_DATA_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| ".".into()),
    );

    #[cfg(all(feature = "jemalloc-prof", unix))]
    heap_profile::spawn_from_env(
        std::env::var_os("N42_DATA_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| ".".into()),
    );

    #[cfg(all(feature = "jemalloc", unix))]
    n42_node::memory_watch::set_allocator_source(jemalloc_counters);
    n42_node::memory_watch::spawn_memory_log();

    // Leave HTTP RPC disabled by default for release-oriented startup.
    //
    // NOTE: Do NOT call with_http_api()/with_ws_api() here — reth's
    // RpcModuleSelection::Display wraps output in brackets that its own
    // FromStr parser rejects. Use reth's built-in defaults (eth,net,web3).
    // Operators can still opt in via `--http` or `N42_ENABLE_HTTP_RPC=1`.
    // Leave CORS unset unless explicitly configured.
    let rpc_defaults = if env_bool("N42_ENABLE_HTTP_RPC") {
        DefaultRpcServerArgs::default().with_http(true)
    } else {
        DefaultRpcServerArgs::default()
    }
    .with_rpc_state_cache(n42_rpc_state_cache_defaults())
    // Blockscout v12 gzips its request bodies; reth leaves request
    // decompression off unless `--http.decompression` is given. Accept gzip
    // and deflate by default (as n42-rs does); the flag still overrides.
    .with_http_decompression_algorithms(Some(n42_http_decompression_defaults()));
    if let Err(error) = rpc_defaults.try_init() {
        warn!(
            target: "n42::cli",
            error = ?error,
            "failed to apply RPC default server args"
        );
    }

    // Parallel state-root computation currently falls back repeatedly on this workload,
    // so make the synchronous path the default unless the operator overrides it explicitly.
    // Keep Reth 2.6+'s persistence window and state masking disabled for N42/QMDB.
    // The cross-block execution cache defaults to 4 GiB of lazily touched
    // slots, so its resident share grows with every distinct account and slot
    // the chain executes; 1 GiB bounds it (`--engine.cross-block-cache-size`
    // still overrides).
    let engine_defaults = if env_bool("N42_ETHEREUM_EL") {
        // reth's own values, but the head moves back when a forkchoice update
        // names an older block of the chain, as the execution APIs ask.
        DefaultEngineValues::default().with_allow_unwind_canonical_header(true)
    } else {
        DefaultEngineValues::default()
            .with_persistence_threshold(0)
            .with_num_state_masking_blocks(0)
            .with_memory_block_buffer_target(0)
            .with_state_root_fallback(true)
            .with_cross_block_cache_size(N42_CROSS_BLOCK_CACHE_MIB)
    };
    if let Err(error) = engine_defaults.try_init() {
        warn!(
            target: "n42::cli",
            error = ?error,
            "failed to apply engine default args"
        );
    }

    // v1.4: `--consensus.vote-floor` is the alias of N42_CONSENSUS_VOTE_FLOOR.
    // reth's parser does not know it, so it is taken out first.
    let args = match persistence::take_vote_floor_flag(std::env::args_os()) {
        Ok((args, floor)) => {
            if let Some(floor) = floor
                && let Err(error) = persistence::set_operator_vote_floor_flag(floor)
            {
                eprintln!("Error: {error}");
                std::process::exit(2);
            }
            args
        }
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::exit(2);
        }
    };
    let (args, from_reports) = given_floor::take_floor_from_reports_flag(args);
    if from_reports {
        given_floor::allow_floor_from_reports();
    }
    let args = match void_views::take_void_views_flag(args) {
        Ok((args, range)) => {
            if let Some(range) = range {
                void_views::set_given(range);
            }
            args
        }
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::exit(2);
        }
    };
    let args = match handover_start::take_flags(args) {
        Ok((args, given)) => {
            if let Some(given) = given {
                handover_start::set_given(given);
            }
            args
        }
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::exit(2);
        }
    };
    let args = match given_floor::take_first_start_flag(args) {
        Ok((args, head)) => {
            if let Some(head) = head {
                given_floor::set_first_start_head(head);
            }
            args
        }
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::exit(2);
        }
    };
    // The same for the limit of free disk space.
    let (args, min_free_disk) = match disk_guard::take_limit(args) {
        Ok(taken) => taken,
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::exit(2);
        }
    };
    // Profile 1: whether `--rpc.pending-block` was given, read before the
    // parse consumes the arguments (an explicit `full` is refused below).
    let pending_block_set_by_operator = rpc_pending_block::pending_block_set_by_operator(&args);
    let mut cli = Cli::<chainspec_parser::N42ChainSpecParser>::parse_from(args);
    // AM39: a Profile-1 genesis with empty extraData parses (the pre-AM39
    // vectors replay) but initialises no datadir and starts no node. Checked
    // before the command runs, so before any datadir is opened. Every command
    // that may open a datadir read-write (reth then writes the genesis into a
    // fresh one) is covered; only the commands that never do are exempt:
    // dump-genesis, p2p, and the read-only export-era and re-execute.
    let initialises_or_starts = !matches!(
        cli.command,
        reth_ethereum_cli::Commands::DumpGenesis(_)
            | reth_ethereum_cli::Commands::P2P(_)
            | reth_ethereum_cli::Commands::ExportEra(_)
            | reth_ethereum_cli::Commands::ReExecute(_)
    );
    if initialises_or_starts
        && let Some(chain) = cli.command.chain_spec()
        && let Err(error) = refuse_pre_am39_profile1_start(&chain.genesis)
            .and_then(|()| refuse_profile1_env_for(&chain.genesis))
    {
        eprintln!("Error: {error:?}");
        std::process::exit(1);
    }
    // Profile 1: the commands that import blocks or state with reth's
    // Ethereum components, outside the header gate, are refused.
    if let Some(chain) = cli.command.chain_spec()
        && let Err(error) =
            p1_cli_intake::refuse_profile1_ungated_intake(&cli.command, &chain.genesis)
    {
        eprintln!("Error: {error:?}");
        std::process::exit(1);
    }
    // mx7702 (B1): reth's forwarder answers with the forwarder's hash
    // whatever the local pool decides; n42 propagates transactions itself.
    if let Err(error) = rpc_forwarder::refuse_rpc_forwarder(&cli.command) {
        eprintln!("Error: {error:?}");
        std::process::exit(1);
    }
    // Profile 1: the JSON-RPC `pending` block is empty (no pool
    // transactions), so `pending` state reads answer the latest state; the
    // pool-built block ignores the Profile-1 includability rules.
    if let Some(genesis) = cli.command.chain_spec().map(|chain| chain.genesis.clone())
        && let Err(error) = rpc_pending_block::profile1_pending_block(
            &mut cli.command,
            &genesis,
            pending_block_set_by_operator,
        )
    {
        eprintln!("Error: {error:?}");
        std::process::exit(1);
    }
    // Before a start reads or writes anything: is there room for it.
    let disk_guard = match &cli.command {
        reth_ethereum_cli::Commands::Node(node) => {
            let dirs = node.datadir.clone().resolve_datadir(node.chain.chain());
            let node_dir = std::env::var("N42_DATA_DIR").unwrap_or_else(|_| "./n42-data".into());
            let directories = vec![
                node_dir.into(),
                dirs.data_dir().to_owned(),
                dirs.db(),
                dirs.static_files(),
                dirs.rocksdb(),
            ];
            let logs = cli.logs.log_file_directory.clone().into();
            disk_guard::DiskGuard::new(min_free_disk, directories, logs)
        }
        _ => disk_guard::DiskGuard::new(0, Vec::new(), PathBuf::new()),
    };
    if matches!(cli.command, reth_ethereum_cli::Commands::Node(_)) {
        disk_guard.check_start();
    }
    let guard = disk_guard.clone();
    // A CP1 import that was stopped leaves its marker; no node starts on what
    // it wrote. Before anything in either directory is opened.
    if let reth_ethereum_cli::Commands::Node(node) = &cli.command {
        let datadir = node.datadir.clone().resolve_datadir(node.chain.chain());
        let node_dir = std::env::var("N42_DATA_DIR").unwrap_or_else(|_| "./n42-data".to_owned());
        let dirs = [datadir.data_dir(), Path::new(&node_dir)];
        if let Err(error) = cp1_import::refuse_unfinished_import(&dirs)
            .and_then(|()| Ok(n42_consensus_service::persistence::refuse_retired(&dirs)?))
            .and_then(|()| {
                let native = n42_chainspec::native::is_n42_native(&node.chain.genesis);
                Ok(n42_consensus_service::persistence::check_chain_mode(dirs[0], native)?)
            })
        {
            eprintln!("Error: {error}");
            std::process::exit(1);
        }
    }
    // A node that may vote never starts on a datadir without the block hashes
    // the next block may ask for (an old head import). Read from the database
    // before the command runs, so before anything of the consensus state is
    // written; reth's builder does not give out the database it opens.
    let may_vote = !env_bool("N42_OBSERVER_MODE") && !env_bool("N42_FOLLOWER_MODE");
    let checked_window_head = match &cli.command {
        reth_ethereum_cli::Commands::Node(node) if may_vote => {
            let datadir = node.datadir.clone().resolve_datadir(node.chain.chain());
            match n42_node::header_window::check_datadir_at(
                &datadir.db(),
                node.db.database_args(),
                &datadir.static_files(),
            ) {
                Ok(head) => {
                    // No log subscriber yet.
                    if head.is_none() {
                        eprintln!(
                            "The datadir cannot be read before reth repairs it; the BLOCKHASH window is checked after that"
                        );
                    }
                    head
                }
                Err(error) => {
                    eprintln!("Error: {error:?}");
                    std::process::exit(1);
                }
            }
        }
        _ => None,
    };
    let stored_chain = match &cli.command {
        reth_ethereum_cli::Commands::Node(node) => {
            let datadir = node.datadir.clone().resolve_datadir(node.chain.chain());
            let node_dir = std::env::var("N42_DATA_DIR").unwrap_or_else(|_| "./n42-data".to_owned());
            let branches = Path::new(&node_dir).join("gov5_qmdb_branches.bin");
            // Nothing to ask for: reth's database may not even be there.
            match n42_node::qmdb_state_root::exported_blocks(&branches) {
                Ok(bases) if !bases.is_empty() => StoredChain::read(
                    &datadir.db(),
                    node.db.database_args(),
                    &datadir.static_files(),
                    bases.iter().map(|base| base.identity.block_number),
                )
                .map_err(|error| format!("{error:#}")),
                _ => Ok(StoredChain::default()),
            }
        }
        _ => Ok(StoredChain::default()),
    };
    // The subcommands read and write the same types as the node.
    let components = |spec: Arc<ChainSpec>| {
        (
            n42_execution::N42EvmConfig::new(spec.clone()),
            Arc::new(n42_consensus::N42Consensus::new(spec)),
        )
    };
    let ended = cli.run_with_components::<N42Node>(components, async move |mut builder, _| {
        let native = n42_chainspec::native::is_n42_native(&builder.config().chain.genesis);
        if native && builder.config().engine.allow_unwind_canonical_header {
            eyre::bail!("the head of an N42 chain is not moved back: remove --engine.allow-unwind-canonical-header and N42_ETHEREUM_EL");
        }
        // The execution layer alone, for an Ethereum chain: a consensus client
        // drives it over the Engine API, and no consensus of ours starts.
        if env_bool("N42_ETHEREUM_EL") {
            reth_rpc_eth_types::simulate::use_ethereum_answers();
            let unused = SharedConsensusState::new(n42_consensus::ValidatorSet::new(&[], 0));
            let handle = builder
                .node(N42Node::new(Arc::new(unused)))
                .extend_rpc_modules(|ctx| {
                    let debug = ctx.registry.debug_api();
                    let raw = n42_node::ethereum_rpc::raw_transaction_module(move |hash| {
                        let debug = debug.clone();
                        async move {
                            reth_rpc_api::DebugApiServer::raw_transaction(&debug, hash).await
                        }
                    });
                    ctx.modules.add_or_replace_if_module_configured(
                        reth_rpc_server_types::RethRpcModule::Debug,
                        raw,
                    )?;
                    Ok(())
                })
                .launch()
                .await?;
            return tokio::select! {
                end = handle.wait_for_node_exit() => end,
                () = guard.stopped() => Ok(()),
            };
        }
        // Beside the rest of the start; it is waited for before the node may vote.
        let kzg_tables = std::thread::spawn(|| {
            let started = std::time::Instant::now();
            (n42_execution::build_kzg_tables(), started.elapsed())
        });
        let engine_config = builder.config().tree_config();
        validate_immediate_persistence(
            engine_config.persistence_threshold(),
            engine_config.num_state_masking_blocks(),
            engine_config.memory_block_buffer_target(),
        )
        .map_err(eyre::Report::msg)?;
        // AM35: a block persisted by reth counts as durable only under a
        // fully synced commit; `--db.sync-mode` SafeNoSync / UtterlyNoSync
        // does not qualify.
        let db_sync_durable = builder
            .config()
            .db
            .sync_mode
            .is_none_or(|mode| mode == reth_db::mdbx::SyncMode::Durable);
        info!(target: "n42::cli", "Launching N42 node");
        let profile1 = install_genesis_profile(&builder.config().chain.genesis)?;
        install_genesis_leader_schedule(&builder.config().chain.genesis)?;

        // Warn about benchmark/debug env vars that weaken security.
        for (var, desc) in [
            ("N42_SKIP_TX_VERIFY", "signature verification bypassed"),
            ("N42_SKIP_STATE_ROOT", "state root computation skipped"),
            ("N42_DEFER_STATE_ROOT", "state root computation deferred"),
        ] {
            if std::env::var(var).is_ok_and(|v| v == "1") {
                warn!(target: "n42::cli", var, desc, "BENCHMARK MODE: {var}=1 — NOT FOR PRODUCTION");
            }
        }

        // Hard guard (RFC production-safe-deferred-state-root, Phase A): the
        // state-root bypass flags refuse to start outside an explicitly
        // allowed benchmark chain. A warn-only gate let "temporary" bench
        // flags reach long-lived deployments with verification silently off.
        let env_is_1 = |var: &str| std::env::var(var).is_ok_and(|v| v == "1");
        let skip_root = env_is_1("N42_SKIP_STATE_ROOT");
        let defer_root = env_is_1("N42_DEFER_STATE_ROOT");
        if let Err(msg) = n42_node::validate_state_root_bypass_flags(
            skip_root,
            defer_root,
            env_is_1("N42_ALLOW_BENCH_MODE"),
            builder.config().chain.chain.id(),
        ) {
            eprintln!("ERROR: {msg}");
            std::process::exit(1);
        }
        if skip_root || defer_root {
            warn!(
                target: "n42::cli",
                chain_id = builder.config().chain.chain.id(),
                skip_root,
                defer_root,
                "!!! UNSAFE BENCHMARK MODE ACTIVE: STATE-ROOT CONSENSUS CHECKS ARE BYPASSED !!!"
            );
        }
        metrics::gauge!("n42_deferred_state_root_enabled")
            .set(if skip_root || defer_root { 1.0 } else { 0.0 });

        // Priority: Profile-1 genesis > N42_CONSENSUS_CONFIG file >
        // N42_VALIDATOR_COUNT dev mode. On Profile 1 the other two are
        // refused above (J4), so the genesis is the only source (A2).
        let consensus_config_path = std::env::var("N42_CONSENSUS_CONFIG").ok();
        let consensus_config_from_file = consensus_config_path.is_some() || profile1.is_some();
        let mut consensus_config = match consensus_config_path {
            _ if profile1.is_some() => {
                let config = profile1.as_ref().expect("checked by the guard");
                let (effective_base_ms, effective_max_ms) = config.effective_timeouts();
                // The one start-up line with the genesis and effective view
                // timers (consensus config from the Profile 1 genesis): the
                // message and field names are the shared normative text
                // (AM45 item 5; AM46 adds `viewTimerAnchor`, AM46a item 4
                // gives it the value `slot-margin`: a log value only).
                info!(target: "n42::cli",
                    genesisBaseTimeoutMs = config.base_timeout_ms,
                    genesisMaxTimeoutMs = config.max_timeout_ms,
                    blockIntervalMs = config.block_interval_ms,
                    baseTimeoutMs = effective_base_ms,
                    maxTimeoutMs = effective_max_ms,
                    viewTimerAnchor = "slot-margin",
                    "HotStuff Profile-1 view timer"
                );
                config.consensus_config()
            }
            Some(path) => {
                info!(target: "n42::cli", path, "loading consensus config from file");
                ConsensusConfig::from_file(std::path::Path::new(&path))
                    .unwrap_or_else(|e| {
                        eprintln!("ERROR: Failed to load consensus config from {path}: {e}");
                        std::process::exit(1);
                    })
            }
            None => {
                let num_validators = env_parse("N42_VALIDATOR_COUNT").unwrap_or(1);
                if num_validators > 1 {
                    info!(target: "n42::cli", count = num_validators, "multi-validator dev mode");
                    ConsensusConfig::dev_multi(num_validators)
                } else {
                    info!(target: "n42::cli", "single-validator dev mode");
                    ConsensusConfig::dev()
                }
            }
        };

        override_timeout_from_env("N42_BASE_TIMEOUT_MS", &mut consensus_config.base_timeout_ms);
        override_timeout_from_env("N42_MAX_TIMEOUT_MS", &mut consensus_config.max_timeout_ms);

        if consensus_config.base_timeout_ms == 0 {
            eprintln!("ERROR: N42_BASE_TIMEOUT_MS must be > 0");
            std::process::exit(1);
        }
        if consensus_config.max_timeout_ms == 0 {
            eprintln!("ERROR: N42_MAX_TIMEOUT_MS must be > 0");
            std::process::exit(1);
        }
        if consensus_config.base_timeout_ms > consensus_config.max_timeout_ms {
            eprintln!(
                "ERROR: N42_BASE_TIMEOUT_MS ({}) must be <= N42_MAX_TIMEOUT_MS ({})",
                consensus_config.base_timeout_ms, consensus_config.max_timeout_ms
            );
            std::process::exit(1);
        }

        if let Err(e) = consensus_config.validate() {
            eprintln!("ERROR: consensus config validation failed: {e}");
            std::process::exit(1);
        }

        // AM6: a Profile-1 follower is a verifying non-validator: it holds no
        // validator key, never votes or proposes and imports what the
        // validators commit.
        let follower_mode = resolve_follower_mode(
            env_bool("N42_FOLLOWER_MODE"),
            profile1.is_some(),
            env_bool("N42_OBSERVER_MODE"),
            std::env::var_os("N42_VALIDATOR_KEY").is_some()
                || std::env::var_os("N42_KEYSTORE_PATH").is_some(),
        )?;

        // Priority: N42_KEYSTORE_PATH (encrypted) > N42_VALIDATOR_KEY (plaintext) > random (dev).
        let secret_key = if follower_mode {
            // Never in the genesis set, so the engine signs nothing with it.
            info!(target: "n42::cli", "Profile-1 follower: no validator key; this node never votes, times out or proposes");
            BlsSecretKey::random().map_err(|error| eyre::eyre!("failed to generate a BLS key: {error}"))?
        } else if let Ok(ks_path) = std::env::var("N42_KEYSTORE_PATH") {
            let configured_password = std::env::var("N42_KEYSTORE_PASSWORD").unwrap_or_else(|_| {
                eprintln!("ERROR: N42_KEYSTORE_PASSWORD required when using N42_KEYSTORE_PATH");
                std::process::exit(1);
            });
            // `@<path>` reads the password from a private file; the file
            // content minus one trailing line break is the password.
            let (password, password_from_file) =
                secret_file::resolve_secret("N42_KEYSTORE_PASSWORD", &configured_password)
                    .unwrap_or_else(|e| {
                        eprintln!("ERROR: Failed to load N42_KEYSTORE_PASSWORD: {e}");
                        std::process::exit(1);
                    });
            if !password_from_file {
                warn!(target: "n42::cli", "N42_KEYSTORE_PASSWORD holds the password inline in the environment; use an @file reference (mode 0600) outside tests");
            }
            info!(target: "n42::cli", path = ks_path, "loading validator key from encrypted keystore");
            let ks = keystore::Keystore::load(std::path::Path::new(&ks_path))
                .unwrap_or_else(|e| {
                    eprintln!("ERROR: Failed to load keystore from {ks_path}: {e}");
                    std::process::exit(1);
                });
            let key_bytes = ks.decrypt(&password)
                .unwrap_or_else(|e| {
                    eprintln!("ERROR: Failed to decrypt keystore: {e}");
                    std::process::exit(1);
                });
            BlsSecretKey::from_bytes(&key_bytes).unwrap_or_else(|e| {
                eprintln!("ERROR: Invalid BLS secret key in keystore: {e}");
                std::process::exit(1);
            })
        } else if let Ok(configured_key) = std::env::var("N42_VALIDATOR_KEY") {
            let hex_key = read_secret_hex("N42_VALIDATOR_KEY", &configured_key)
                .unwrap_or_else(|e| {
                    eprintln!("ERROR: Failed to load N42_VALIDATOR_KEY: {e}");
                    std::process::exit(1);
                });
            let bytes = hex::decode(&hex_key).unwrap_or_else(|e| {
                eprintln!("ERROR: N42_VALIDATOR_KEY must be valid hex: {e}");
                std::process::exit(1);
            });
            let key_bytes: [u8; 32] = bytes.try_into().unwrap_or_else(|v: Vec<u8>| {
                eprintln!("ERROR: N42_VALIDATOR_KEY must be exactly 32 bytes, got {}", v.len());
                std::process::exit(1);
            });
            BlsSecretKey::from_bytes(&key_bytes).unwrap_or_else(|e| {
                eprintln!("ERROR: Invalid BLS secret key from N42_VALIDATOR_KEY: {e}");
                std::process::exit(1);
            })
        } else {
            if let Err(error) =
                ensure_random_key_allowed(profile1.is_some(), env_bool("N42_OBSERVER_MODE"))
            {
                eprintln!("ERROR: {error}");
                std::process::exit(1);
            }
            warn!(target: "n42::cli", "No validator key configured, generating random key (dev mode)");
            BlsSecretKey::random().unwrap_or_else(|error| {
                eprintln!("ERROR: Failed to generate random BLS key: {error}");
                std::process::exit(1);
            })
        };

        let initial_validator_set = if consensus_config.initial_validators.is_empty() {
            ValidatorSet::try_new(
                &[n42_chainspec::ValidatorInfo {
                    address: Address::ZERO,
                    bls_public_key: secret_key.public_key(),
                    p2p_peer_id: None,
                }],
                0,
            )
        } else {
            ValidatorSet::try_new(
                &consensus_config.initial_validators,
                consensus_config.fault_tolerance,
            )
        }
        .map_err(|e| eyre::eyre!("invalid initial validator set: {e}"))?;

        let data_dir: PathBuf = std::env::var("N42_DATA_DIR")
            .unwrap_or_else(|_| "./n42-data".to_string())
            .into();
        // Before the node reads or writes anything in the directory. Only the
        // profile watchers of profiling builds look at it earlier.
        n42_consensus_service::dir_lock::hold_for_process_life(&data_dir)?;
        // Again under the lock, which an import holds too: one that began and
        // was stopped since the first look has left its marker here.
        cp1_import::refuse_unfinished_import(&[&data_dir])?;
        // Every role: a follower or an observer would write here too.
        n42_consensus_service::persistence::refuse_retired(&[&data_dir])?;
        guard.start(&data_dir)?;
        let observer_mode = env_bool("N42_OBSERVER_MODE");
        // Profile 1: every node is an H2-v4 participant keyed by the genesis
        // chain id and hash, with the gov5 header profile and QMDB execution
        // from block zero; none of it is configured by the environment (J4).
        let profile1_node = profile1.is_some();
        let h2_v4_participant = env_bool("N42_GOV5_H2_PARTICIPANT") || profile1_node;
        ensure_observer_takes_no_part(observer_mode, h2_v4_participant)?;
        // H2-v4 participants replace the builder's state root with the QMDB
        // root during Gov5 normalization, so the builder's MPT root is skipped.
        n42_node::payload::set_builder_state_root_replaced(h2_v4_participant);
        let header_profile = if profile1_node {
            N42HeaderProfile::Gov5H2
        } else {
            resolve_header_profile(
                observer_mode || h2_v4_participant,
                env_bool("N42_GOV5_HEADER_PROFILE"),
                std::env::var("N42_INTEROP_GENESIS_HASH").ok().as_deref(),
            )?
        };
        let interop_genesis = resolve_observer_genesis_hash(
            B256::ZERO,
            std::env::var("N42_INTEROP_GENESIS_HASH").ok().as_deref(),
        )?;
        let bootstrap_bundle = if let Ok(path) = std::env::var("N42_GOV5_BOOTSTRAP_BUNDLE") {
            if !bootstrap_bundle_mode_allowed(observer_mode, h2_v4_participant, header_profile) {
                return Err(eyre::eyre!(
                    "N42_GOV5_BOOTSTRAP_BUNDLE requires observer or H2-v4 participant mode and the Gov5 header profile"
                ));
            }
            let bundle = Gov5BootstrapBundle::from_path(Path::new(&path))
                .map_err(|error| eyre::eyre!("failed to load Gov5 bootstrap bundle {path}: {error}"))?;
            let identity = n42_primitives::consensus::H2V4ChainIdentity {
                chain_id: builder.config().chain.chain.id(),
                genesis_hash: interop_genesis,
            };
            let snapshot = bundle
                .verify(
                    identity,
                    &consensus_config.initial_validators,
                    consensus_config.fault_tolerance,
                )
                .map_err(|error| {
                    eyre::eyre!("Gov5 bootstrap bundle {path} failed authentication: {error}")
                })?;
            let materialized = bundle
                .materialize(&data_dir, snapshot)
                .map_err(|error| {
                    eyre::eyre!("failed to materialize Gov5 bootstrap bundle {path}: {error}")
                })?;
            info!(
                target: "n42::cli",
                path,
                sequence = bundle.payload.sequence,
                digest = %bundle.content_digest,
                checkpoint_block = bundle.payload.checkpoint_block,
                checkpoint_hash = %bundle.payload.checkpoint_block_hash,
                checkpoint_root = %bundle.payload.checkpoint_qmdb_root,
                "authenticated Gov5 participant bootstrap bundle materialized"
            );
            Some((bundle, materialized))
        } else {
            None
        };
        let qmdb_start_at_checkpoint = env_bool("N42_GOV5_QMDB_START_AT_CHECKPOINT");
        if bootstrap_bundle.is_some() && qmdb_start_at_checkpoint {
            return Err(eyre::eyre!(
                "bootstrap bundle cold start replays its authenticated finalized range; do not set N42_GOV5_QMDB_START_AT_CHECKPOINT"
            ));
        }
        if qmdb_start_at_checkpoint && !h2_v4_participant {
            return Err(eyre::eyre!(
                "N42_GOV5_QMDB_START_AT_CHECKPOINT is restricted to H2-v4 participant mode"
            ));
        }
        if qmdb_start_at_checkpoint && env_bool("N42_GOV5_REPLAY_IMPORT") {
            return Err(eyre::eyre!(
                "checkpoint-start participant mode cannot replay the same finalized bootstrap"
            ));
        }
        let leaf_form_env = std::env::var("N42_GOV5_QMDB_LEAF_FORM").ok();
        let leaf_form_base_present = n42_node::qmdb_state_root::base_file_path(
            &data_dir.join("gov5_qmdb_branches.bin"),
        )
        .is_file();
        let qmdb_execution = if profile1_node {
            if builder.config().prune_config().is_some() {
                return Err(eyre::eyre!(
                    "profile 1 QMDB execution rejects all CLI pruning options"
                ));
            }
            let chain = &builder.config().chain;
            Some(load_profile1_execution_base(
                &chain.genesis,
                chain.chain.id(),
                chain.genesis_header().clone(),
                chain.genesis_hash(),
                &data_dir.join("gov5_qmdb_branches.bin"),
                &stored_chain,
            )?)
        } else if env_bool("N42_GOV5_QMDB_EXECUTION")
            || bootstrap_bundle.is_some()
        {
            if builder.config().prune_config().is_some() {
                return Err(eyre::eyre!(
                    "replay-v2 QMDB archive+ mode rejects all CLI pruning options; historical blocks, bodies, receipts, transaction lookup, and state below the published archive floor must remain immutable"
                ));
            }
            if !(observer_mode || h2_v4_participant)
                || header_profile != N42HeaderProfile::Gov5H2
            {
                return Err(eyre::eyre!(
                    "N42_GOV5_QMDB_EXECUTION requires observer or H2-v4 participant mode and N42_GOV5_HEADER_PROFILE=1"
                ));
            }
            if bootstrap_bundle.is_none() && (leaf_form_env.is_some() || leaf_form_base_present) {
                // Checkpoint-anchored execution with a locally rebuilt split
                // commitment: the leaf-form export of a fleet node's applied
                // head, or the base file a previous start wrote from it.
                let genesis_range = std::env::var("N42_GOV5_GENESIS_BOOTSTRAP").map_err(|_| {
                    eyre::eyre!(
                        "N42_GOV5_GENESIS_BOOTSTRAP is required with N42_GOV5_QMDB_LEAF_FORM"
                    )
                })?;
                let expected = match (
                    env_parse::<u64>("N42_QMDB_BOOTSTRAP_BLOCK"),
                    env_parse::<B256>("N42_QMDB_BOOTSTRAP_BLOCK_HASH"),
                    env_parse::<B256>("N42_QMDB_BOOTSTRAP_ROOT"),
                ) {
                    (Some(block), Some(hash), Some(root)) => Some((block, hash, root)),
                    (None, None, None) => None,
                    _ => {
                        return Err(eyre::eyre!(
                            "N42_QMDB_BOOTSTRAP_BLOCK, _BLOCK_HASH and _ROOT must be set together"
                        ));
                    }
                };
                let max_replay_depth =
                    env_parse("N42_QMDB_REPLAY_DEPTH").unwrap_or(DEFAULT_QMDB_REPLAY_DEPTH);
                let loaded = load_gov5_leaf_form_execution_bootstrap(
                    leaf_form_env.as_deref().map(Path::new),
                    Path::new(&genesis_range),
                    &builder.config().chain.genesis,
                    builder.config().chain.chain.id(),
                    interop_genesis,
                    expected,
                    &data_dir.join("gov5_qmdb_branches.bin"),
                    max_replay_depth,
                )?;
                let chain = Arc::make_mut(&mut builder.config_mut().chain);
                chain.genesis = loaded.execution_genesis.clone();
                chain.genesis_header =
                    SealedHeader::new(loaded.genesis_header.clone(), interop_genesis);
                activate_gov5_pos_execution(chain);
                if let Some(prague_time) = apply_gov5_prague_time(chain) {
                    info!(target: "n42::cli", prague_time, "Prague activated for gov5 execution (N42_GOV5_PRAGUE_TIME)");
                }
                info!(
                    target: "n42::cli",
                    genesis_range,
                    base_block = loaded.base_block_number,
                    base_hash = %loaded.base_block_hash,
                    base_root = %loaded.base_root,
                    execution_profile = loaded.execution_profile,
                    slots = loaded.checkpoint.next_slot,
                    live = loaded.checkpoint.live_count,
                    archive_floor = loaded.base_block_number,
                    "prepared Gov5 checkpoint-anchored QMDB Engine Tree execution base (leaf form); state roots are recomputed"
                );
                Some(loaded)
            } else {
            let (
                path,
                genesis_range,
                expected_block,
                expected_block_hash,
                expected_root,
            ) = if let Some((bundle, materialized)) = &bootstrap_bundle {
                (
                    materialized.qmdb_checkpoint_path.display().to_string(),
                    materialized.genesis_range_path.display().to_string(),
                    bundle.payload.checkpoint_block,
                    bundle.payload.checkpoint_block_hash,
                    bundle.payload.checkpoint_qmdb_root,
                )
            } else {
                (
                    std::env::var("N42_QMDB_BOOTSTRAP").map_err(|_| {
                        eyre::eyre!(
                            "N42_QMDB_BOOTSTRAP is required with N42_GOV5_QMDB_EXECUTION"
                        )
                    })?,
                    std::env::var("N42_GOV5_GENESIS_BOOTSTRAP").map_err(|_| {
                        eyre::eyre!(
                            "N42_GOV5_GENESIS_BOOTSTRAP is required with N42_GOV5_QMDB_EXECUTION"
                        )
                    })?,
                    required_observer_env::<u64>("N42_QMDB_BOOTSTRAP_BLOCK")?,
                    required_observer_env::<B256>("N42_QMDB_BOOTSTRAP_BLOCK_HASH")?,
                    required_observer_env::<B256>("N42_QMDB_BOOTSTRAP_ROOT")?,
                )
            };
            let max_slots = env_parse("N42_QMDB_EXECUTION_MAX_SLOTS")
                .unwrap_or(DEFAULT_QMDB_EXECUTION_MAX_SLOTS);
            let max_bytes = env_parse("N42_QMDB_EXECUTION_MAX_BYTES")
                .unwrap_or(DEFAULT_QMDB_EXECUTION_MAX_BYTES);
            let max_replay_depth =
                env_parse("N42_QMDB_REPLAY_DEPTH").unwrap_or(DEFAULT_QMDB_REPLAY_DEPTH);
            let loaded = load_gov5_genesis_execution_bootstrap(
                Path::new(&path),
                Path::new(&genesis_range),
                &builder.config().chain.genesis,
                builder.config().chain.chain.id(),
                interop_genesis,
                expected_block,
                expected_block_hash,
                expected_root,
                max_slots,
                max_bytes,
                qmdb_start_at_checkpoint,
                &data_dir.join("gov5_qmdb_branches.bin"),
                max_replay_depth,
            )?;
            let chain = Arc::make_mut(&mut builder.config_mut().chain);
            chain.genesis = loaded.execution_genesis.clone();
            chain.genesis_header =
                SealedHeader::new(loaded.genesis_header.clone(), interop_genesis);
            activate_gov5_pos_execution(chain);
            if let Some(prague_time) = apply_gov5_prague_time(chain) {
                info!(target: "n42::cli", prague_time, "Prague activated for gov5 execution (N42_GOV5_PRAGUE_TIME)");
            }
            info!(
                target: "n42::cli",
                path,
                genesis_range,
                base_block = loaded.base_block_number,
                base_hash = %loaded.base_block_hash,
                base_root = %loaded.base_root,
                execution_profile = loaded.execution_profile,
                checkpoint_block = loaded.checkpoint.block_number,
                checkpoint_hash = %B256::from(loaded.checkpoint.block_hash),
                checkpoint_root = %B256::from(loaded.checkpoint.root),
                slots = loaded.checkpoint.next_slot,
                archive_floor = loaded.base_block_number,
                "prepared Gov5 block-zero QMDB Engine Tree execution base"
            );
            Some(loaded)
            }
        } else {
            None
        };
        // CP1: the pivot `n42-init-snapshot` started this Profile-1 node at.
        let cp1_record = if profile1_node {
            cp1_anchor::Cp1Anchor::read(&data_dir)?
        } else {
            None
        };
        let cp1_start = cp1_record
            .as_ref()
            .map(|anchor| (anchor.pivot_number, anchor.pivot_hash));
        // CP1 section 7: JSON-RPC serves no history below the snapshot.
        let cp1_snapshot = cp1_record
            .as_ref()
            .map(cp1_anchor::Cp1Anchor::snapshot_bounds)
            .unwrap_or_else(|| {
                n42_node::cp1_rpc::SnapshotBounds::genesis(builder.config().chain.genesis_hash())
            });
        let cp1_hashes = n42_node::cp1_rpc::SnapshotHashes::default();
        if let Some(bounds) = cp1_record.as_ref().map(|_| &cp1_snapshot) {
            info!(target: "n42::cli", number = bounds.number, state_from = bounds.state_from, headers_from = bounds.headers_from, "CP1: JSON-RPC history starts at the snapshot (n42_lowestAvailableBlock)");
        }
        // Checkpoint-anchored execution without a local QMDB forest: the
        // execution layer was initialised at a gov5 applied head by
        // `n42-init-snapshot`, every block is still fully executed, but the
        // state root is taken from the proposer. The only mode available on
        // a chain whose slot log the portable snapshot cannot carry.
        let trusted_state_root_base = if env_bool("N42_GOV5_STATE_ROOT_TRUST") {
            if qmdb_execution.is_some() {
                return Err(eyre::eyre!(
                    "N42_GOV5_STATE_ROOT_TRUST and N42_GOV5_QMDB_EXECUTION are mutually exclusive"
                ));
            }
            if !(observer_mode || h2_v4_participant)
                || header_profile != N42HeaderProfile::Gov5H2
            {
                return Err(eyre::eyre!(
                    "N42_GOV5_STATE_ROOT_TRUST requires observer or H2-v4 participant mode and N42_GOV5_HEADER_PROFILE=1"
                ));
            }
            if builder.config().prune_config().is_some() {
                return Err(eyre::eyre!(
                    "checkpoint-anchored gov5 execution rejects all CLI pruning options"
                ));
            }
            let base_block = required_observer_env::<u64>("N42_GOV5_TRUSTED_BASE_BLOCK")?;
            let base_hash = required_observer_env::<B256>("N42_GOV5_TRUSTED_BASE_HASH")?;
            let base_root = required_observer_env::<B256>("N42_GOV5_TRUSTED_BASE_ROOT")?;
            let genesis_range = std::env::var("N42_GOV5_GENESIS_BOOTSTRAP").map_err(|_| {
                eyre::eyre!("N42_GOV5_GENESIS_BOOTSTRAP is required with N42_GOV5_STATE_ROOT_TRUST")
            })?;
            let range_file = File::open(&genesis_range).map_err(|error| {
                eyre::eyre!("failed to open Gov5 genesis range {genesis_range}: {error}")
            })?;
            let range = decode_finalized_range_stream(
                BufReader::new(range_file),
                builder.config().chain.chain.id(),
                interop_genesis,
            )
            .map_err(|error| eyre::eyre!("failed to verify Gov5 genesis range: {error}"))?;
            let genesis_entry = range
                .entries()
                .first()
                .filter(|entry| entry.number() == 0 && entry.block_hash() == interop_genesis)
                .ok_or_else(|| {
                    eyre::eyre!("Gov5 genesis range must start with the configured block zero")
                })?;
            let chain = Arc::make_mut(&mut builder.config_mut().chain);
            chain.genesis_header =
                SealedHeader::new(genesis_entry.header().clone(), interop_genesis);
            activate_gov5_pos_execution(chain);
            if let Some(prague_time) = apply_gov5_prague_time(chain) {
                info!(target: "n42::cli", prague_time, "Prague activated for gov5 execution (N42_GOV5_PRAGUE_TIME)");
            }
            warn!(
                target: "n42::cli",
                base_block,
                %base_hash,
                %base_root,
                "N42_GOV5_STATE_ROOT_TRUST=1: state roots are taken from proposers; transactions, receipts, gas and rewards are executed and checked, the QMDB root is not"
            );
            Some((base_block, base_hash, base_root))
        } else {
            None
        };
        if h2_v4_participant && qmdb_execution.is_none() && trusted_state_root_base.is_none() {
            return Err(eyre::eyre!(
                "N42_GOV5_H2_PARTICIPANT requires N42_GOV5_QMDB_EXECUTION=1 or N42_GOV5_STATE_ROOT_TRUST=1"
            ));
        }
        // Profile 1 takes its own write-set rules from block zero (A9, D3, D5;
        // `qmdb_state::gov5_block_operations`) and its genesis carries no
        // activation key (P2), so the gov5 root-rule key matters only off it.
        if h2_v4_participant
            && !profile1_node
            && qmdb_execution.is_some()
            && !n42_node::qmdb_state::gov5_unchanged_account_rule_active_from_genesis(
                &builder.config().chain.genesis,
            )
        {
            warn!(
                target: "n42::interop::h2v4",
                "genesis does not activate unchangedAccountNoOpTime from block zero: a block whose transactions pay no priority fee gets a different QMDB root on gov5 and on this node, and validators of the other client will reject it"
            );
        }
        let allow_deterministic_validator_peers =
            !consensus_config_from_file || env_bool("N42_ALLOW_DETERMINISTIC_P2P");
        if !observer_mode && consensus_config_from_file && allow_deterministic_validator_peers {
            warn!(
                target: "n42::cli",
                "N42_ALLOW_DETERMINISTIC_P2P=1 enables weak, publicly derivable validator PeerIds; this is not suitable for production"
            );
        }
        let epoch_schedule_path = data_dir.join("epoch_schedule.json");
        refuse_profile1_epoch_schedule(profile1_node, &epoch_schedule_path)?;
        // Read here, before the RPC server and the network start: a value
        // that is not a port stops a Profile-1 node with nothing bound.
        let starhub_port = starhub_port(
            profile1_node,
            std::env::var_os("N42_STARHUB_PORT").as_deref(),
        )?;
        let epoch_schedule = match EpochSchedule::load(&epoch_schedule_path) {
            Ok(Some(schedule)) => {
                if !observer_mode && let Err(error) =
                    schedule.validate_peer_binding_policy(allow_deterministic_validator_peers)
                {
                    eprintln!(
                        "ERROR: invalid epoch schedule peer binding policy in {}: {error}",
                        epoch_schedule_path.display()
                    );
                    std::process::exit(1);
                }
                info!(
                    target: "n42::cli",
                    path = %epoch_schedule_path.display(),
                    epoch_count = schedule.len(),
                    "epoch schedule loaded"
                );
                Some(schedule)
            }
            Ok(None) => None,
            Err(e) => {
                warn!(
                    target: "n42::cli",
                    error = %e,
                    "failed to load epoch schedule, proceeding without dynamic validator rotation"
                );
                None
            }
        };
        if h2_v4_participant && consensus_config.epoch_length > 0 {
            info!(
                target: "n42::cli",
                epoch_length = consensus_config.epoch_length,
                scheduled = epoch_schedule.is_some(),
                "H2-v4 static-schedule epoch profile enabled; committee changes activate at view boundaries with changes_hash=0"
            );
        }

        let state_file = data_dir.join("consensus_state.json");
        let snapshot = match persistence::load_consensus_state(&state_file) {
            Ok(snap) => snap,
            Err(e) => {
                return Err(eyre::eyre!(
                    "failed to load consensus snapshot {}: {e}",
                    state_file.display()
                ));
            }
        };
        refuse_profile1_foreign_snapshot_set(
            profile1_node,
            &initial_validator_set,
            snapshot.as_ref(),
            &state_file,
        )?;

        // Open the durable vote log. fsync'd before every R1/R2 vote so a crash
        // after signing cannot drop the recorded view (HotStuff-2 paper
        // safety invariant — see crates/n42-consensus/src/vote_log.rs).
        let vote_log_path = data_dir.join("vote_log.bin");
        // AM50 (PR #170 second review, LOW-A): a node whose restored lock or
        // committed QC failed its later check wrote a marker beside the vote
        // log; every start path refuses here, before the engine is built,
        // until an operator repairs the state and clears it.
        persistence::refuse_restore_corruption_marker(&vote_log_path)
            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        // A vote log that was cut off reads like an older, shorter format.
        if profile1_node && !observer_mode {
            persistence::refuse_cut_vote_log(&vote_log_path)
                .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        }
        let operator_vote_floor =
            persistence::operator_vote_floor_from_env().map_err(|e| eyre::eyre!("{e}"))?;
        // The void views of the chain: those that an earlier start took, or the
        // command's. Held against the store once it can be read.
        let void_at_start = void_views::range_of_a_start(
            &vote_log_path,
            void_views::given(),
            operator_vote_floor,
            given_floor::first_start_head(),
        )
        .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        if void_at_start.is_some() && !profile1_node {
            return Err(eyre::eyre!(
                "refusing to start: {} is for a Profile-1 chain",
                void_views::VOID_VIEWS_FLAG
            ));
        }
        // AM43: classify the consensus journal before opening the vote log
        // (opening creates it). A damaged journal stops here, and so does a lock
        // without its vote record, unless this member can wait.
        let may_wait = profile1_node
            && !observer_mode
            && !follower_mode
            && initial_validator_set.len() > 1;
        // A handover file is taken before all other writes of a start. From then on this
        // is a member that waits with a given floor, as at each later start.
        let mut handed = {
            let chain = &builder.config().chain;
            handover_start::begin(
                &handover_start::Start {
                    vote_log_path: &vote_log_path,
                    genesis: &chain.genesis,
                    genesis_hash: chain.genesis_hash(),
                    validators: &initial_validator_set,
                    key: &secret_key.public_key(),
                    floor: operator_vote_floor,
                    may_wait,
                    other_flag: given_floor::first_start_head().is_some(),
                },
                |floor| {
                    persistence::check_cp1_vote_floor(
                        persistence::VoteFloorPlan::Floor(floor),
                        persistence::JournalState::Missing,
                        cp1_anchor::Cp1Anchor::read(&data_dir)?.map(|anchor| anchor.q),
                    )
                    .map_err(|e| eyre::eyre!("{e}"))
                },
            )
            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?
        };
        let persistence::JournalAtStart {
            state: journal_state,
            lock_alone,
        } = persistence::classify_journal_at_start(
            &vote_log_path,
            operator_vote_floor,
            may_wait,
        )
        .map_err(|e| {
            eyre::eyre!(
                "refusing to start: consensus journal beside {} is unreadable or partial: {e}",
                vote_log_path.display()
            )
        })?;
        if !observer_mode {
            persistence::refuse_votes_without_snapshot(&vote_log_path, snapshot.as_ref())
                .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        }
        if profile1_node && !observer_mode && !follower_mode {
            persistence::refuse_missing_lock_file(&vote_log_path)
                .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        }
        let journal_state = if profile1_node {
            persistence::journal_beside_snapshot(journal_state, snapshot.as_ref())
        } else {
            journal_state
        };
        // A member of a set with others waits with a floor above 0; the only one takes
        // none for a lost record.
        let floor_given = if may_wait {
            let first_start = given_floor::first_start_head().map(|head| {
                let chain = &builder.config().chain;
                let (chain_id, genesis_hash) = (chain.chain().id(), chain.genesis_hash());
                cp1_anchor::Cp1Anchor::first_start_floor(&data_dir, chain_id, genesis_hash, head)
            });
            given_floor::given_floor_of_a_start(
                &vote_log_path,
                journal_state,
                operator_vote_floor,
                first_start,
            )
            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?
        } else if given_floor::first_start_head().is_some() {
            return Err(eyre::eyre!(
                "refusing to start: {} is for a member of a set with others",
                given_floor::FIRST_START_FLAG
            ));
        } else {
            Default::default()
        };
        let only_validator = profile1_node && !observer_mode && !follower_mode && !may_wait;
        // What is stored is looked at once it can be read.
        let only_validator_lost = only_validator
            && given_floor::check_only_validator(
                &vote_log_path,
                journal_state,
                operator_vote_floor,
                snapshot.is_some(),
            )
            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        let start_floor = floor_given.beside(operator_vote_floor);
        // A vote log from before the loss of this key's record does not end the
        // abstention (nothing is created yet, so a refusal changes nothing).
        // A follower journals a floor too, the operator's or the old log's, so
        // in the directory of an abstaining validator it is held to the same
        // record. An observer returns before that.
        if !observer_mode {
            persistence::refuse_older_vote_log(&vote_log_path, start_floor)
                .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        }
        // Durability audit F6: a Profile-1 validator that lost its vote log
        // but not its snapshot does not start on an operator floor; without
        // one it abstains and collects its floor (V14-1). Observers and
        // followers sign nothing.
        if profile1_node && !observer_mode && !follower_mode {
            persistence::refuse_floor_for_lost_vote_log(
                &vote_log_path,
                start_floor,
                snapshot.as_ref(),
            )
            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        }
        // The floor is journalled only once the engine is built; its request is
        // durable before that.
        // A floor CP1 refuses is refused before it is recorded; an observer
        // signs nothing and journals no floor.
        if let Some(floor) = operator_vote_floor
            && profile1_node
        {
            persistence::check_cp1_vote_floor(
                persistence::VoteFloorPlan::Floor(floor),
                journal_state,
                cp1_anchor::Cp1Anchor::read(&data_dir)?.map(|anchor| anchor.q),
            )
            .map_err(|e| eyre::eyre!("{e}"))?;
        }
        // How a member's directory was first started, before anything else in it.
        if profile1_node && !observer_mode && !follower_mode {
            first_start::begin(
                &data_dir,
                builder.config().chain.genesis_hash(),
                &secret_key.public_key().to_bytes(),
                first_start::FirstStart::of(operator_vote_floor, given_floor::first_start_head()),
                env!("CARGO_PKG_VERSION"),
            )
            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
            let dir = data_dir.clone();
            let _ = n42_consensus::void_views::NOTE_WRONG_HEAD.set(Box::new(move |line| {
                // This halt has no other file. No waiting: the node is to end.
                for _ in 0..3 {
                    let Err(error) = first_start::add_halt(&dir, line) else {
                        return;
                    };
                    error!(target: "n42::cli", %error, "the halt is not in the note");
                }
            }));
        }
        // The first write of the vote record. There is no way back for this
        // directory from here on, and no start without it.
        floor_given
            .record(&vote_log_path)
            .map_err(|e| eyre::eyre!("refusing to start: the vote floor cannot be written: {e}"))?;
        if !observer_mode {
            persistence::record_started(&vote_log_path).map_err(|e| {
                eyre::eyre!(
                    "refusing to start: the vote log {} cannot be marked as started: {e}",
                    vote_log_path.display()
                )
            })?;
        }
        if !observer_mode {
            persistence::begin_vote_floor_request(
                &vote_log_path,
                journal_state,
                start_floor,
            )
            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
        }
        // AM35: every R2 vote's block (and its unpersisted ancestors) is
        // fdatasynced into this journal before the lock and the vote.
        let block_journal = open_block_journal(
            &data_dir,
            profile1_node,
            observer_mode,
            db_sync_durable,
        )?;
        // Profile 1: native headers of executed blocks survive a restart.
        let native_header_store = open_native_header_store(&data_dir, profile1_node)?;
        let vote_log_file = {
            let log = persistence::FileVoteLog::open(vote_log_path.clone()).map_err(|e| {
                eyre::eyre!(
                    "failed to open crash-safe vote log {}: {e}",
                    vote_log_path.display()
                )
            })?;
            let log = log.with_no_records(guard.no_records());
            std::sync::Arc::new(match block_journal.as_ref() {
                Some(journal) => log.with_block_journal(Arc::clone(journal)),
                None => log,
            })
        };
        let vote_log: std::sync::Arc<dyn n42_consensus::VoteLogWriter> = vote_log_file.clone();
        let persistence::VoteLogRecord {
            last_voted_view: last_voted_view_from_disk,
            last_commit_voted_view: last_commit_voted_view_from_disk,
            last_timeout_view: last_timeout_view_from_disk,
            vote_floor: _,
        } = persistence::load_vote_log(&vote_log_path).map_err(|e| {
            eyre::eyre!(
                "failed to read crash-safe vote log {}: {e}",
                vote_log_path.display()
            )
        })?;

        // AM50 1b: the durable lock and its extension (native only; read on
        // every profile, the Profile-1 guard checks the mark).
        let durable_lock_record = persistence::load_durable_lock_record(&vote_log_path)
            .map_err(|e| eyre::eyre!("failed to read durable consensus lock: {e}"))?;
        let durable_lock = durable_lock_record.as_ref().map(|(qc, _)| qc.clone());
        // devlog-283: the snapshot's last CommitQC, a seed candidate for the
        // committed head (genesis is no candidate).
        let seed_snapshot_commit = snapshot
            .as_ref()
            .map(|snap| snap.last_committed_qc.clone())
            .filter(|qc| qc.view > 0);
        // §5.1(b) ruling: a marked all-zero vote log beside a durable lock
        // (a crash before the first vote record, or a voted log replaced by
        // a marked empty one) signs nothing at or below the restart view.
        let hold_votes_through_restart = journal_state == persistence::JournalState::Missing
            && durable_lock.is_some()
            && persistence::load_journal_open(&vote_log_path)
                .map_err(|e| eyre::eyre!("failed to read the journal-open marker: {e}"))?;

        let initial_validator_infos = initial_validator_set.validator_infos();
        let startup_epoch_manager = build_epoch_manager(
            &initial_validator_set,
            &initial_validator_infos,
            consensus_config.epoch_length,
            consensus_config.max_historical_epochs,
            epoch_schedule.as_ref(),
            snapshot.as_ref().map(|snap| snap.current_view),
            snapshot.as_ref().and_then(|snap| snap.current_epoch_validators.as_ref()),
        )?;
        let startup_validator_set = startup_epoch_manager.current_validator_set().clone();
        let startup_validator_infos = startup_validator_set.validator_infos();
        let configured_validator_peer_ids =
            configured_validator_peer_ids(&startup_validator_infos)?;
        // Profile 1 (agreed with n42-rs): a validator whose genesis carries no
        // PeerId bindings authenticates validators by the BLS signatures on
        // H2-v4 messages, like the follower, instead of by transport ids. The
        // explicit N42_ALLOW_DETERMINISTIC_P2P opt-in keeps the old
        // n42-26-only deterministic identities.
        let profile1_unbound_validator = profile1_unbound_validator(
            profile1_node,
            observer_mode || follower_mode,
            startup_validator_set.len() as usize,
            configured_validator_peer_ids.is_empty(),
            env_bool("N42_ALLOW_DETERMINISTIC_P2P"),
        );
        let allow_deterministic_validator_peers =
            allow_deterministic_validator_peers && !profile1_unbound_validator;
        if profile1_unbound_validator {
            info!(
                target: "n42::cli",
                validator_count = startup_validator_set.len(),
                "Profile 1 without validator p2p_peer_id bindings: validators are authenticated by BLS-signed H2-v4 messages, not transport ids"
            );
        }
        // An observer or a Profile-1 follower sends no consensus message and
        // authenticates what it imports by BLS (QCs, Decides, seals), so it
        // needs no validator PeerId bindings. The genesis of a mixed round
        // carries none, and the other clients' PeerIds are not the
        // deterministic ones.
        let expected_validator_peer_ids = if observer_mode
            || follower_mode
            || profile1_unbound_validator
        {
            Default::default()
        } else {
            expected_validator_peer_ids_with_policy(
                &startup_validator_infos,
                allow_deterministic_validator_peers,
            )?
        };
        if !observer_mode
            && !profile1_unbound_validator
            && !follower_mode
            && startup_validator_set.len() > 1
            && configured_validator_peer_ids.is_empty()
        {
            warn!(
                target: "n42::cli",
                validator_count = startup_validator_set.len(),
                "no validator p2p_peer_id bindings configured; falling back to deterministic libp2p identities"
            );
        }

        let my_pubkey = secret_key.public_key();
        // Profile 1 (B2): this validator seals its own blocks with its key.
        let profile1_seal_key = secret_key.clone();
        let resolved_my_index = startup_validator_set.index_of_public_key(&my_pubkey);
        if follower_mode && resolved_my_index.is_some() {
            return Err(eyre::eyre!("a Profile-1 follower's key must not be in the validator set"));
        }
        if h2_v4_participant && resolved_my_index.is_none() && !follower_mode {
            return Err(eyre::eyre!(
                "N42_GOV5_H2_PARTICIPANT requires N42_VALIDATOR_KEY to match an existing gov5 validator \
                 (a Profile-1 node without a validator key runs with N42_FOLLOWER_MODE=1)"
            ));
        }
        let my_index = resolved_my_index.unwrap_or_else(|| {
                if follower_mode {
                    // Outside the set: never a leader, never a voter.
                    startup_validator_set.len()
                } else if consensus_config.initial_validators.is_empty() {
                    // Dev mode with auto-generated validator set — index 0 is correct.
                    0
                } else {
                    // Joining validator: BLS key not in initial set.
                    // Use val_count as provisional index so the libp2p identity
                    // is unique and auto-connect port math stays correct.
                    let provisional = startup_validator_set.len();
                    warn!(
                        target: "n42::cli",
                        provisional_index = provisional,
                        "BLS key not in initial validator set — joining as provisional index {provisional}; \
                         will update after epoch sync"
                    );
                    provisional
                }
            });

        let fee_recipient = startup_validator_set
            .get_address(my_index)
            .copied()
            .unwrap_or_else(|_| {
                if follower_mode {
                    info!(target: "n42::cli", "Profile-1 follower: no fee recipient (never builds)");
                } else if resolved_my_index.is_none() {
                    info!(
                        target: "n42::cli",
                        "joining validator (provisional index {my_index}) — \
                         fee recipient will be resolved after epoch sync"
                    );
                } else {
                    warn!(
                        target: "n42::cli",
                        "no fee recipient address found for validator index {my_index}, \
                         block rewards will be sent to Address::ZERO"
                    );
                }
                Address::ZERO
            });

        info!(
            target: "n42::cli",
            validator_index = my_index,
            validator_count = startup_validator_set.len(),
            %fee_recipient,
            "validator identity resolved"
        );

        let consensus_state = Arc::new(SharedConsensusState::new(startup_validator_set.clone()));
        {
            let state = Arc::downgrade(&consensus_state);
            use n42_consensus::committed_head::ChainView as _;
            guard.set_position(move || {
                let committed = state.upgrade().and_then(|state| (*state.load_committed_qc()).clone());
                let Some(qc) = committed else {
                    return "height: none committed in this run\nview: none".into();
                };
                let link = n42_consensus_service::committed_head_resolver::native_header_links().link(qc.block_hash);
                let height = link.map_or("unknown".into(), |link| link.height.to_string());
                format!("height: {height}\nview: {}\nblock: {}", qc.view, qc.block_hash)
            });
        }
        let evidence_guard = guard.clone();
        // E15 / AM28: equivocation evidence survives restarts in the data dir.
        match consensus_state.open_equivocation_file(&data_dir) {
            Ok(loaded) => info!(target: "n42::cli", loaded, "equivocation evidence file opened"),
            Err(e) => warn!(target: "n42::cli", error = %e,
                "equivocation evidence file unavailable; evidence kept in memory only"),
        }
        let (admin_tx, admin_rx) = tokio::sync::mpsc::channel(16);
        consensus_state.set_admin_channel(admin_tx);
        // admin_rx will be moved into the on_node_started closure below.
        let admin_rx = std::sync::Mutex::new(Some(admin_rx));
        let validator_set_resolver = build_validator_set_resolver(
            initial_validator_infos.clone(),
            startup_validator_set.fault_tolerance(),
            consensus_config.epoch_length,
            epoch_schedule.clone(),
        );
        // Consensus evidence store: MDBX table for per-block QC persistence.
        let evidence_store: Option<Arc<n42_jmt::EvidenceStore>> = {
            let evidence_path = data_dir.join("evidence");
            n42_jmt::open_jmt_env(&evidence_path)
                .and_then(n42_jmt::EvidenceStore::open)
                .map(|store| {
                    info!(target: "n42::cli", path = %evidence_path.display(), "EvidenceStore initialized");
                    Arc::new(store)
                })
                .map_err(|e| warn!(target: "n42::cli", error = %e, "EvidenceStore unavailable"))
                .ok()
        };

        let rpc_batches = n42_node::rpc_batch::ConcurrentBatchLayer::from_env()
            .with_max_response_bytes(
                (builder.config().rpc.rpc_max_response_size.get() as usize)
                    .saturating_mul(1024 * 1024),
            );
        info!(
            target: "n42::cli",
            limit = rpc_batches.limit,
            max_response_bytes = rpc_batches.max_response_bytes,
            "JSON-RPC batch calls run concurrently (N42_RPC_BATCH_CONCURRENCY=1 restores sequential)"
        );
        // JSON-RPC `latest` = the consensus-committed head; an observer
        // publishes none and serves reth's head (n42_node::committed_rpc).
        let committed_head = (!observer_mode)
            .then(n42_consensus_service::committed_head::CommittedHeadHandle::default);
        let committed_tip = n42_node::committed_rpc::CommittedTip::new(committed_head.clone());
        // reth starts its IPC server without the node's RPC middleware, so
        // over IPC `latest`, `eth_getLogs` and filter polls would follow
        // reth's head, which can be a certified but uncommitted block. A
        // Profile-1 validator delivers logs of committed blocks only and
        // serves JSON-RPC over HTTP and WebSocket only.
        if committed_head.is_some() && profile1.is_some() && !builder.config().rpc.ipcdisable {
            builder.config_mut().rpc.ipcdisable = true;
            warn!(
                target: "n42::cli",
                "Profile 1: the IPC endpoint bypasses the committed-head RPC layer; IPC disabled"
            );
        }
        if let Some((pivot, _)) = cp1_start {
            committed_tip.set_snapshot_pivot(pivot);
        }
        let mut n42_node = N42Node::new(consensus_state.clone())
            .with_validator_set_resolver(validator_set_resolver)
            .with_header_profile(header_profile)
            .with_rpc_batches(rpc_batches)
            .with_cp1_snapshot(cp1_snapshot)
            .with_cp1_hashes(cp1_hashes.clone())
            .with_committed_tip(committed_tip.clone());
        if let Some(bootstrap) = &qmdb_execution {
            n42_node::payload::set_builder_qmdb_store(bootstrap.store.clone());
            n42_node = n42_node.with_gov5_qmdb_state_root_store(bootstrap.store.clone());
        }
        let qmdb_reads = std::env::var("N42_QMDB_READS").unwrap_or_else(|_| "off".to_owned())
            .parse::<n42_node::qmdb_state_reader::QmdbReadsMode>().map_err(|error| eyre::eyre!(error))?;
        if qmdb_reads != n42_node::qmdb_state_reader::QmdbReadsMode::Off {
            let bootstrap = qmdb_execution.as_ref().ok_or_else(|| eyre::eyre!(
                "N42_QMDB_READS requires an authenticated N42_GOV5_QMDB_EXECUTION store"
            ))?;
            n42_node::qmdb_state_reader::register(bootstrap.store.clone(), qmdb_reads)?;
            info!(target: "n42::cli", mode = ?qmdb_reads, "QMDB exact-block execution state reads enabled");
        }
        if trusted_state_root_base.is_some() {
            n42_node = n42_node.with_gov5_trusted_state_root();
        }
        let cp1_pivot = qmdb_execution.as_ref().and_then(|bootstrap| bootstrap.cp1_pivot);
        let qmdb_execution_base = qmdb_execution
            .as_ref()
            .map(|bootstrap| {
                (
                    bootstrap.base_block_number,
                    bootstrap.base_block_hash,
                    bootstrap.base_root,
                )
            })
            .or(trusted_state_root_base);
        let qmdb_execution_store = qmdb_execution
            .as_ref()
            .map(|bootstrap| Arc::clone(&bootstrap.store));
        let qmdb_archive = qmdb_execution.as_ref().map(|bootstrap| {
            (
                bootstrap.base_block_number,
                Arc::clone(&bootstrap.store),
            )
        });

        // Create staking manager early so it can be shared with RPC.
        let staking_state_file = data_dir.join("staking_state.json");
        let staking_manager = Arc::new(Mutex::new(
            StakingManager::load_or_new(&staking_state_file),
        ));
        info!(target: "n42::cli", "StakingManager initialized");

        // QMDB/twig state tree: default backend for production and test runs.
        // `N42_TWIG` is the primary selector; if unset, we keep QMDB enabled by
        // default unless `N42_JMT=1` explicitly requests the reserve path.
        // Gov5 participant mode already commits every replay-v2 transition to
        // the authenticated QMDB execution/archive store. The generic compact
        // output sidecars cannot reconstruct Gov5 blocks (their H2 wire body
        // deliberately carries no Rust compact diff), so enabling a second
        // Twig/JMT tree would create a permanent false gap at every commit.
        let authoritative_qmdb_execution =
            qmdb_execution.is_some() || trusted_state_root_base.is_some();
        let twig_enabled = !authoritative_qmdb_execution
            && match std::env::var("N42_TWIG") {
                Ok(v) => v == "1" || v.eq_ignore_ascii_case("true"),
                Err(_) => !env_bool("N42_JMT"),
            };
        let jmt_enabled =
            !authoritative_qmdb_execution && env_bool("N42_JMT") && !twig_enabled;
        if authoritative_qmdb_execution {
            info!(
                target: "n42::cli",
                "generic Twig/JMT compact-output sidecar disabled; authenticated Gov5 QMDB execution store is authoritative"
            );
        }
        let twig_sidecar_healthy = Arc::new(AtomicBool::new(true));
        metrics::gauge!("n42_twig_sidecar_healthy").set(1.0);

        let jmt: Option<Arc<Mutex<PersistentSbmt>>> = if jmt_enabled {
            let snapshot_path = data_dir.join("sbmt.snapshot");
            let interval = env_parse::<u64>("N42_SBMT_SNAPSHOT_INTERVAL").unwrap_or(1000);
            match PersistentSbmt::open(&snapshot_path, interval) {
                Ok(tree) => {
                    info!(
                        target: "n42::cli",
                        version = tree.version(),
                        interval,
                        "SBMT state tree enabled (16 shards, snapshot+WAL persistent)"
                    );
                    Some(Arc::new(Mutex::new(tree)))
                }
                Err(e) => {
                    warn!(target: "n42::cli", error = %e, "failed to open persistent SBMT; disabling state tree");
                    None
                }
            }
        } else {
            None
        };

        // Twig/QMDB state tree: the default live state commitment sidecar.
        // It remains consensus-breaking in the sense that it does not gate
        // HotStuff finality, but it is the default proof backend now.
        let twig: Option<Arc<Mutex<PersistentTwig>>> = if twig_enabled {
            let snapshot_path = data_dir.join("twig.snapshot");
            let interval = env_parse::<u64>("N42_TWIG_SNAPSHOT_INTERVAL").unwrap_or(1000);
            match PersistentTwig::open(&snapshot_path, interval) {
                Ok(tree) => {
                    warn!(
                        target: "n42::cli",
                        "twig backend enabled; use a fresh data dir/clean genesis when switching from another state tree"
                    );
                    info!(
                        target: "n42::cli",
                        version = tree.version(),
                        interval,
                        "Twig/QMDB state tree enabled (16 shards, snapshot+WAL persistent)"
                    );
                    Some(Arc::new(Mutex::new(tree)))
                }
                Err(e) => {
                    warn!(target: "n42::cli", error = %e, "failed to open persistent twig backend; disabling state tree");
                    None
                }
            }
        } else {
            None
        };

        // ZK proof sidecar: create scheduler if N42_ZK_PROOF=1.
        // N42_ZK_BACKEND: "mock" (default) or "sp1" (requires sp1 feature + guest ELF)
        // N42_ZK_MODE: "mock" (default), "cpu" (real proof, slow)
        let zk_scheduler = if env_bool("N42_ZK_PROOF") {
            let interval: u64 = env_parse("N42_ZK_INTERVAL").unwrap_or(300);
            let backend = std::env::var("N42_ZK_BACKEND").unwrap_or_else(|_| "mock".to_string());
            let prover: Arc<dyn n42_zkproof::ZkProver> = match backend.as_str() {
                #[cfg(feature = "sp1")]
                "sp1" => {
                    let mode_str = std::env::var("N42_ZK_MODE").unwrap_or_else(|_| "mock".to_string());
                    let mode = n42_zkproof::Sp1Mode::from_str_lossy(&mode_str);
                    match n42_zkproof::Sp1Prover::from_env(mode) {
                        Ok(p) => {
                            info!(target: "n42::cli", ?mode, "SP1 prover backend loaded");
                            Arc::new(p)
                        }
                        Err(e) => {
                            warn!(target: "n42::cli", error=%e, "SP1 prover init failed, falling back to mock");
                            Arc::new(MockProver::new())
                        }
                    }
                }
                #[cfg(not(feature = "sp1"))]
                "sp1" => {
                    warn!(
                        target: "n42::cli",
                        "N42_ZK_BACKEND=sp1 but binary was built without --features sp1, falling back to mock"
                    );
                    Arc::new(MockProver::new())
                }
                "mock" => Arc::new(MockProver::new()),
                other => {
                    warn!(
                        target: "n42::cli",
                        backend = other,
                        "unknown ZK backend, falling back to mock"
                    );
                    Arc::new(MockProver::new())
                }
            };
            let backend_name = prover.name().to_string();
            let store = Arc::new(ProofStore::new(1000));
            let zk_state = consensus_state.clone();
            let callback: n42_zkproof::ProofCallback = Arc::new(move |block_number, block_hash| {
                zk_state.update_zk_proof(block_number, block_hash);
            });
            let scheduler = Arc::new(
                ProofScheduler::new(prover, interval, store).with_callback(callback),
            );
            info!(target: "n42::cli", interval, backend = %backend_name, "ZK proof sidecar enabled");
            Some(scheduler)
        } else {
            None
        };

        let rpc_consensus_state = consensus_state.clone();
        let rpc_staking_manager = staking_manager.clone();
        let rpc_zk_scheduler = zk_scheduler.clone();
        let rpc_jmt = jmt.clone();
        let rpc_twig = twig.clone();
        let rpc_qmdb_archive = qmdb_archive;
        let rpc_admin_token = std::env::var("N42_ADMIN_TOKEN").ok();
        let rpc_validator_public_key = my_pubkey.clone();
        // AM39: stored header 0 against the digest of the configuration,
        // after reth opened the datadir and compared the genesis hash, before
        // the engine and the RPC servers start (reth runs this hook between
        // building the components and launching either).
        let stored_genesis_check = profile1
            .clone()
            .map(|config| (builder.config().chain.genesis.clone(), config));
        // A datadir started from a snapshot (CP1 bundle or native snapshot)
        // before the inits recorded the history boundary gets it here,
        // before the engine and RPC start, so state reads at a block number
        // above the snapshot never serve an unchanged key as never written
        // (n42_node::cp1_history). A no-op on a datadir synced from genesis.
        let cp1_history_pivot = cp1_start.map(|(pivot, _)| pivot);
        let native_chain = !profile1_node;
        let void_files = void_at_start.map(|start| {
            void_start::VoidStart {
                start,
                data_dir: data_dir.clone(),
                vote_log_path: vote_log_path.clone(),
                snapshot: snapshot.clone(),
                native_headers: native_header_store.clone(),
                block_journal: block_journal.clone(),
            }
        });
        let handle = builder
            .node(n42_node)
            .on_component_initialized(move |node| {
                // Before the network opens and before anything stored is taken up.
                if let Some(void) = &void_files {
                    void.begin(&node.provider)
                        .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                    node.task_executor
                        .spawn_critical_task("n42-void-views", Box::pin(void_start::watch()));
                }
                if let Some((genesis, config)) = &stored_genesis_check {
                    check_profile1_stored_genesis(&node.provider, genesis, config)?;
                    info!(target: "n42::profile1", "stored header 0 carries the AM39 configDigest");
                }
                if may_vote {
                    n42_node::header_window::check_opened_datadir(
                        &node.provider,
                        checked_window_head,
                    )?;
                }
                {
                    use reth_provider::{DBProvider, DatabaseProviderFactory};
                    let provider_rw = node.provider.database_provider_rw()?;
                    if let Some(start) = n42_node::cp1_history::backfill_history_boundary(
                        &provider_rw,
                        cp1_history_pivot,
                        native_chain,
                    )? {
                        provider_rw.commit()?;
                        info!(
                            target: "n42::node",
                            start,
                            cp1 = cp1_history_pivot.is_some(),
                            "snapshot datadir: state history recorded as starting at the snapshot"
                        );
                    }
                }
                Ok(())
            })
            .extend_rpc_modules(move |ctx| {
                let mut rpc_server = N42RpcServer::new(rpc_consensus_state)
                    .with_validator_public_key(rpc_validator_public_key)
                    .with_staking_manager(rpc_staking_manager);
                if let Some(scheduler) = rpc_zk_scheduler {
                    rpc_server = rpc_server.with_zk_scheduler(scheduler);
                }
                if let Some(ref jmt) = rpc_jmt {
                    rpc_server = rpc_server.with_jmt(Arc::clone(jmt));
                }
                if let Some(ref twig) = rpc_twig {
                    rpc_server = rpc_server.with_twig(Arc::clone(twig));
                }
                if let Some((archive_floor, store)) = rpc_qmdb_archive {
                    rpc_server = rpc_server.with_qmdb_archive(archive_floor, store);
                }
                if let Some(token) = rpc_admin_token {
                    rpc_server = rpc_server.with_admin_token(token);
                }
                ctx.modules.merge_configured(rpc_server.into_rpc())?;
                info!(target: "n42::cli", "N42 RPC namespace registered");
                let genesis = &ctx.config().chain.genesis;
                let pq_tx_valid = n42_chainspec::native::pq_tx_block(genesis)
                    .map_err(|error| eyre::eyre!(error))?
                    .map(|first| {
                        n42_node::p1_admission::pq_tx_valid_from(ctx.provider().clone(), first)
                    });
                let chain_id = genesis.config.chain_id;
                ctx.modules
                    .merge_configured(n42_node::native_rpc::pq_capabilities_module(
                        chain_id,
                        pq_tx_valid,
                    ))?;
                // `eth_getTransactionCount(.., "pending")` from the latest
                // state plus the sender's own pooled transactions, never the
                // locally built pending block (which counts the nonce bumps
                // of pooled authorizations); P1_INCLUDABILITY section 5.1.
                ctx.modules.replace_configured(n42_node::p1_admission::pending_nonce_module(
                    ctx.registry.eth_api().clone(),
                ))?;
                // The rewards of a block are shown as withdrawals with an index of their
                // own in the whole chain.
                if n42_chainspec::profile1::genesis_declares_profile(&ctx.config().chain.genesis) {
                    ctx.modules
                        .replace_configured(n42_node::reward_rpc::block_module(
                            ctx.registry.eth_api().clone(),
                        ))?;
                }
                cp1_hashes.fill_from(ctx.provider(), &cp1_snapshot)?;
                committed_tip.install(
                    ctx.provider().clone(),
                    ctx.registry
                        .reth_methods(std::iter::once(reth_rpc_server_types::RethRpcModule::Eth)),
                    ctx.modules,
                )?;

                // An explorer traces every transaction of a block with
                // `debug_traceTransaction`; reth replays the block's prefix for
                // each one (O(n^2) a block). Answer from one block trace instead
                // (`n42_node::trace_cache`).
                if ctx
                    .modules
                    .module_config()
                    .contains_any(&reth_rpc_server_types::RethRpcModule::Debug)
                {
                    use n42_node::trace_cache::{
                        BlockRef, BlockTraceCache, LocateBlockFn, LocateTxFn, TraceBackend,
                        TraceCacheConfig, TxLocation, trace_fns,
                    };
                    let config = TraceCacheConfig::from_env();
                    if config.max_bytes > 0 {
                        let debug = ctx.registry.debug_api();
                        let provider = ctx.provider().clone();
                        let locate_tx: LocateTxFn = Arc::new(move |hash| {
                            let provider = provider.clone();
                            Box::pin(async move {
                                tokio::task::spawn_blocking(move || {
                                    use reth_provider::{BlockBodyIndicesProvider, TransactionsProvider};
                                    let (_, meta) =
                                        provider.transaction_by_hash_with_meta(hash).ok()??;
                                    let indices =
                                        provider.block_body_indices(meta.block_number).ok()??;
                                    Some(TxLocation {
                                        block_hash: meta.block_hash,
                                        index: meta.index as usize,
                                        block_txs: indices.tx_count as usize,
                                    })
                                })
                                .await
                                .ok()
                                .flatten()
                            })
                        });
                        let provider = ctx.provider().clone();
                        let locate_block: LocateBlockFn = Arc::new(move |block| {
                            let provider = provider.clone();
                            Box::pin(async move {
                                tokio::task::spawn_blocking(move || {
                                    use reth_provider::BlockBodyIndicesProvider;
                                    let (hash, number) = match block {
                                        BlockRef::Hash(hash) => {
                                            (hash, provider.block_number(hash).ok()??)
                                        }
                                        BlockRef::Number(number) => {
                                            (provider.block_hash(number).ok()??, number)
                                        }
                                    };
                                    let indices = provider.block_body_indices(number).ok()??;
                                    Some((hash, indices.tx_count as usize))
                                })
                                .await
                                .ok()
                                .flatten()
                            })
                        });
                        let (trace_block, trace_block_by_number, trace_tx) =
                            trace_fns(debug, ctx.config().rpc.rpc_max_tracing_requests);
                        let cache = Arc::new(BlockTraceCache::new(
                            config,
                            TraceBackend {
                                locate_tx,
                                locate_block,
                                trace_block,
                                trace_block_by_number,
                                trace_tx,
                            },
                        ));
                        ctx.modules.replace_configured(cache.into_rpc())?;
                        info!(
                            target: "n42::cli",
                            max_mb = config.max_bytes / (1024 * 1024),
                            min_block_txs = config.min_block_txs,
                            "debug_traceTransaction answered from block traces (N42_TRACE_BLOCK_CACHE_MB=0 turns it off)"
                        );
                    }
                }
                Ok(())
            })
            .on_node_started(move |full_node| {
                let task_executor = full_node.task_executor.clone();
                if let Some(store) = native_header_store.clone() {
                    spawn_native_header_persister(store, full_node.provider.clone(), &task_executor);
                }
                let beacon_engine_handle = full_node.add_ons_handle.beacon_engine_handle.clone();
                let payload_builder_handle = full_node.payload_builder_handle.clone();

                // Determine canonical chain head for fork_choice_updated.
                // On first start this is genesis; after restart it's the latest committed block.
                let genesis_hash = full_node
                    .provider
                    .block_hash(0)
                    .ok()
                    .flatten()
                    .unwrap_or_default();

                {
                    // Canonical blocks leave the in-memory state once persisted.
                    let provider = full_node.provider.clone();
                    n42_node::memory_watch::set_backlog_source(move || {
                        let mut backlog = n42_node::memory_watch::Backlog::default();
                        if let Some(head) = provider.canonical_in_memory_state().head_state() {
                            for state in head.chain() {
                                backlog.blocks += 1;
                                backlog.transactions += state
                                    .block_ref()
                                    .recovered_block()
                                    .body()
                                    .transactions
                                    .len() as u64;
                            }
                        }
                        backlog
                    });
                }
                {
                    // All memtables, the flushed ones RocksDB still holds included.
                    use reth_provider::RocksDBProviderFactory;
                    let rocksdb = full_node.provider.rocksdb_provider();
                    n42_node::memory_watch::set_rocksdb_source(move || {
                        let usage = rocksdb.memtable_usage();
                        n42_node::memory_watch::RocksdbMemtables {
                            all: usage.all_bytes,
                            unflushed: usage.unflushed_bytes,
                        }
                    });
                }
                let best_block_number = full_node.provider.best_block_number().unwrap_or(0);
                let head_block_hash = {
                    if best_block_number > 0 {
                        let hash = full_node
                            .provider
                            .block_hash(best_block_number)
                            .ok()
                            .flatten()
                            .unwrap_or(genesis_hash);
                        info!(
                            target: "n42::cli",
                            best_block = best_block_number,
                            %hash,
                            "using canonical chain head as head_block_hash"
                        );
                        hash
                    } else {
                        genesis_hash
                    }
                };

                if let Some((base_block_number, base_block_hash, base_root)) = qmdb_execution_base
                    && (best_block_number != base_block_number ||
                        head_block_hash != base_block_hash)
                {
                    let persisted_root = qmdb_execution_store
                        .as_ref()
                        .map(|store| store.root_for(head_block_hash))
                        .transpose()?
                        .flatten();
                    if trusted_state_root_base.is_some() {
                        // No local lineage exists in trusted mode; the base
                        // must still be canonical below the persisted head.
                        let base_is_canonical = best_block_number >= base_block_number
                            && full_node
                                .provider
                                .block_hash(base_block_number)?
                                .is_some_and(|hash| hash == base_block_hash);
                        if !base_is_canonical {
                            return Err(eyre::eyre!(
                                "trusted execution base is block {} ({}) but local Reth head is block {} ({}) and does not build on it",
                                base_block_number,
                                base_block_hash,
                                best_block_number,
                                head_block_hash,
                            ));
                        }
                        info!(
                            target: "n42::cli",
                            best_block = best_block_number,
                            %head_block_hash,
                            base_block = base_block_number,
                            "resuming trusted-root execution above the checkpoint base"
                        );
                    } else if persisted_root.is_none() {
                        return Err(eyre::eyre!(
                            "QMDB execution base is block {} ({}, root {}) but local Reth head is block {} ({}) and has no authenticated persisted QMDB lineage",
                            base_block_number,
                            base_block_hash,
                            base_root,
                            best_block_number,
                            head_block_hash,
                        ));
                    }
                    info!(
                        target: "n42::cli",
                        best_block = best_block_number,
                        %head_block_hash,
                        qmdb_root = %persisted_root.unwrap_or_default(),
                        "restored authenticated QMDB lineage for canonical Reth head"
                    );
                }

                // CP1: a node `n42-init-snapshot` started at a committed
                // pivot has no consensus snapshot until it first persists
                // one; it starts fresh there (AM43 still governs its votes).
                let cp1_fresh_start = cp1_start.is_some_and(|(number, hash)| {
                    best_block_number == number && head_block_hash == hash
                });
                if cp1_fresh_start && snapshot.is_none() {
                    info!(
                        target: "n42::profile1",
                        best_block = best_block_number,
                        %head_block_hash,
                        "CP1 start at the pivot without a consensus snapshot"
                    );
                }
                if best_block_number > 0 && snapshot.is_none() && !cp1_fresh_start {
                    return Err(eyre::eyre!(
                        "refusing to start consensus on reth block {best_block_number} without a valid consensus snapshot"
                    ));
                }

                // A bundle-backed observer or participant begins with an empty Reth database.
                // Authenticate and prepare its complete execution range before
                // any consensus event can release a vote.
                let mut bootstrap_replay_plan = if h2_v4_participant || observer_mode {
                    if let Some((bundle, materialized)) = &bootstrap_bundle {
                        if best_block_number == 0 {
                            let file = File::open(&materialized.finalized_range_path).map_err(
                                |error| {
                                    eyre::eyre!(
                                        "failed to open materialized bootstrap range {}: {error}",
                                        materialized.finalized_range_path.display()
                                    )
                                },
                            )?;
                            let range = decode_finalized_range_stream(
                                BufReader::new(file),
                                full_node.provider.chain_spec().chain().id(),
                                bundle.payload.genesis_hash,
                            )?;
                            let verified = range.verification();
                            if verified.from_block != 1
                                || verified.to_block != bundle.payload.checkpoint_block
                                || verified.last_block_hash
                                    != bundle.payload.checkpoint_block_hash
                                || verified.last_state_root != bundle.payload.checkpoint_qmdb_root
                            {
                                return Err(eyre::eyre!(
                                    "bootstrap finalized range does not match its certified checkpoint"
                                ));
                            }
                            let plan = build_replay_execution_plan_with_profile(
                                &range,
                                N42HeaderProfile::Gov5H2,
                            )?;
                            info!(
                                target: "n42::cli",
                                from = verified.from_block,
                                to = verified.to_block,
                                blocks = verified.block_count,
                                head = %verified.last_block_hash,
                                state_root = %verified.last_state_root,
                                "prepared authenticated bundle cold-start replay"
                            );
                            Some(plan)
                        } else {
                            info!(
                                target: "n42::cli",
                                best_block = best_block_number,
                                %head_block_hash,
                                "bundle assets retained; continuing from persisted execution state"
                            );
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut consensus_head_number = bootstrap_replay_plan
                    .as_ref()
                    .map(|plan| plan.verification().to_block)
                    .unwrap_or(best_block_number);
                let mut consensus_head_hash = bootstrap_replay_plan
                    .as_ref()
                    .map(|plan| plan.verification().last_block_hash)
                    .unwrap_or(head_block_hash);

                // A crash after accepting an uncommitted side proposal can
                // leave Reth's persisted canonical marker on that proposal
                // while the consensus snapshot already records a different,
                // execution-validated branch. Prefer the snapshot only when
                // its exact hash is independently retained in the
                // authenticated QMDB lineage, and derive its block number
                // from parent edges rather than guessing from its view.
                let mut persisted_canonical_suffix = std::collections::HashMap::new();
                if bootstrap_replay_plan.is_none()
                    && h2_v4_participant
                    && let (Some(snap), Some(store), Some((base_number, _, _))) = (
                        snapshot.as_ref(),
                        qmdb_execution_store.as_ref(),
                        qmdb_execution_base,
                    )
                    && snap.execution_validated_head_hash != B256::ZERO
                    && snap.execution_validated_head_hash != consensus_head_hash
                {
                    let mut candidate = snap.execution_validated_head_hash;
                    while let Some(distance) = store.distance_from_base(candidate)? {
                        let candidate_number = base_number
                            .checked_add(distance as u64)
                            .ok_or_else(|| eyre::eyre!("QMDB recovery block number overflow"))?;
                        let is_persisted_canonical = full_node
                            .provider
                            .block_hash(candidate_number)?
                            .is_some_and(|hash| hash == candidate);
                        if is_persisted_canonical {
                            warn!(
                                target: "n42::cli",
                                persisted_canonical_number = consensus_head_number,
                                persisted_canonical_hash = %consensus_head_hash,
                                snapshot_number = base_number + store
                                    .distance_from_base(snap.execution_validated_head_hash)?
                                    .unwrap_or_default() as u64,
                                snapshot_hash = %snap.execution_validated_head_hash,
                                recovered_number = candidate_number,
                                recovered_hash = %candidate,
                                "persisted canonical marker differs from the QMDB-proven execution snapshot; starting catch-up from their highest retained common ancestor"
                            );
                            // Reth keeps its persisted blocks above the recovered
                            // head; catch-up must not FCU back to them.
                            let suffix_end = best_block_number
                                .min(candidate_number.saturating_add(PERSISTED_SUFFIX_MAX_BLOCKS));
                            for number in candidate_number + 1..=suffix_end {
                                if let Some(hash) = full_node.provider.block_hash(number)? {
                                    persisted_canonical_suffix.insert(hash, number);
                                }
                            }
                            consensus_head_number = candidate_number;
                            consensus_head_hash = candidate;
                            break;
                        }
                        let Some(parent) = store.parent_for(candidate)? else {
                            break;
                        };
                        candidate = parent;
                    }
                }

                if let Some(ref jmt) = jmt {
                    let mut tree = jmt.lock().unwrap_or_else(|e| {
                        warn!(target: "n42::cli", "SBMT mutex poisoned during genesis seed, recovering state");
                        e.into_inner()
                    });

                    // F6: seed genesis only on a truly fresh start.
                    // `restored_from_disk` guards the append-slot idempotency
                    // trap — genesis seeding does not bump the version, so a
                    // restart before the first block commits would otherwise
                    // reseed on top of restored state and diverge the
                    // (append-ordered) root from every un-restarted node.
                    if tree.version() == 0 && !tree.restored_from_disk() {
                        // Fresh start (no snapshot/WAL restored it): seed genesis alloc.
                        let chain_spec = full_node.provider.chain_spec();
                        let alloc_len = chain_spec.genesis.alloc.len();
                        for (address, account) in &chain_spec.genesis.alloc {
                            let code_hash = account
                                .code
                                .as_ref()
                                .filter(|code| !code.is_empty())
                                .map(|code| keccak256(code.as_ref()))
                                .unwrap_or(EMPTY_CODE_HASH);
                            let storage = account
                                .storage_slots()
                                .map(|(slot, value)| (U256::from_be_bytes(slot.0), value));

                            tree.inner_mut().seed_genesis_account(
                                *address,
                                account.balance,
                                account.nonce.unwrap_or_default(),
                                code_hash,
                                storage,
                            );
                        }

                        tree.flush().map_err(|error| {
                            eyre::eyre!(
                                "failed to persist genesis SBMT snapshot; refusing to start: {error}"
                            )
                        })?;

                        let version = tree.version();
                        let root = tree.root_hash();
                        consensus_state.update_jmt_root(version, root);
                        info!(
                            target: "n42::cli",
                            version,
                            %root,
                            accounts = alloc_len,
                            "SBMT seeded from genesis alloc"
                        );
                    } else {
                        // Restored from snapshot + WAL — publish the recovered root.
                        let version = tree.version();
                        let root = tree.root_hash();
                        consensus_state.update_jmt_root(version, root);
                        info!(
                            target: "n42::cli",
                            version,
                            %root,
                            "SBMT restored from snapshot/WAL"
                        );
                    }
                }

                if let Some(ref twig) = twig {
                    let mut tree = twig.lock().unwrap_or_else(|e| {
                        warn!(target: "n42::cli", "Twig mutex poisoned during genesis seed, recovering state");
                        e.into_inner()
                    });

                    // F6: seed genesis only on a truly fresh start.
                    // `restored_from_disk` guards the append-slot idempotency
                    // trap — genesis seeding does not bump the version, so a
                    // restart before the first block commits would otherwise
                    // reseed on top of restored state and diverge the
                    // (append-ordered) root from every un-restarted node.
                    if tree.version() == 0 && !tree.restored_from_disk() {
                        let chain_spec = full_node.provider.chain_spec();
                        let alloc_len = chain_spec.genesis.alloc.len();
                        for (address, account) in &chain_spec.genesis.alloc {
                            let code_hash = account
                                .code
                                .as_ref()
                                .filter(|code| !code.is_empty())
                                .map(|code| keccak256(code.as_ref()))
                                .unwrap_or(EMPTY_CODE_HASH);
                            let storage = account
                                .storage_slots()
                                .map(|(slot, value)| (U256::from_be_bytes(slot.0), value));

                            tree.inner_mut().seed_genesis_account(
                                *address,
                                account.balance,
                                account.nonce.unwrap_or_default(),
                                code_hash,
                                storage,
                            );
                        }

                        tree.flush().map_err(|error| {
                            eyre::eyre!(
                                "failed to persist genesis Twig snapshot; refusing to start: {error}"
                            )
                        })?;

                        let version = tree.version();
                        let root = tree.root_hash();
                        consensus_state.update_twig_root(version, root);
                        info!(
                            target: "n42::cli",
                            version,
                            %root,
                            accounts = alloc_len,
                            "Twig seeded from genesis alloc"
                        );
                    } else {
                        let version = tree.version();
                        let root = tree.root_hash();
                        consensus_state.update_twig_root(version, root);
                        info!(
                            target: "n42::cli",
                            version,
                            %root,
                            "Twig restored from snapshot/WAL"
                        );
                    }
                }

                info!(
                    target: "n42::cli",
                    validator_index = my_index,
                    validator_count = startup_validator_set.len(),
                    %genesis_hash,
                    %head_block_hash,
                    "starting N42 consensus subsystem"
                );

                // ── Observer mode ──────────────────────────────────────
                if observer_mode {
                    info!(target: "n42::cli", "Starting in OBSERVER mode (no consensus participation)");

                    // gov5's QMDB-backed genesis state root can differ from the
                    // local Reth/MPT block-0 root even when both clients load
                    // the same custom-chain JSON. Keep the EL genesis local,
                    // but allow the read-only observer's authenticated H2
                    // domain and fork-digest topic to use gov5's chain identity.
                    let configured_interop_genesis_hash =
                        std::env::var("N42_INTEROP_GENESIS_HASH").ok();
                    let interop_genesis_hash = resolve_observer_genesis_hash(
                        genesis_hash,
                        configured_interop_genesis_hash.as_deref(),
                    )?;
                    if interop_genesis_hash != genesis_hash {
                        info!(
                            target: "n42::cli",
                            local_execution_genesis_hash = %genesis_hash,
                            gov5_interop_genesis_hash = %interop_genesis_hash,
                            "using explicit gov5 chain identity for observer topics and H2 domains"
                        );
                    }

                    let mut qmdb_checkpoint = None;
                    if let Ok(path) = std::env::var("N42_QMDB_BOOTSTRAP") {
                        let expected_block =
                            required_observer_env::<u64>("N42_QMDB_BOOTSTRAP_BLOCK")?;
                        let expected_block_hash = required_observer_env::<B256>(
                            "N42_QMDB_BOOTSTRAP_BLOCK_HASH",
                        )?;
                        let expected_root =
                            required_observer_env::<B256>("N42_QMDB_BOOTSTRAP_ROOT")?;
                        let checkpoint = verify_observer_qmdb_bootstrap(
                            Path::new(&path),
                            full_node.provider.chain_spec().chain().id(),
                            interop_genesis_hash,
                            expected_block,
                            expected_block_hash,
                            expected_root,
                        )?;
                        info!(
                            target: "n42::cli",
                            path,
                            block = checkpoint.block_number,
                            block_hash = %B256::from(checkpoint.block_hash),
                            root = %B256::from(checkpoint.root),
                            slots = checkpoint.next_slot,
                            live = checkpoint.live_count,
                            "verified gov5 replay-v2 QMDB observer bootstrap"
                        );
                        qmdb_checkpoint = Some(checkpoint);
                    }

                    let mut replay_plan = bootstrap_replay_plan.take();
                    if let Ok(path) = std::env::var("N42_FINALIZED_RANGE_BOOTSTRAP") {
                        let checkpoint = qmdb_checkpoint.as_ref().ok_or_else(|| {
                            eyre::eyre!(
                                "N42_QMDB_BOOTSTRAP is required with N42_FINALIZED_RANGE_BOOTSTRAP"
                            )
                        })?;
                        let file = File::open(&path).map_err(|error| {
                            eyre::eyre!("failed to open finalized range {path}: {error}")
                        })?;
                        if env_bool("N42_GOV5_REPLAY_IMPORT") {
                            if qmdb_execution_base.is_none() {
                                return Err(eyre::eyre!(
                                    "N42_GOV5_REPLAY_IMPORT requires N42_GOV5_QMDB_EXECUTION=1"
                                ));
                            }
                            let range = decode_finalized_range_stream(
                                BufReader::new(file),
                                full_node.provider.chain_spec().chain().id(),
                                interop_genesis_hash,
                            )?;
                            ensure_finalized_range_matches_qmdb(
                                range.verification(),
                                checkpoint,
                            )?;
                            let plan = build_replay_execution_plan_with_profile(
                                &range,
                                N42HeaderProfile::Gov5H2,
                            )?;
                            let verified = plan.verification();
                            info!(
                                target: "n42::cli",
                                path,
                                from = verified.from_block,
                                to = verified.to_block,
                                blocks = verified.block_count,
                                transactions = verified.transaction_count,
                                head = %verified.last_block_hash,
                                state_root = %verified.last_state_root,
                                receipts_root = %verified.last_receipts_root,
                                "prepared authenticated gov5 replay-v2 execution plan"
                            );
                            replay_plan = Some(plan);
                        } else {
                            let range = verify_finalized_range_stream(
                                BufReader::new(file),
                                full_node.provider.chain_spec().chain().id(),
                                interop_genesis_hash,
                            )?;
                            ensure_finalized_range_matches_qmdb(&range, checkpoint)?;
                            info!(
                                target: "n42::cli",
                                path,
                                from = range.from_block,
                                to = range.to_block,
                                blocks = range.block_count,
                                transactions = range.transaction_count,
                                head = %range.last_block_hash,
                                state_root = %range.last_state_root,
                                receipts_root = %range.last_receipts_root,
                                "verified gov5 finalized range against QMDB bootstrap"
                            );
                        }
                    }

                    if env_bool("N42_GOV5_REPLAY_IMPORT") && replay_plan.is_none() {
                        return Err(eyre::eyre!(
                            "N42_FINALIZED_RANGE_BOOTSTRAP is required with N42_GOV5_REPLAY_IMPORT"
                        ));
                    }

                    let observer_el: std::sync::Arc<dyn n42_node::el::ExecutionLayer> =
                        std::sync::Arc::new(
                            n42_node::el::RethExecutionLayer::engine_only(beacon_engine_handle)
                                .with_follower_import(follower_import(
                                    full_node.evm_config.clone(),
                                    full_node.provider.clone(),
                                )),
                        );
                    let observer_head = replay_plan
                        .as_ref()
                        .map(|plan| plan.verification().last_block_hash)
                        .unwrap_or(head_block_hash);

                    let (keypair, identity_source) =
                        if let Some(keypair) = load_explicit_p2p_keypair(None)? {
                            (keypair, "configured")
                        } else {
                            (libp2p::identity::Keypair::generate_ed25519(), "random")
                        };
                    let local_peer_id = keypair.public().to_peer_id();
                    info!(
                        target: "n42::cli",
                        %local_peer_id,
                        identity_source,
                        "Observer P2P identity"
                    );

                    let mut transport_config =
                        TransportConfig::for_network_size(startup_validator_set.len() as usize);
                    // Profile 1: V9's router values, G2 topics only (AM34).
                    let profile1_max_block_bytes = n42_chainspec::profile1::profile1_config()
                        .map(|config| config.max_block_bytes);
                    transport_config.profile1_max_block_bytes = profile1_max_block_bytes;
                    transport_config.enable_mdns = env_bool("N42_ENABLE_MDNS");
                    transport_config.enable_kademlia = env_bool("N42_ENABLE_DHT");

                    let swarm = build_interop_observer_swarm(
                        keypair,
                        transport_config,
                        interop_genesis_hash,
                    )
                        .map_err(|e| eyre::eyre!("failed to build observer libp2p swarm: {e}"))?;

                    let chain_id = full_node.provider.chain_spec().chain().id();
                    let (mut net_service, net_handle, _consensus_event_rx, net_event_rx) =
                        match profile1_max_block_bytes {
                            Some(max_block_bytes) => NetworkService::new_profile1_observer(
                                swarm,
                                chain_id,
                                interop_genesis_hash,
                                max_block_bytes,
                            ),
                            None => NetworkService::new_gov5_h2_observer(
                                swarm,
                                chain_id,
                                interop_genesis_hash,
                            ),
                        }
                            .map_err(|e| eyre::eyre!("failed to create observer network service: {e}"))?;
                    net_service.set_gov5_canonical_block_reader(gov5_canonical_block_reader(
                        full_node.provider.clone(),
                    ));

                    let consensus_port: u16 = env_parse("N42_CONSENSUS_PORT").unwrap_or(9400);
                    let listen_addr: libp2p::Multiaddr = format!(
                        "/ip4/{}/udp/{}/quic-v1",
                        n42_listen_ip()?,
                        consensus_port
                    )
                    .parse()
                    .map_err(|e| eyre::eyre!("failed to parse observer listen address: {e}"))?;

                    if let Err(e) = net_service.listen_on(listen_addr.clone()) {
                        warn!(target: "n42::cli", error = %e, %listen_addr, "Failed to listen on consensus P2P address");
                    } else {
                        info!(target: "n42::cli", %listen_addr, "Observer P2P listening");
                    }
                    listen_gov5_tcp(&mut net_service, consensus_port)?;

                    task_executor.spawn_critical_task(
                        "n42-p2p-network",
                        Box::pin(net_service.run()),
                    );

                    connect_trusted_peers(&net_handle);

                    // Register node-side hooks the consensus-service driver calls
                    // back into (ingest virtual-block-credit arming).
                    n42_node::register_consensus_service_hooks();
                    let mut observer = ObserverOrchestrator::new(
                        net_handle,
                        net_event_rx,
                        Arc::clone(&observer_el),
                        observer_head,
                    )
                    .with_validator_set(initial_validator_set.clone())
                    .with_blob_store(std::sync::Arc::new(n42_node::blob_port::DiskBlobStorePort(
                        full_node.pool.blob_store().clone(),
                    )))
                    .with_exec_output_cache(std::sync::Arc::new(
                        n42_node::exec_cache::RethExecutionOutputCache::new(
                            qmdb_execution_store.clone(),
                            full_node.provider.chain_spec(),
                        )
                        .with_peer_outputs(!authoritative_qmdb_execution),
                    ));
                    if let Some(schedule) = epoch_schedule.clone() {
                        observer =
                            observer.with_epoch_schedule(consensus_config.epoch_length, schedule);
                    }
                    if let Some(config) = &profile1 {
                        let head = full_node
                            .provider
                            .header(observer_head)?
                            .map(|header| (observer_head, header));
                        // A10 (design 3.8): an observer restarted at a head
                        // checks the head's child against its own result.
                        if let Some((hash, header)) = &head {
                            n42_consensus::require_head_result(header.number, *hash).map_err(
                                |error| eyre::eyre!("refusing to start: profile 1 observer: {error}"),
                            )?;
                        }
                        let ancestors = head.as_ref().map_or_else(Vec::new, |(_, header)| {
                            profile1_gate_ancestors(&full_node.provider, header.number)
                        });
                        observer = observer.with_profile1_gate(profile1_import_gate(
                            &full_node.provider.chain_spec().genesis,
                            config,
                            head,
                            ancestors,
                        )?);
                    }
                    // E14: safe = the head's parent, finalized = persisted.
                    let observer_fcu_tags =
                        profile1.as_ref().map(|_| profile1_fcu_tags(full_node.provider.clone()));
                    if let Some(tags) = &observer_fcu_tags {
                        observer = observer.with_fcu_tags(tags.clone());
                    }

                    task_executor.spawn_critical_task("n42-observer-orchestrator", Box::pin(async move {
                        if let Some(plan) = replay_plan {
                            match import_authenticated_replay_plan(observer_el.as_ref(), &plan, observer_fcu_tags.as_ref()).await {
                                Ok(imported) => info!(
                                    target: "n42::cli",
                                    %imported,
                                    blocks = plan.verification().block_count,
                                    "authenticated gov5 replay-v2 import completed"
                                ),
                                Err(error) => {
                                    panic!("authenticated gov5 replay-v2 import failed closed: {error}");
                                }
                            }
                        }
                        observer.run().await;
                    }));

                    info!(target: "n42::cli", "Observer node started — authenticated replay bootstrap precedes CL processing");
                    return Ok(());
                }

                // ── Normal consensus mode ──────────────────────────────
                let local_expected_peer_id = resolved_my_index
                    .and_then(|index| configured_validator_peer_ids.get(&index).copied());
                // A follower, or a Profile-1 validator without bindings, has
                // its own identity: N42_P2P_KEY, else random; never a
                // validator's deterministic one.
                let keypair = if follower_mode || profile1_unbound_validator {
                    match load_explicit_p2p_keypair(None)? {
                        Some(keypair) => keypair,
                        None => libp2p::identity::Keypair::generate_ed25519(),
                    }
                } else {
                    resolve_validator_p2p_keypair(my_index, local_expected_peer_id)?
                };
                let local_peer_id = keypair.public().to_peer_id();
                if follower_mode {
                    info!(target: "n42::cli", %local_peer_id, configured = std::env::var_os("N42_P2P_KEY").is_some(), "P2P identity (Profile-1 follower)");
                } else if profile1_unbound_validator {
                    info!(target: "n42::cli", %local_peer_id, configured = std::env::var_os("N42_P2P_KEY").is_some(), "P2P identity (Profile-1 validator without peer bindings)");
                } else if local_expected_peer_id.is_some() {
                    info!(target: "n42::cli", %local_peer_id, "P2P identity (configured)");
                } else {
                    info!(target: "n42::cli", %local_peer_id, "P2P identity (legacy deterministic fallback)");
                }

                let mut transport_config =
                    TransportConfig::for_network_size(startup_validator_set.len() as usize);
                // Profile 1: gov5's GossipSub values and the size cap after
                // maxBlockBytes (G4, B15, vector V9); G2 topics only (AM34).
                let profile1_max_block_bytes = n42_chainspec::profile1::profile1_config()
                    .map(|config| config.max_block_bytes);
                transport_config.profile1_max_block_bytes = profile1_max_block_bytes;
                // AM41: refused (and logged) unless built with `test-hooks`
                // and off the production chain.
                let gossip_oversize = n42_network::test_hooks::gossip_oversize_from_env(
                    full_node.provider.chain_spec().chain().id(),
                );
                #[cfg(feature = "test-hooks")]
                if gossip_oversize.is_some()
                    && let Some(max_block_bytes) = profile1_max_block_bytes
                {
                    transport_config.test_gossip_max_transmit = Some(
                        4 * n42_network::gossipsub::profile1::max_gossip_wire_size(
                            usize::try_from(max_block_bytes).unwrap_or(usize::MAX / 8),
                        ),
                    );
                }
                transport_config.enable_mdns = env_bool("N42_ENABLE_MDNS");
                transport_config.enable_kademlia = env_bool("N42_ENABLE_DHT");
                if transport_config.enable_mdns {
                    info!(target: "n42::cli", "mDNS peer discovery enabled");
                }
                if transport_config.enable_kademlia {
                    info!(target: "n42::cli", "Kademlia DHT peer discovery enabled");
                }

                let interop_genesis_hash = resolve_observer_genesis_hash(
                    genesis_hash,
                    std::env::var("N42_INTEROP_GENESIS_HASH").ok().as_deref(),
                )?;
                // Flood ruling phase 1: a Profile-1 validator accepts and dials
                // only the configured peer ids. Relays, followers and other
                // profiles run without the list.
                // The same role decision as the consensus_msg member flag.
                let profile1_validator = consensus_msg_member(
                    profile1_max_block_bytes.is_some(),
                    observer_mode,
                    follower_mode,
                );
                let peer_allowlist = n42_network::peer_allowlist::PeerAllowlist::from_env()
                    .map_err(|e| eyre::eyre!("peer allowlist: {e}"))?;
                let allowlist_gate = allowlist_gate(
                    profile1_validator,
                    peer_allowlist.is_empty(),
                    std::env::var_os("N42_P2P_KEY").is_some(),
                    env_bool("N42_PEER_ALLOWLIST_OFF"),
                )?;
                let allowlist_on = allowlist_gate == AllowlistGate::On;
                match allowlist_gate {
                    AllowlistGate::On => {
                        let allowed = peer_allowlist.allowed(&local_peer_id);
                        let dialed: std::collections::HashSet<_> =
                            trusted_peer_ids().into_iter().collect();
                        for peer in &dialed {
                            if !allowed.contains(peer) {
                                error!(target: "n42::net::allowlist", %peer,
                                    "N42_TRUSTED_PEERS names a peer the allowlist refuses; it will not be dialed");
                            }
                        }
                        // Second review point 2: an omitted or unreachable
                        // member is loud at start.
                        let validator_count = startup_validator_set.len();
                        for finding in peer_allowlist.start_findings(
                            &local_peer_id,
                            validator_count,
                            &expected_validator_peer_ids,
                            &dialed,
                        ) {
                            use n42_network::peer_allowlist::StartFinding;
                            match finding {
                                StartFinding::IndexWithoutEntry(index) => error!(
                                    target: "n42::net::allowlist", validator_index = index,
                                    "validator has no entry in the peer allowlist: it is refused"),
                                StartFinding::IndexMismatch { index, listed, expected } => error!(
                                    target: "n42::net::allowlist", validator_index = index, %listed, %expected,
                                    "allowlist entry differs from the validator's configured peer id"),
                                StartFinding::MemberWithoutAddress { peer, index } => error!(
                                    target: "n42::net::allowlist", %peer,
                                    validator_index = index.map_or_else(|| "-".to_string(), |i| i.to_string()),
                                    "allowlist member has no dial address in N42_TRUSTED_PEERS"),
                            }
                        }
                        // Discovery would only learn peers the list refuses.
                        if transport_config.enable_mdns || transport_config.enable_kademlia {
                            warn!(target: "n42::net::allowlist",
                                "mDNS/DHT discovery switched off: the peer allowlist is on");
                        }
                        transport_config.enable_mdns = false;
                        transport_config.enable_kademlia = false;
                        info!(target: "n42::net::allowlist",
                            members = peer_allowlist.members.len(), extra = peer_allowlist.extra.len(),
                            "peer allowlist configured");
                        transport_config.peer_allowlist = Some(allowed);
                    }
                    AllowlistGate::Ignored => warn!(target: "n42::net::allowlist",
                        "peer allowlist set on a node that is not a Profile-1 validator; ignored"),
                    AllowlistGate::Off => {}
                }
                // AM42: the receiver's backstop follows the swarm's own limit.
                let max_established_total = transport_config.max_established_total;
                let swarm = if follower_mode {
                    // No validator index in Identify: the follower is not in the set.
                    build_interop_observer_swarm(keypair, transport_config, interop_genesis_hash)
                } else if h2_v4_participant {
                    build_interop_participant_swarm(
                        keypair,
                        transport_config,
                        my_index,
                        interop_genesis_hash,
                    )
                } else {
                    build_swarm_with_validator_index(
                        keypair,
                        transport_config,
                        Some(my_index),
                        genesis_hash,
                    )
                }
                .map_err(|e| eyre::eyre!("failed to build consensus libp2p swarm: {e}"))?;

                let (mut net_service, net_handle, consensus_event_rx, net_event_rx) =
                    if let Some(max_block_bytes) = profile1_max_block_bytes {
                        NetworkService::new_profile1_participant(
                            swarm,
                            expected_validator_peer_ids.clone(),
                            allow_deterministic_validator_peers,
                            full_node.provider.chain_spec().chain().id(),
                            interop_genesis_hash,
                            max_block_bytes,
                        )
                    } else if h2_v4_participant {
                        NetworkService::new_gov5_h2_participant(
                            swarm,
                            expected_validator_peer_ids.clone(),
                            allow_deterministic_validator_peers,
                            full_node.provider.chain_spec().chain().id(),
                            interop_genesis_hash,
                        )
                    } else {
                        NetworkService::new_with_expected_validator_peer_ids(
                            swarm,
                            expected_validator_peer_ids.clone(),
                            allow_deterministic_validator_peers,
                        )
                    }
                        .map_err(|e| eyre::eyre!("failed to create consensus network service: {e}"))?;
                net_service.set_consensus_msg_peer_limit(max_established_total);
                if profile1_validator {
                    net_service.set_peer_allowlist_watch(
                        n42_network::peer_allowlist::AllowlistWatch::new(
                            &peer_allowlist,
                            &local_peer_id,
                            std::time::Instant::now(),
                        ),
                    );
                }
                // AM42: a validator answers 2 ("not accepted now") until its
                // consensus loop is up; a follower or observer never serves.
                net_service.set_consensus_msg_member(consensus_msg_member(
                    profile1_node,
                    observer_mode,
                    follower_mode,
                ));
                #[cfg(feature = "test-hooks")]
                if let Some(hook) = gossip_oversize {
                    net_service.arm_gossip_oversize(hook.at);
                }
                #[cfg(not(feature = "test-hooks"))]
                let _ = gossip_oversize;
                if h2_v4_participant {
                    let mut reader = gov5_committed_block_reader(
                        full_node.provider.clone(),
                        snapshot
                            .as_ref()
                            .map(|snapshot| snapshot.last_committed_qc.block_hash)
                            .filter(|hash| !hash.is_zero()),
                    )?;
                    if let Some(journal) = block_journal.clone() {
                        let bodies = Arc::new(
                            n42_consensus_service::journal_bodies::JournalBodies::new(journal),
                        );
                        let held = Arc::clone(&bodies);
                        reader = reader
                            .with_kept_body(move |whose, hash| bodies.body(whose, hash))
                            .with_held_body(move |hash| held.held(hash));
                    }
                    net_service.set_gov5_canonical_block_reader(reader);
                }
                if profile1_unbound_validator
                    || (follower_mode
                        && expected_validator_peer_ids.is_empty()
                        && !allow_deterministic_validator_peers)
                {
                    net_service
                        .trust_signed_messages_without_peer_bindings()
                        .map_err(|e| eyre::eyre!("Profile-1 unbound validator network: {e}"))?;
                }

                let engine_marks =
                    std::sync::Arc::new(n42_network::message_checks::EngineMarks::default());
                // Known before the engine is built: at view 0 all that comes
                // meanwhile would be of views too far ahead.
                if let Some(snapshot) = &snapshot {
                    engine_marks.set(snapshot.current_view, snapshot.locked_qc.view);
                }
                // Until the engine says whether it abstains; a start with a full
                // vote record does not.
                engine_marks.set_abstaining(
                    resolved_my_index.filter(|_| !journal_state.rules_out_abstention()),
                );
                if profile1_max_block_bytes.is_some() && h2_v4_participant {
                    use n42_consensus_service::message_verifier::{MemberSets, SetVerifier};
                    // Profile 1 refuses an epoch schedule: one set for every view.
                    let verifier = std::sync::Arc::new(SetVerifier::new(MemberSets::fixed(
                        startup_validator_set.clone(),
                        consensus_config.epoch_length,
                    )));
                    if let Some(config) = n42_chainspec::profile1::profile1_config() {
                        net_service.judge_blocks(config.gas_limit, verifier.clone());
                        net_service.note_committed_view(stored_view::stored_commit_view(
                            &vote_log_path,
                            snapshot.as_ref(),
                        ));
                    }
                    let members = if allowlist_on {
                        // The operator's own relays too: slowed, never cut.
                        peer_allowlist.allowed(&local_peer_id)
                    } else {
                        Default::default()
                    };
                    net_service
                        .check_messages(
                            verifier,
                            engine_marks.clone(),
                            members,
                            n42_network::message_checks::QueueCaps::default(),
                        )
                        .map_err(|e| eyre::eyre!("checks of consensus messages: {e}"))?;
                }

                let consensus_port: u16 = env_parse("N42_CONSENSUS_PORT").unwrap_or(9400);
                let listen_addr: libp2p::Multiaddr = format!(
                    "/ip4/{}/udp/{}/quic-v1",
                    n42_listen_ip()?,
                    consensus_port
                )
                .parse()
                .map_err(|e| eyre::eyre!("failed to parse consensus listen address: {e}"))?;

                if let Err(e) = net_service.listen_on(listen_addr.clone()) {
                    warn!(target: "n42::cli", error = %e, %listen_addr, "Failed to listen on consensus p2p address");
                } else {
                    info!(target: "n42::cli", %listen_addr, "Consensus P2P listening");
                }
                if h2_v4_participant {
                    listen_gov5_tcp(&mut net_service, consensus_port)?;
                }

                task_executor.spawn_critical_task(
                    "n42-p2p-network",
                    Box::pin(net_service.run()),
                );

                connect_trusted_peers(&net_handle);

                // Normal mode: connect to higher-index only (i < j avoids duplicate connections).
                // Joining mode (key not in initial set): connect to ALL existing validators
                // since no existing node will initiate a connection to us.
                let val_count = startup_validator_set.len() as u32;
                if follower_mode || profile1_unbound_validator {
                    // The validators' addresses and PeerIds are not derivable
                    // from this node's ports or index: dial N42_TRUSTED_PEERS only.
                    if std::env::var("N42_TRUSTED_PEERS").map_or(true, |peers| peers.trim().is_empty()) {
                        warn!(target: "n42::cli", "Profile-1 node without N42_TRUSTED_PEERS: it only learns of blocks from peers that dial it");
                    }
                } else if !env_bool("N42_NO_AUTO_CONNECT") && val_count > 1 {
                    let base_port = consensus_port.saturating_sub(my_index as u16);
                    let connect_range = if resolved_my_index.is_none() {
                        0..val_count
                    } else {
                        (my_index + 1)..val_count
                    };
                    let mode = if resolved_my_index.is_none() { "all (joining)" } else { "higher-index" };
                    info!(
                        target: "n42::cli",
                        base_port, val_count, my_index, mode,
                        "auto-connecting to validators"
                    );
                    for j in connect_range {
                        let peer_id = if let Some(peer_id) = expected_validator_peer_ids.get(&j) {
                            *peer_id
                        } else {
                            n42_network::deterministic_validator_peer_id(j)?
                        };
                        let peer_port = base_port + j as u16;
                        let peer_addr: libp2p::Multiaddr = match format!(
                            "/ip4/127.0.0.1/udp/{}/quic-v1/p2p/{}",
                            peer_port, peer_id
                        )
                        .parse()
                        {
                            Ok(addr) => addr,
                            Err(error) => {
                                warn!(target: "n42::cli", error = %error, validator = j, "failed to build auto-connect multiaddr");
                                continue;
                            }
                        };

                        if let Err(e) = net_handle.dial(peer_addr.clone()) {
                            warn!(target: "n42::cli", error = %e, validator = j, "failed to auto-dial validator");
                        } else {
                            info!(target: "n42::cli", validator = j, %peer_id, port = peer_port, "auto-dialing validator");
                        }
                        if let Err(e) = net_handle.register_peer(peer_id, vec![peer_addr], true) {
                            warn!(target: "n42::cli", error = %e, validator = j, "failed to register for reconnection");
                        }
                    }
                }

                let shard_count = env_parse("N42_STARHUB_SHARDS").unwrap_or(1);
                let low_mem = env_bool("N42_LOW_MEMORY");
                let max_conns_per_shard: usize = env_parse("N42_STARHUB_MAX_CONNS")
                    .unwrap_or(if low_mem { 100 } else { 10_000 });

                // Profile 1: N42_STARHUB_PORT=0 switches the mobile hub off.
                // No shard is created, so no QUIC socket is bound and no
                // certificate is written; the mobile tasks below still run and
                // see a hub with no phones.
                let hub_off = starhub_disabled(profile1_node, starhub_port)
                    || starhub_off_behind_allowlist(
                        allowlist_on,
                        std::env::var_os("N42_STARHUB_PORT").is_some(),
                    );
                if allowlist_on && !hub_off {
                    error!(target: "n42::net::allowlist", port = starhub_port,
                        "public endpoint on a validator: the mobile StarHub accepts any phone beside the peer allowlist (phones belong on relays)");
                } else if allowlist_on && starhub_port != 0 {
                    info!(target: "n42::cli",
                        "mobile StarHub off: the peer allowlist is on and N42_STARHUB_PORT is not set");
                }
                let (star_hub_handle, hub_event_rx) = if hub_off {
                    info!(target: "n42::cli", "mobile StarHub disabled (N42_STARHUB_PORT=0): no listener bound");
                    ShardedStarHub::disabled()
                } else {
                    let (sharded_hub, star_hub_handle, hub_event_rx) =
                        ShardedStarHub::new(ShardedStarHubConfig {
                            bind_ip: n42_listen_ip()?.into(),
                            base_port: starhub_port,
                            shard_count,
                            max_connections_per_shard: max_conns_per_shard,
                            cert_dir: Some(data_dir.join("certs")),
                            ..Default::default()
                        }).map_err(|e| eyre::eyre!("failed to create ShardedStarHub: {e}"))?;

                    info!(
                        target: "n42::cli",
                        base_port = starhub_port,
                        shard_count,
                        ports = ?sharded_hub.ports(),
                        "Starting mobile verification StarHub (sharded)"
                    );

                    task_executor.spawn_critical_task(
                        "n42-starhub",
                        Box::pin(async move {
                            if let Err(e) = sharded_hub.run().await {
                                tracing::error!(error = %e, "ShardedStarHub exited with error");
                            }
                        }),
                    );
                    (star_hub_handle, hub_event_rx)
                };

                let reward_epoch_blocks = env_parse("N42_REWARD_EPOCH_BLOCKS").unwrap_or(21600); // 24h at 4s
                let daily_base_reward_gwei = env_parse("N42_DAILY_BASE_REWARD_GWEI").unwrap_or(100_000_000); // 0.1 N42
                let reward_curve_k: f64 = env_parse("N42_REWARD_CURVE_K").unwrap_or(4.0);
                let max_rewards_per_block = env_parse("N42_MAX_REWARDS_PER_BLOCK").unwrap_or(32);
                let unstaked_reward_ratio: f64 = env_parse("N42_UNSTAKED_REWARD_RATIO").unwrap_or(0.1);

                if reward_epoch_blocks == 0 {
                    eprintln!("ERROR: N42_REWARD_EPOCH_BLOCKS must be > 0");
                    std::process::exit(1);
                }
                if reward_curve_k <= 0.0 || !reward_curve_k.is_finite() {
                    eprintln!("ERROR: N42_REWARD_CURVE_K must be a positive finite number, got {reward_curve_k}");
                    std::process::exit(1);
                }
                if max_rewards_per_block == 0 {
                    eprintln!("ERROR: N42_MAX_REWARDS_PER_BLOCK must be > 0");
                    std::process::exit(1);
                }
                if !(0.0..=1.0).contains(&unstaked_reward_ratio) || !unstaked_reward_ratio.is_finite() {
                    eprintln!("ERROR: N42_UNSTAKED_REWARD_RATIO must be between 0.0 and 1.0, got {unstaked_reward_ratio}");
                    std::process::exit(1);
                }

                let reward_manager = Arc::new(Mutex::new(MobileRewardManager::new(
                    reward_epoch_blocks,
                    daily_base_reward_gwei,
                    reward_curve_k,
                    max_rewards_per_block,
                    unstaked_reward_ratio,
                )));

                info!(
                    target: "n42::cli",
                    epoch_blocks = reward_epoch_blocks,
                    daily_base_reward_gwei,
                    curve_k = reward_curve_k,
                    max_per_block = max_rewards_per_block,
                    unstaked_reward_ratio,
                    "mobile reward manager configured (logarithmic curve, tiered rewards)"
                );

                let (attest_tx, mut attest_rx) = mpsc::channel(256);
                let (attest_progress_tx, mut attest_progress_rx) = mpsc::channel(256);
                let (phone_connected_tx, phone_connected_rx) = mpsc::channel(128);
                let (reward_attest_tx, mut reward_attest_rx) = mpsc::channel(1024);
                let (dispatched_block_tx, dispatched_block_rx) = mpsc::channel(128);

                let attestation_store_path = data_dir.join("attestation_store.json");
                let attestation_store = Arc::new(Mutex::new(
                    AttestationStore::new(attestation_store_path)
                        .map_err(|e| eyre::eyre!("failed to initialize attestation store: {e}"))?,
                ));

                let mobile_bridge = MobileVerificationBridge::new(
                    hub_event_rx,
                    configured_min_mobile_verifiers(),
                    1000,
                )
                    .with_attestation_tx(attest_tx)
                    .with_attestation_progress_tx(attest_progress_tx)
                    .with_phone_connected_tx(phone_connected_tx)
                    .with_consensus_state(consensus_state.clone())
                    .with_reward_tx(reward_attest_tx)
                    .with_staking_manager(staking_manager.clone())
                    .with_attestation_store(attestation_store.clone())
                    .with_dispatched_block_rx(dispatched_block_rx);

                task_executor.spawn_critical_task("n42-mobile-bridge", Box::pin(mobile_bridge.run()));

                let reward_mgr_tracker = reward_manager.clone();
                task_executor.spawn_critical_task(
                    "n42-reward-tracker",
                    Box::pin(async move {
                        while let Some(pubkey) = reward_attest_rx.recv().await {
                            let mut mgr = reward_mgr_tracker.lock().unwrap_or_else(|e| {
                                warn!(target: "n42::mobile", "reward manager mutex poisoned, recovering state");
                                e.into_inner()
                            });
                            mgr.record_attestation(&pubkey);
                        }
                    }),
                );

                let attestation_state = consensus_state.clone();
                let evidence_store_for_mobile = evidence_store.clone();
                task_executor.spawn_critical_task(
                    "n42-attestation-logger",
                    Box::pin(async move {
                        while let Some(event) = attest_rx.recv().await {
                            info!(
                                target: "n42::mobile",
                                block_number = event.block_number,
                                %event.block_hash,
                                valid_count = event.valid_count,
                                "block reached mobile attestation threshold"
                            );
                            attestation_state.record_attestation(
                                event.block_hash,
                                event.block_number,
                                event.valid_count,
                            );
                            if let Some(ref evidence_store) = evidence_store_for_mobile {
                                spawn_mobile_evidence_writeback(
                                    Arc::clone(evidence_store),
                                    event,
                                );
                            }
                        }
                    }),
                );

                task_executor.spawn_critical_task(
                    "n42-attestation-progress",
                    Box::pin(async move {
                        while let Some(event) = attest_progress_rx.recv().await {
                            debug!(
                                target: "n42::mobile",
                                block_number = event.block_number,
                                %event.block_hash,
                                valid_count = event.valid_count,
                                threshold = event.threshold,
                                reached = event.valid_count >= event.threshold,
                                receipts_root = %alloy_primitives::B256::from(event.receipts_root),
                                "mobile attestation progress"
                            );
                        }
                    }),
                );

                let (mobile_packet_tx, mobile_packet_rx) = mpsc::channel(128);
                task_executor.spawn_critical_task(
                    "n42-mobile-packet",
                    Box::pin(mobile_packet_loop(
                        mobile_packet_rx,
                        full_node.provider.clone(),
                        full_node.provider.chain_spec(),
                        star_hub_handle.clone(),
                        Arc::clone(&twig_sidecar_healthy),
                        phone_connected_rx,
                        Some(dispatched_block_tx),
                    )),
                );
                info!(target: "n42::cli", "Mobile packet generation loop started");

                let (output_tx, output_rx) = mpsc::channel(if low_mem { 64 } else { 1024 });

                let mut restored_block_count: u64 = 0;
                let mut consensus_engine = if let Some(snapshot) = snapshot.clone() {
                    restored_block_count = snapshot.committed_block_count;
                    info!(
                        target: "n42::cli",
                        view = snapshot.current_view,
                        locked_qc_view = snapshot.locked_qc.view,
                        last_committed_view = snapshot.last_committed_qc.view,
                        committed_block_count = snapshot.committed_block_count,
                        "recovered consensus state from snapshot"
                    );
                    let mut epoch_manager = build_epoch_manager(
                        &initial_validator_set,
                        &initial_validator_infos,
                        consensus_config.epoch_length,
                        consensus_config.max_historical_epochs,
                        epoch_schedule.as_ref(),
                        Some(snapshot.current_view),
                        snapshot.current_epoch_validators.as_ref(),
                    )?;
                    if let Some((target_epoch, ref validators, f)) =
                        snapshot.scheduled_epoch_transition
                    {
                        let expected_epoch = epoch_manager.current_epoch() + 1;
                        let legacy_snapshot_epoch = snapshot
                            .current_epoch_validators
                            .as_ref()
                            .map(|(epoch, _, _)| *epoch);
                        let legacy_retarget = target_epoch != expected_epoch
                            && legacy_snapshot_epoch.is_some_and(|epoch| {
                                target_epoch == epoch + 1
                                    && epoch < epoch_manager.current_epoch()
                            });
                        if target_epoch != expected_epoch && !legacy_retarget {
                            warn!(
                                target: "n42::cli",
                                target_epoch,
                                expected_epoch,
                                "discarding staged epoch transition from snapshot with mismatched target epoch"
                            );
                        } else if let Err(error) = epoch_manager.stage_next_epoch(validators, f) {
                            warn!(
                                target: "n42::cli",
                                target_epoch,
                                error = %error,
                                "discarding invalid staged epoch transition from snapshot"
                            );
                        } else {
                            if legacy_retarget {
                                warn!(
                                    target: "n42::cli",
                                    snapshot_target_epoch = target_epoch,
                                    migrated_target_epoch = expected_epoch,
                                    "retargeted legacy staged epoch transition to the next view-range epoch"
                                );
                            }
                            info!(
                                target: "n42::cli",
                                target_epoch = expected_epoch,
                                new_validators = validators.len(),
                                "restored staged epoch transition from snapshot"
                            );
                        }
                    }
                    // Take the maximum of snapshot and disk: the disk vote_log
                    // may be ahead if the snapshot was written before the latest
                    // vote, while the snapshot may be ahead on a fresh datadir.
                    let lvv = snapshot.last_voted_view.max(last_voted_view_from_disk);
                    let lcvv = snapshot
                        .last_commit_voted_view
                        .max(last_commit_voted_view_from_disk);
                    // The engine is restored in the snapshot view. AM48 1.5b
                    // (`restore_restart_view`, applied once the signing profile
                    // is set, before the orchestrator runs) then enters the
                    // max of that view, the vote-log watermarks (including the
                    // E7a timeout view), the journalled entry and a
                    // re-verified lock above the view. A restarted leader
                    // still proposes only above its Round-1 watermark and
                    // outside a timed-out view (`may_propose`).
                    let recovered_view = snapshot.current_view;
                    // Lock-journal guard: a lock below the last CommitVote view
                    // (or two lock copies disagreeing at one view) refuses the start.
                    let restored_lock =
                        persistence::restart_lock(snapshot.locked_qc, durable_lock, lcvv)
                            .map_err(|refusal| eyre::eyre!(refusal))?;
                    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
                        my_index,
                        secret_key,
                        epoch_manager,
                        consensus_config.base_timeout_ms,
                        consensus_config.max_timeout_ms,
                        output_tx,
                        recovered_view,
                        restored_lock,
                        snapshot.last_committed_qc,
                        snapshot.consecutive_timeouts,
                        lvv,
                        lcvv,
                        vote_log.clone(),
                    );
                    // AM50 1b: the record's extension applies when its QC is
                    // the restored lock (`restore_restart_view`).
                    if let Some((qc, ext)) = durable_lock_record.clone() {
                        engine.restore_durable_lock_record(qc, ext);
                    }
                    // AM38 item 9: no proposal at or below the persisted
                    // current view; this node may have proposed there before
                    // the restart.
                    engine.set_proposal_floor(snapshot.current_view);
                    // E7a: no Round-1 vote or CommitVote in a view this node
                    // sent a Timeout in before the restart.
                    engine.set_timeout_floor(last_timeout_view_from_disk);
                    engine
                } else {
                    // Votes on record were refused above
                    // (`refuse_votes_without_snapshot`); a timeout view alone is
                    // restored below.
                    info!(target: "n42::cli", "no consensus snapshot found, starting fresh");
                    let mut engine = ConsensusEngine::with_epoch_manager_and_vote_log(
                        my_index,
                        secret_key,
                        build_epoch_manager(
                            &initial_validator_set,
                            &initial_validator_infos,
                            consensus_config.epoch_length,
                            consensus_config.max_historical_epochs,
                            epoch_schedule.as_ref(),
                            None,
                            None,
                        )?,
                        consensus_config.base_timeout_ms,
                        consensus_config.max_timeout_ms,
                        output_tx,
                        vote_log.clone(),
                    );
                    // No snapshot, but a lock: a node stopped between taking a
                    // lock (from view reports or a commit) and its first
                    // snapshot, or a lost snapshot. The lock holds either way;
                    // a first start has no lock file.
                    if let Some((qc, ext)) = durable_lock_record.clone() {
                        warn!(target: "n42::cli", lock_view = qc.view, lock_block = %qc.block_hash, "no consensus snapshot but a durable lock: starting with that lock");
                        engine.restore_lock_without_snapshot(qc, ext);
                    }
                    engine
                };
                // E7a: the journalled timeout view holds on every start path.
                consensus_engine.set_timeout_floor(last_timeout_view_from_disk);
                // AM46: on Profile 1 the view timer counts from the slot grid
                // (AM46a; view entry: max(entry + timeout(c), anchor + m(c));
                // restart: the same at c = 0). Installed before the count
                // restore below, which arms the restart timer.
                if let Some(config) = profile1.as_ref() {
                    consensus_engine.set_view_timer_anchor(n42_consensus::ViewTimerAnchor::system(
                        full_node.provider.chain_spec().genesis.timestamp,
                        config.block_interval_ms,
                    ));
                }
                // Liveness: the back-off count journalled with the last timer
                // Timeout wins over the snapshot's when newer (a stop after
                // Timeout(v) and before a TC left the snapshot one lower).
                // Without a snapshot a leftover record is ignored (c = 0).
                consensus_engine.restore_timeout_count(
                    snapshot.as_ref().map(|snap| snap.timeout_count_view),
                    persistence::load_timeout_count(&vote_log_path),
                );
                // AM43: a start without its journal votes with the operator
                // floor N42_CONSENSUS_VOTE_FLOOR when given; without it the
                // node abstains, journalled before any message it signs, and
                // (Profile 1, V14-1) the orchestrator collects N0 from signed
                // view reports. The floor VAT(N0) is journalled over the marker
                // once a commit above it is held here (ruling 52 (h)).
                let abstain_path =
                    profile1_node && !observer_mode && consensus_engine.validator_count() > 1;
                // An operator floor without a vote record must be above every
                // view that a block, a certificate or the entry record stored
                // here names: a start script that still carries the new-chain
                // floor 0 would otherwise say "never signed" again after the
                // record is lost (devlog-294). A log that only says "this key
                // starts new" is held against them too. Native headers carry no
                // view.
                let mut checked_start = persistence::CheckedStart {
                    journal: journal_state,
                    hold_through: 0,
                };
                let stored_views = |engine: &n42_consensus::ConsensusEngine| {
                    stored_view::stored_views(
                        &full_node.provider,
                        &stored_view::StoredFiles {
                            vote_log_path: &vote_log_path,
                            native_headers: native_header_store.as_deref(),
                            block_journal: block_journal.as_deref(),
                            snapshot: snapshot.as_ref(),
                        },
                        |cert| engine.entry_enter(cert),
                    )
                };
                // A follower signs nothing, but its directory may become a
                // member's: a floor given to it is checked as well.
                if header_profile == N42HeaderProfile::Gov5H2
                    && !observer_mode
                    && (!follower_mode || start_floor.is_some())
                {
                    checked_start = persistence::check_stored_views(
                        &vote_log_path,
                        journal_state,
                        start_floor,
                        abstain_path,
                        || stored_views(&consensus_engine),
                    )
                    .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                }
                let highest = || {
                    if let Some(anchor) = cp1_anchor::Cp1Anchor::read(&data_dir)
                        .map_err(|error| error.to_string())?
                    {
                        let head = full_node
                            .provider
                            .best_block_number()
                            .map_err(|error| error.to_string())?;
                        if head != anchor.pivot_number {
                            return Err(format!(
                                "the import ended at block {}, and the chain here is at block {head}: a node used this directory",
                                anchor.pivot_number
                            ));
                        }
                    }
                    stored_views(&consensus_engine).map(|views| views.followed())
                };
                if floor_given.first_start {
                    let floor = persistence::load_given_floor(&vote_log_path)
                        .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                    let hold_through = given_floor::lies_above(floor, highest())
                        .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                    vote_log_file
                        .begin_first_start()
                        .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                    checked_start = persistence::CheckedStart {
                        journal: persistence::classify_journal(&vote_log_path)
                            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?,
                        hold_through,
                    };
                    info!(target: "n42::cli", floor, "the whole chain starts from the head of the import: this member signs, and votes above the floor");
                } else if floor_given.waits {
                    given_floor::prove_given_floor(&vote_log_path, highest)
                        .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                } else if only_validator_lost {
                    given_floor::check_only_validator_followed_nothing(
                        stored_views(&consensus_engine).map(|views| views.followed()),
                    )
                    .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                }
                let journal_state = checked_start.journal;
                // The blocks beside the record: their directories are durable too
                // before anything is signed.
                if !observer_mode {
                    let dirs = &full_node.data_dir;
                    for dir in [dirs.db(), dirs.static_files(), dirs.rocksdb()] {
                        if dir.exists() {
                            n42_consensus_service::dir_lock::sync_directories_above(&dir)
                                .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                        }
                    }
                }
                // Nothing is signed for a void view, whatever floor is held: the
                // kept value says so to every start.
                if let Some(void) = &void_at_start
                    && !observer_mode
                {
                    consensus_engine.set_vote_floor(void.range.through);
                }
                let vote_floor_plan = checked_start.hold(persistence::plan_vote_floor(
                    journal_state,
                    start_floor,
                    abstain_path,
                ));
                // An operator floor for a lost vote log beside a snapshot (a
                // voting Profile-1 validator was refused above): no vote up
                // to the snapshot's view.
                let vote_floor_plan = persistence::raise_floor_to_snapshot(
                    vote_floor_plan,
                    journal_state,
                    snapshot.as_ref().map(|snap| snap.current_view),
                );
                // CP1 ruling 3: a checkpoint start votes only from q + 2 up.
                let cp1_q = if profile1_node {
                    cp1_anchor::Cp1Anchor::read(&data_dir)?.map(|anchor| anchor.q)
                } else {
                    None
                };
                persistence::check_cp1_vote_floor(vote_floor_plan, journal_state, cp1_q)
                    .map_err(|e| eyre::eyre!("{e}"))?;
                persistence::refuse_signing_with_a_lock_alone(lock_alone, vote_floor_plan)
                    .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                if abstain_path {
                    persistence::watch_own_key(&mut consensus_engine, &vote_log_path)
                        .map_err(|e| eyre::eyre!("refusing to start: {e}"))?;
                }
                match vote_floor_plan {
                    persistence::VoteFloorPlan::Floor(floor) => {
                        // Floor 0 says that this key starts new; the next start
                        // must know it without the flag (devlog-294), and a stop
                        // must not come between the two: one write. A node that
                        // never abstains needs no marker.
                        if floor == 0 && abstain_path {
                            vote_log_file.mark_new_key().map_err(|e| {
                                eyre::eyre!("failed to journal the new-key marker: {e}")
                            })?;
                        } else {
                            vote_log.record_vote_floor(floor).map_err(|e| {
                                eyre::eyre!("failed to journal the vote floor {floor}: {e}")
                            })?;
                        }
                        // The journal holds the floor: a request left behind is
                        // harmless and dropped by the next start.
                        if let Err(error) = persistence::finish_vote_floor_request(&vote_log_path) {
                            warn!(target: "n42::cli", %error, "the journalled vote floor's request file stays");
                        }
                        consensus_engine.set_vote_floor(floor);
                        info!(target: "n42::cli", vote_floor = floor, operator_floor = ?operator_vote_floor, cp1_q = ?cp1_q, journal = ?journal_state, "AM43: effective vote floor {floor}");
                    }
                    persistence::VoteFloorPlan::Abstain => {
                        if given_floor::floor_from_reports_allowed() {
                            consensus_engine.allow_floor_from_reports();
                        }
                        // Unreadable: the reports alone bound the floor.
                        let stored = if header_profile == N42HeaderProfile::Gov5H2 {
                            stored_views(&consensus_engine)
                                .map(|views| views.for_reports_floor())
                                .unwrap_or_else(|error| {
                                    warn!(target: "n42::cli", %error, "abstaining: the views stored here cannot be read; the floor rests on the view reports only");
                                    0
                                })
                        } else {
                            0
                        };
                        info!(target: "n42::cli", "AM43: effective vote floor none yet; collecting W0 from view reports (V14-1); the abstain lines name the ways out");
                        // Logs "journal missing, no floor source, abstaining".
                        persistence::begin_abstention(
                            &mut consensus_engine,
                            vote_log.as_ref(),
                            &vote_log_path,
                            stored,
                            snapshot.as_ref().map_or(0, |snap| snap.current_view),
                        )
                        .map_err(|e| eyre::eyre!("failed to record the lost vote record: {e}"))?;
                    }
                    persistence::VoteFloorPlan::None => {
                        // A start without a journal and a floor writes the lock
                        // before any vote record (AM35); the marker lets the next
                        // start tell that from a partial journal (AM43 rule 5).
                        if journal_state == persistence::JournalState::Missing {
                            vote_log_file.mark_journal_open().map_err(|e| {
                                eyre::eyre!("failed to journal the journal-open marker: {e}")
                            })?;
                        }
                        info!(target: "n42::cli", journal = ?journal_state, "AM43: effective vote floor 0 (journal vote clocks only)");
                    }
                }
                // v1.4 entry record (view_entry.bin): E = the largest enter()
                // over the snapshot's QCs, the durable lock and the record;
                // S = the highest view the vote log says was signed. A torn
                // or damaged record reads as absent and never refuses the
                // start; E < S signs by the vote log but withholds V14-1
                // view reports until a durable entry backs them.
                let (view_entry_start, view_entry) =
                    n42_consensus_service::view_entry::restore_view_entry(
                        &mut consensus_engine,
                        &vote_log_path,
                        journal_state,
                    );
                if view_entry.present && view_entry.best.is_none() {
                    warn!(target: "n42::cli", slots = ?view_entry.slots, read_error = ?view_entry.read_error, "view_entry.bin has no valid slot; treated as absent");
                }
                match view_entry_start {
                    n42_consensus::ViewEntryStart::Unbacked { enter, signed } => {
                        warn!(target: "n42::cli", enter, signed, "view entry journal: unbacked (first upgrade, a pin interlude, or a vote floor not reached yet); signing by the vote log, V14-1 view reports withheld until an entry with enter >= {signed} is durable");
                    }
                    state => {
                        info!(target: "n42::cli", ?state, "view entry journal");
                    }
                }
                // Cross-client rule: a CP1 start whose restored lock is genesis
                // adopts the bundle's anchor Commit QC (stored and verified by
                // the init) through the engine's QC jump: the orchestrator
                // re-verifies it (commit domain, zero changes hash, genesis
                // set) once the signing profile is set, locks on it and enters
                // anchor_qc.view + 1, journalled as every jump. The vote floor
                // set above stays: CP1 votes only from q + 2 up. The QC is
                // taken only when it binds to the snapshot this node holds
                // (chain, genesis, QMDB base, canonical pivot, anchor block
                // linked to the head); a bounded read. Without it the start is
                // refused: the engine would run with the genesis lock on a
                // chain far past genesis (ruling, 2026-12-22). Neither the
                // journal nor a snapshot shows that the anchor was adopted:
                // the floor above is journalled before it, and a snapshot
                // carries the durable lock, which stays genesis until this
                // node's first CommitVote or commit (AM35).
                // The committed head is offered the anchor at every start.
                match kzg_tables.join() {
                    Ok((Ok(()), took)) => {
                        info!(target: "n42::cli", ?took, "tables of precompile 0x0a are ready");
                    }
                    other => warn!(target: "n42::cli", ?other, "tables of precompile 0x0a not built at the start"),
                }
                let cp1_anchor_qc = if profile1_node {
                    let chain_id = full_node.provider.chain_spec().chain().id();
                    let canonical = |number| full_node.provider.block_hash(number).ok().flatten();
                    cp1_anchor::start_anchor(
                        cp1_anchor::Cp1Anchor::read_bound_anchor_qc(
                            &data_dir,
                            chain_id,
                            genesis_hash,
                            cp1_pivot.or(qmdb_execution_base),
                            canonical,
                        ),
                        cp1_anchor::Cp1Anchor::read_committed_anchor(
                            &data_dir,
                            chain_id,
                            genesis_hash,
                            canonical,
                        ),
                        consensus_engine.locked_qc().view == 0,
                        cp1_start.is_some(),
                    )
                    .map_err(|error| eyre::eyre!(error))?
                } else {
                    cp1_anchor::StartAnchor::default()
                };

                let tx_chan_size = if low_mem { 256 } else { 4096 };
                let (tx_import_tx, tx_import_rx) =
                    mpsc::channel::<n42_node::tx_bridge::TxImportBatch>(tx_chan_size);
                let (tx_broadcast_tx, tx_broadcast_rx) = mpsc::channel::<Vec<u8>>(tx_chan_size);

                // Run TxPoolBridge on a dedicated runtime to isolate TX pool
                // ingestion from the consensus event loop. Under high TPS, pool
                // operations (validation, nonce checks) consume significant CPU
                // and would otherwise compete with consensus message processing.
                let pool_for_bridge = full_node.pool.clone();
                let bridge_sender_cache =
                    full_node.evm_config.inner().sender_recovery_cache.clone();
                let bridge_workers = if low_mem { 1 } else { 2 };
                std::thread::Builder::new()
                    .name("n42-tx-pool-bridge".into())
                    .spawn(move || {
                        // Keep the bridge runtime alive for the process lifetime. Dropping a
                        // Tokio runtime from this shutdown path can panic because runtime drop
                        // performs blocking teardown.
                        let rt: &'static _ = match tokio::runtime::Builder::new_multi_thread()
                            .worker_threads(bridge_workers)
                            .thread_name("tx-bridge-worker")
                            .enable_all()
                            .build()
                        {
                            Ok(rt) => Box::leak(Box::new(rt)),
                            Err(error) => {
                                tracing::error!(error = %error, "failed to create tx-bridge runtime");
                                return;
                            }
                        };
                        rt.block_on(
                            TxPoolBridge::new(pool_for_bridge, tx_import_rx, tx_broadcast_tx)
                                .with_sender_recovery_cache(bridge_sender_cache)
                                .run(),
                        );
                    })
                    .map_err(|e| eyre::eyre!("failed to spawn tx-bridge thread: {e}"))?;
                info!(target: "n42::cli", "TxPoolBridge started on dedicated runtime");

                // Sample txpool depth into SharedConsensusState so commit/build_start
                // cadence logs can show whether the leader was actually fed.
                let pool_for_depth = full_node.pool.clone();
                let pool_depth_state = consensus_state.clone();
                let pool_depth_poll_ms = env_parse::<u64>("N42_POOL_DEPTH_POLL_MS")
                    .unwrap_or(100)
                    .max(10);
                task_executor.spawn_critical_task(
                    "n42-pool-depth-sampler",
                    Box::pin(async move {
                        let mut interval =
                            tokio::time::interval(Duration::from_millis(pool_depth_poll_ms));
                        loop {
                            let size = pool_for_depth.pool_size();
                            let frame_queued = if n42_node::frame_queue::frame_queue_enabled() {
                                n42_node::frame_queue::FrameQueue::global().pending()
                            } else {
                                0
                            };
                            pool_depth_state
                                .update_pool_depth(size.pending + frame_queued, size.queued);
                            interval.tick().await;
                        }
                    }),
                );

                // Binary TCP ingest server for high-speed local TX submission.
                // Enable with N42_INGEST_PORT=19900. Legacy fallback: N42_INJECT_PORT.
                if std::env::var("N42_INGEST_PORT").is_ok() || std::env::var("N42_INJECT_PORT").is_ok() {
                    // Pool wedge fix (12-16): ingest files every transaction
                    // against its sender's state nonce, read from the node's
                    // latest canonical state.
                    let inject_pool = n42_node::ingest::StateNoncePool::new(
                        full_node.pool.clone(),
                        full_node.provider.clone(),
                    );
                    let ingest_chain_id = full_node.chain_spec().chain().id();
                    task_executor.spawn_critical_task(
                        "n42-ingest-server",
                        Box::pin(n42_node::ingest::run_ingest_server(
                            inject_pool,
                            ingest_chain_id,
                        )),
                    );
                }

                // Native frames queued outside the pool leave the queue as
                // canonical blocks include their transactions.
                if n42_node::frame_queue::frame_queue_enabled() {
                    let mut canonical = reth_provider::CanonStateSubscriptions::subscribe_to_canonical_state(
                        &full_node.provider,
                    );
                    task_executor.spawn_critical_task(
                        "n42-frame-queue-canonical",
                        Box::pin(async move {
                            use tokio::sync::broadcast::error::RecvError;
                            loop {
                                let notification = match canonical.recv().await {
                                    Ok(notification) => notification,
                                    Err(RecvError::Closed) => break,
                                    Err(RecvError::Lagged(missed)) => {
                                        // Their transactions stay queued until
                                        // the builder skips them or they expire.
                                        warn!(missed, "frame queue missed canonical notifications");
                                        continue;
                                    }
                                };
                                // A reorg takes blocks off the chain: their
                                // transactions are offered again.
                                if let Some(reverted) = notification.reverted() {
                                    for block in reverted.blocks_iter() {
                                        n42_node::frame_queue::FrameQueue::global()
                                            .revert_mined(block.header().number);
                                    }
                                }
                                let committed = notification.committed();
                                for block in committed.blocks_iter() {
                                    let hashes: Vec<_> = block
                                        .body()
                                        .transactions()
                                        .map(|tx| *tx.hash())
                                        .collect();
                                    n42_node::frame_queue::FrameQueue::global().mark_mined(
                                        n42_tx_types::FrameStore::global(),
                                        block.header().number,
                                        &hashes,
                                    );
                                }
                            }
                        }),
                    );
                }

                // Register node-side hooks the consensus-service driver calls back
                // into (ingest virtual-block-credit arming).
                n42_node::register_consensus_service_hooks();

                // A key that shares its machine with the execution owner asks
                // the owner instead of executing (import once per host).
                let el: std::sync::Arc<dyn n42_node::el::ExecutionLayer> =
                    match n42_node::el::DelegatedExecutionLayer::configured() {
                        Ok(Some(delegated)) => {
                            warn!(target: "n42::cli", "N42_EL_OWNER_RPC set: this key does not execute blocks; it reports the execution owner's result");
                            std::sync::Arc::new(delegated)
                        }
                        Ok(None) => std::sync::Arc::new(
                            n42_node::el::RethExecutionLayer::new(
                                beacon_engine_handle,
                                payload_builder_handle,
                            )
                            .with_follower_import(follower_import(
                                full_node.evm_config.clone(),
                                full_node.provider.clone(),
                            ))
                            .with_deferred_check(profile1.as_ref().map(|_| {
                                profile1_deferred_checker(full_node.provider.clone())
                                    .with_sender_recovery_cache(
                                        full_node.evm_config.inner().sender_recovery_cache.clone(),
                                    )
                            }))
                            .with_sender_warmup(range_sender_warmup(
                                full_node.evm_config.inner().sender_recovery_cache.clone(),
                            )),
                        ),
                        Err(error) => {
                            eprintln!("ERROR: {error}");
                            std::process::exit(1);
                        }
                    };
                let participant_replay_el = Arc::clone(&el);
                let mut orchestrator = ConsensusOrchestrator::with_execution_layer(
                    consensus_engine,
                    std::sync::Arc::new(net_handle),
                    consensus_event_rx,
                    net_event_rx,
                    output_rx,
                    el,
                    consensus_state,
                    consensus_head_hash,
                    consensus_head_number,
                    fee_recipient,
                )
                .with_tx_pool_bridge(tx_import_tx, tx_broadcast_rx)
                .with_mobile_packet_tx(mobile_packet_tx)
                .with_engine_marks(engine_marks)
                .with_state_persistence(state_file.clone())
                .with_validator_set(startup_validator_set)
                .with_blob_store(std::sync::Arc::new(n42_node::blob_port::DiskBlobStorePort(
                    full_node.pool.blob_store().clone(),
                )))
                .with_defer_state_root(n42_node::defer_state_root_enabled())
                .with_exec_output_cache(std::sync::Arc::new(
                    n42_node::exec_cache::RethExecutionOutputCache::new(
                        qmdb_execution_store.clone(),
                        full_node.provider.chain_spec(),
                    )
                    .with_peer_outputs(!authoritative_qmdb_execution)
                    .with_shared_execution(
                        n42_consensus_service::orchestrator::shared_execution_enabled(),
                    ),
                ))
                .with_staking_sink(std::sync::Arc::new(
                    n42_node::sinks::ManagerStakingSink(staking_manager.clone()),
                ))
                .with_withdrawal_source(std::sync::Arc::new(
                    n42_node::sinks::NodeWithdrawalSource {
                        reward: Some(reward_manager),
                        staking: Some(staking_manager.clone()),
                    },
                ))
                .with_committed_block_count(restored_block_count);
                if let Some(handle) = committed_head.clone() {
                    orchestrator = orchestrator.with_committed_head(handle);
                }

                if let Some(journal) = block_journal.as_ref() {
                    // reth's persisted head: blocks at or below it are durable
                    // under a synced commit and need no journal entry.
                    let number_provider = full_node.provider.clone();
                    let hash_provider = full_node.provider.clone();
                    let number_of_provider = full_node.provider.clone();
                    let startup_persisted = best_block_number;
                    journal.set_persisted_chain(Arc::new(
                        n42_consensus_service::block_journal::FnPersistedChain::new(
                            move || {
                                Some(
                                    number_provider
                                        .canonical_in_memory_state()
                                        .get_persisted_num_hash()
                                        .map_or(startup_persisted, |persisted| {
                                            persisted.number.max(startup_persisted)
                                        }),
                                )
                            },
                            move |number| hash_provider.block_hash(number).ok().flatten(),
                        )
                        .with_number_of(move |hash| {
                            number_of_provider.block_number(hash).ok().flatten()
                        }),
                    ));
                    if let Some((taking, member)) = handed.take()
                        && !taking
                            .journal_blocks(&member, journal)
                            .map_err(|e| eyre::eyre!("refusing to start: {e}"))?
                    {
                        warn!(target: "n42::cli", "the block of the handed lock is not in the handover file, or the block below it is not here: this member asks its peers and signs nothing meanwhile");
                    }
                    orchestrator = orchestrator.with_block_journal(Arc::clone(journal));
                }

                if let Some(header) = full_node.provider.header(consensus_head_hash)? {
                    orchestrator = orchestrator.with_recovered_head_timestamp(header.timestamp);
                }
                // A10 (design 3.1/3.8): the first header after a restart
                // carries the head's result, which must be this node's own;
                // it is never taken from a header.
                if profile1.is_some() {
                    n42_consensus::require_head_result(consensus_head_number, consensus_head_hash)
                        .map_err(|error| eyre::eyre!("refusing to start: profile 1: {error}"))?;
                }
                if let Some(config) = &profile1 {
                    let head = full_node
                        .provider
                        .header(consensus_head_hash)?
                        .map(|header| (consensus_head_hash, header));
                    // The QMDB recovery above can move the consensus head
                    // below reth's persisted head. The blocks between stay
                    // persisted canonical, and the journal replay and
                    // catch-up treat them as known parents, so the gate is
                    // seeded through reth's head, not only the recovered one.
                    let ancestors = head.as_ref().map_or_else(Vec::new, |(_, header)| {
                        let tip = if best_block_number > header.number {
                            best_block_number + 1
                        } else {
                            header.number
                        };
                        profile1_gate_ancestors(&full_node.provider, tip)
                    });
                    let gate = profile1_import_gate(
                        &full_node.provider.chain_spec().genesis,
                        config,
                        head,
                        ancestors,
                    )?;
                    // B2: a follower seals nothing.
                    orchestrator = orchestrator.with_profile1_gate(if follower_mode {
                        gate
                    } else {
                        gate.with_seal_key(Arc::new(profile1_seal_key.clone()))
                    });
                }

                if h2_v4_participant {
                    if profile1.is_some() {
                        // A8: devBlockReward to the coinbase and to the
                        // faucet every block, carried as withdrawals.
                        let rewards = n42_node::sinks::Gov5WithdrawalSource::from_genesis(
                            &full_node.provider.chain_spec().genesis, fee_recipient,
                        ).map_err(eyre::Report::msg)?;
                        orchestrator = orchestrator.with_withdrawal_source(Arc::new(rewards));
                    } else if env_bool("N42_GOV5_NATIVE_PRODUCER") {
                        if qmdb_execution_store.is_none() || trusted_state_root_base.is_some() {
                            return Err(eyre::eyre!("native producer requires recomputed QMDB roots"));
                        }
                        // Reth persists the alloy header view, not the registry
                        // field. Rebuild the native form, with the zero root or
                        // without one, and bind it to the exact durable head hash
                        // before using it for a leader build.
                        let header = full_node.provider.header(consensus_head_hash)?
                            .ok_or_else(|| eyre::eyre!("native producer head is missing"))?;
                        let native = authenticated_native_producer_head(header, consensus_head_hash)?;
                        n42_consensus::remember_gov5_native_header(&native.encode());
                        let rewards = n42_node::sinks::Gov5WithdrawalSource::from_genesis(
                            &full_node.provider.chain_spec().genesis, fee_recipient,
                        ).map_err(eyre::Report::msg)?;
                        orchestrator = orchestrator.with_withdrawal_source(Arc::new(rewards));
                    }
                    let identity = n42_network::h2_v4::H2V4ChainIdentity {
                        chain_id: full_node.provider.chain_spec().chain().id(),
                        genesis_hash: interop_genesis_hash,
                    };
                    orchestrator = orchestrator.with_h2_v4_participant(identity);
                    if profile1.is_some() {
                        // devlog-283: the committed head C, seeded read-only
                        // from the highest verified source; votes and
                        // proposals must extend it.
                        use n42_consensus_service::committed_head_resolver::{
                            MarkerResolver, SeedInputs, native_header_links, seed_marker,
                        };
                        let waiting =
                            n42_consensus_service::waiting_commits::waiting_commits_at_start(
                                &vote_log_path,
                            );
                        let inputs = SeedInputs {
                            marker: match persistence::load_committed_head(&vote_log_path) {
                                Ok(qc) => qc.map(Ok),
                                Err(error) => Some(Err(error.to_string())),
                            },
                            snapshot_commit: seed_snapshot_commit.clone(),
                            lock: durable_lock_record.as_ref().map(|(qc, _)| qc.clone()),
                            cp1_anchor: cp1_anchor_qc.committed.clone(),
                            waiting: waiting.commits,
                            head: (consensus_head_number > 0).then_some(consensus_head_hash),
                            chain_has_blocks: consensus_head_number > 0,
                        };
                        let seed = seed_marker(
                            &inputs,
                            &native_header_links(),
                            identity,
                            &initial_validator_set,
                        );
                        // Delta review B: a found fork survives a restart: with its flag
                        // or its evidence there, nothing is signed.
                        let divergence_flag = vote_log_path.with_file_name(
                            n42_consensus_service::committed_head_resolver::DIVERGENCE_FLAG_FILE,
                        );
                        let start_marker = n42_consensus_service::committed_head_resolver::load_divergence_flag(&divergence_flag)
                            .map_err(|e| eyre::eyre!("could not read whether a fork was found: {e}"))?
                            .map_or(seed.marker, |(marker, _)| marker);
                        // Durable before the first signature.
                        if let Some(qc) = &seed.record
                            && !matches!(
                                start_marker,
                                n42_consensus::committed_head::Marker::Diverged { .. }
                            )
                        {
                            persistence::write_committed_head(&vote_log_path, qc).map_err(|e| {
                                eyre::eyre!("could not write the committed-head marker: {e}")
                            })?;
                        }
                        // Delta review A: Genesis asks the execution store.
                        let untold = seed.untold(&inputs);
                        let store = full_node.provider.clone();
                        let store_head: n42_consensus_service::committed_head_resolver::StoreHead =
                            Box::new(move || {
                                let height = store.best_block_number().ok()?;
                                let hash = store.block_hash(height).ok()??;
                                Some((height, hash))
                            });
                        let resolver = Arc::new(
                            MarkerResolver::new(start_marker, native_header_links())
                                .with_reseed(identity, initial_validator_set.clone())
                                .with_store_head(store_head)
                                .with_divergence_flag(divergence_flag)
                                .with_unread_waiting_file(waiting.unread)
                                .with_start(seed.commit, inputs.head)
                                .with_untold_commit(untold)
                                .with_anchor_height(
                                    cp1_anchor_qc.committed.as_ref().and_then(|at| at.height),
                                )
                                // Ruling 60: C is the highest verified
                                // source; the others are checked against it
                                // and hold no vote.
                                .with_seed_sources(seed.others),
                        );
                        evidence_guard.wait_for_evidence(&resolver, |it| it.evidence_unwritten());
                        orchestrator = orchestrator.with_committed_head_resolver(resolver);
                    }
                    if let Some(qc) = cp1_anchor_qc.adopt.clone() {
                        orchestrator = orchestrator.with_cp1_anchor_qc(qc);
                    }
                    // CP1 next-block amendment: block P+1 stored by the
                    // init from the bundle's next-block.rlp, checked again
                    // here against the record; the orchestrator executes
                    // it at start. A copy that fails the checks is removed and
                    // the node starts without it (peers supply P+1).
                    if profile1_node
                        && let Some(record) = cp1_anchor::Cp1Anchor::read(&data_dir)?
                    {
                        let path = cp1_anchor::next_block_path(&data_dir);
                        match record.read_next_block(&data_dir) {
                            Ok(Some(block)) => {
                                info!(target: "n42::cli", hash = %block.block_hash, number = block.header.number, "CP1 next block found; it is imported at start");
                                orchestrator = orchestrator.with_cp1_next_block(block, path);
                            }
                            Ok(None) => {}
                            Err(error) if !path.exists() => {
                                debug!(target: "n42::cli", %error, "no CP1 next block stored");
                            }
                            Err(error) => {
                                warn!(target: "n42::cli", %error, "CP1 next block not used; removing it, peers supply block P+1");
                                if let Err(error) = std::fs::remove_file(&path) {
                                    warn!(target: "n42::cli", path = %path.display(), %error, "could not remove the CP1 next block");
                                }
                            }
                        }
                    }
                    // V14-1: a Profile-1 validator serves signed view
                    // reports, and an abstaining start (AM43 below) collects
                    // its vote floor VAT(N0) from them.
                    if profile1.is_some() && !follower_mode {
                        orchestrator = orchestrator.with_view_report();
                        // TC gap: serve and ask `/rpc/view_cert/1`.
                        orchestrator = orchestrator.with_view_cert();
                    }
                    if trusted_state_root_base.is_some() {
                        orchestrator = orchestrator.with_leader_disabled();
                    }
                    // gov5's committee-evidence link: a leader must stamp
                    // parentBeaconRoot = Blake3(parent evidence). The pool is the
                    // one the consensus validator derived (shared per process).
                    if header_profile == N42HeaderProfile::Gov5H2
                        && let Some(config) = n42_consensus::CommitteePoolConfig::from_genesis(
                            &full_node.provider.chain_spec().genesis,
                        )?
                    {
                        let pool = n42_consensus::shared_committee_pool(&config)?;
                        info!(
                            target: "n42::cli",
                            pool_size = config.pool_size,
                            committee_size = config.committee_size,
                            "gov5 committee pool wired into the block builder: proposals carry the committee-evidence root"
                        );
                        orchestrator = orchestrator.with_committee_pool(pool);
                    }
                    if env_bool("N42_GOV5_LEGACY_SIGNING") {
                        info!(
                            target: "n42::cli",
                            "gov5 legacy signing profile enabled: the fleet runs without hotstuff.interopV4"
                        );
                        orchestrator = orchestrator.with_gov5_legacy_signing();
                    }
                    info!(target: "n42::cli", chain_id = identity.chain_id, genesis_hash = %identity.genesis_hash, validator_index = my_index, "H2-v4 participant bridge enabled");
                }
                if follower_mode {
                    orchestrator = orchestrator.with_follower();
                    info!(target: "n42::cli", "Profile-1 follower (AM6): importing and verifying; no votes, timeouts, proposals or builds");
                }

                // Restore prev_randao derivation from snapshot's last committed QC.
                // Without this, first payload after crash recovery uses B256::ZERO.
                if let Some(ref snap) = snapshot {
                    orchestrator = orchestrator
                        .with_recovered_commit_qc(snap.last_committed_qc.clone());

                    // T1: restore a view that is cryptographically/structurally
                    // tied to reth's canonical hash. Never pair a guessed lower
                    // view with a newer canonical hash: doing so would re-open
                    // the backward-FCU window during the first sync response.
                    let evidence_head = evidence_store.as_ref().and_then(|store| {
                        match store.get(consensus_head_number) {
                            Ok(Some(evidence)) => Some((
                                evidence.view,
                                alloy_primitives::B256::from(evidence.block_hash),
                            )),
                            Ok(None) => None,
                            Err(error) => {
                                warn!(
                                    target: "n42::cli",
                                    best_block = consensus_head_number,
                                    %error,
                                    "failed to read canonical-head consensus evidence"
                                );
                                None
                            }
                        }
                    });
                    let durable_lineage_head =
                        persistence::recover_execution_lineage_proof(
                            &state_file,
                            consensus_head_hash,
                        )
                        .map_err(|error| {
                            eyre::eyre!(
                                "failed to verify durable execution lineage {}: {error}",
                                state_file.display()
                            )
                        })?;
                    // Reth can durably accept/canonicalize a Valid payload a
                    // few instructions before the separate execution-lineage
                    // fsync. On restart, close that unavoidable cross-database
                    // crash window with the canonical Gov5 header itself. This
                    // fallback is allowed only in H2 participant mode after
                    // the QMDB lineage check above proved that the exact Reth
                    // head/root descends from the authenticated checkpoint.
                    let canonical_header_head = if h2_v4_participant {
                        full_node
                            .provider
                            .header(consensus_head_hash)
                            .map_err(|error| {
                                eyre::eyre!(
                                    "failed to read canonical Gov5 head {}: {error}",
                                    consensus_head_hash
                                )
                            })?
                            .and_then(|header| {
                                n42_consensus::validate_gov5_interop_header(&header)
                                    .ok()
                                    .and_then(|()| gov5_header_view(&header).ok())
                                    .map(|view| (view, consensus_head_hash))
                            })
                    } else {
                        None
                    };
                    let (seeded_view, recovery_source) =
                        persistence::recover_execution_validated_head_view(
                            snap,
                            consensus_head_hash,
                            consensus_head_number,
                            evidence_head
                                .or(durable_lineage_head)
                                .or(canonical_header_head),
                        )
                        .map_err(|error| {
                            eyre::eyre!(
                                "refusing to start consensus with an unproven execution-head view: {error}"
                            )
                        })?;
                    info!(
                        target: "n42::cli",
                        seeded_view,
                        recovery_source,
                        snapshot_validated_view = snap.execution_validated_head_view,
                        snapshot_validated_hash = %snap.execution_validated_head_hash,
                        head_block_hash = %consensus_head_hash,
                        "restored execution-validated head guard from snapshot"
                    );
                    orchestrator =
                        orchestrator.with_recovered_execution_validated_head(seeded_view);
                }

                if !persisted_canonical_suffix.is_empty() {
                    info!(
                        target: "n42::cli",
                        blocks = persisted_canonical_suffix.len(),
                        recovered_head = consensus_head_number,
                        reth_head = best_block_number,
                        "reth holds persisted canonical blocks above the recovered head; catch-up will not FCU back to them"
                    );
                    orchestrator = orchestrator
                        .with_persisted_canonical_suffix(std::mem::take(&mut persisted_canonical_suffix));
                }
                if let Some(schedule) = epoch_schedule {
                    orchestrator = orchestrator.with_epoch_schedule(schedule);
                }
                orchestrator = orchestrator
                    .with_allow_deterministic_validator_peers(allow_deterministic_validator_peers)
                    .with_unbound_validator_peers(profile1_unbound_validator);
                if let Some(ref jmt) = jmt {
                    orchestrator = orchestrator.with_jmt(std::sync::Arc::new(
                        n42_node::sinks::SbmtStateSink(Arc::clone(jmt)),
                    ));
                }
                if let Some(ref twig) = twig {
                    let probe_config = n42_node::sinks::TwigProbeConfig::from_env();
                    info!(
                        target: "n42::cli",
                        interval = probe_config.interval,
                        accounts = probe_config.accounts_per_sample,
                        "Twig/reth exact-block consistency sampling enabled"
                    );
                    orchestrator = orchestrator.with_twig(std::sync::Arc::new(
                        n42_node::sinks::TwigStateSink::with_reth_probe(
                            Arc::clone(twig),
                            full_node.provider.clone(),
                            Arc::clone(&twig_sidecar_healthy),
                            probe_config,
                        ),
                    ));
                }
                if let Some(scheduler) = zk_scheduler {
                    orchestrator = orchestrator.with_zk_scheduler(std::sync::Arc::new(
                        n42_node::sinks::SchedulerZkSink(scheduler),
                    ));
                }
                if let Some(rx) = admin_rx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    orchestrator = orchestrator.with_admin_rx(rx);
                }
                if let Some(ref store) = evidence_store {
                    orchestrator = orchestrator.with_evidence_store(Arc::clone(store));
                }

                // E14: safe = the committed head's parent, finalized = the
                // highest persisted block at or below it.
                let participant_fcu_tags =
                    profile1.as_ref().map(|_| profile1_fcu_tags(full_node.provider.clone()));
                if let Some(tags) = &participant_fcu_tags {
                    orchestrator = orchestrator.with_fcu_tags(tags.clone());
                }
                // E12: evidence of a halt survives restarts; the node starts
                // halted while `profile1_halt.json` is in the data directory.
                if profile1.is_some() {
                    let halt = n42_consensus_service::halt::Halt::open(&data_dir)
                        .map_err(|error| eyre::eyre!("refusing to start: profile 1: halt evidence: {error}"))?;
                    halt.log_start();
                    let halt = Arc::new(halt);
                    evidence_guard.wait_for_evidence(&halt, |halt| halt.is_unwritten());
                    orchestrator = orchestrator.with_halt(halt);
                }

                // AM48 1.5b: the restart view, after every builder above (the
                // re-verification of a lock above the view needs the signing
                // profile). A lock or committed QC above the view that does
                // not verify refuses the start (corruption tripwire).
                let restart = orchestrator.restore_restart_view().map_err(|e| {
                    eyre::eyre!("refusing to start: AM48 1.5b restart view: {e}")
                })?;
                info!(target: "n42::cli", persisted_view = restart.persisted, restart_view = restart.view, source = ?restart.source, unverified_lock = ?restart.unverified_lock, unverified_committed = ?restart.unverified_committed, "AM48 1.5b restart view");
                if hold_votes_through_restart {
                    let floor = orchestrator.hold_votes_through(restart.view).map_err(|e| {
                        eyre::eyre!("refusing to start: failed to journal the vote floor: {e}")
                    })?;
                    // An abstaining node writes no floor and signs nothing.
                    if floor >= restart.view {
                        warn!(target: "n42::cli", floor, restart_view = restart.view, "§5.1(b): marked empty vote log beside a durable lock; no vote at or below view {floor}");
                    }
                }
                refuse_profile1_unverified_restart(
                    profile1_node,
                    &restart,
                    orchestrator.restored_lock_record_marked(),
                )?;
                // Before the orchestrator runs, so before the first vote.
                if !follower_mode {
                    orchestrator.save_first_snapshot().map_err(|e| {
                        eyre::eyre!("refusing to start: cannot write the first consensus snapshot: {e}")
                    })?;
                }
                let orchestrator = orchestrator;

                task_executor.spawn_critical_task(
                    "n42-consensus-orchestrator",
                    Box::pin(async move {
                        if let Some(plan) = bootstrap_replay_plan {
                            match import_authenticated_replay_plan(
                                participant_replay_el.as_ref(),
                                &plan,
                                participant_fcu_tags.as_ref(),
                            )
                            .await
                            {
                                Ok(imported) => info!(
                                    target: "n42::cli",
                                    %imported,
                                    blocks = plan.verification().block_count,
                                    "authenticated bundle cold-start replay completed"
                                ),
                                Err(error) => {
                                    panic!(
                                        "authenticated bundle cold-start replay failed closed: {error}"
                                    );
                                }
                            }
                        }
                        orchestrator.run().await;
                    }),
                );

                info!(target: "n42::cli", "N42 consensus subsystem started");
                Ok(())
            })
            .launch()
            .await?;

        // Ok is the ordinary end, as after a SIGTERM.
        tokio::select! {
            end = handle.wait_for_node_exit() => end,
            () = guard.stopped() => Ok(()),
        }
    });
    disk_guard.end_if_stopped();
    if let Err(err) = ended {
        eprintln!("Error: {err:?}");
        std::process::exit(1);
    }
}

/// jemalloc's allocated, active, resident, retained, mapped and metadata
/// bytes, read after advancing its statistics epoch.
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_counters() -> Vec<(&'static str, u64)> {
    use std::ffi::{c_char, c_void};
    // SAFETY: each name is NUL-terminated, and each counter is a size_t read
    // into a size_t of the length passed.
    unsafe fn read(name: &[u8]) -> Option<u64> {
        let mut value: usize = 0;
        let mut len = std::mem::size_of::<usize>();
        let rc = unsafe {
            tikv_jemalloc_sys::mallctl(
                name.as_ptr() as *const c_char,
                &mut value as *mut usize as *mut c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0).then_some(value as u64)
    }
    let mut epoch: u64 = 1;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: "epoch" takes and returns a u64.
    unsafe {
        tikv_jemalloc_sys::mallctl(
            c"epoch".as_ptr(),
            &mut epoch as *mut u64 as *mut c_void,
            &mut len,
            &mut epoch as *mut u64 as *mut c_void,
            std::mem::size_of::<u64>(),
        );
    }
    [
        ("allocated", &b"stats.allocated\0"[..]),
        ("active", b"stats.active\0"),
        ("resident", b"stats.resident\0"),
        ("retained", b"stats.retained\0"),
        ("mapped", b"stats.mapped\0"),
        ("metadata", b"stats.metadata\0"),
    ]
    .into_iter()
    .filter_map(|(label, name)| unsafe { read(name) }.map(|bytes| (label, bytes)))
    .collect()
}

/// AM42: whether this node answers `/rpc/consensus_msg/1` as a member: a
/// Profile-1 validator (it holds a key and runs the consensus loop). Such a
/// node answers 2 until its loop is up; a follower or an observer never
/// serves, and no other line serves the protocol.
const fn consensus_msg_member(
    profile1_node: bool,
    observer_mode: bool,
    follower_mode: bool,
) -> bool {
    profile1_node && !observer_mode && !follower_mode
}

#[cfg(test)]
mod consensus_msg_member_tests {
    use super::consensus_msg_member;

    /// Only a Profile-1 validator is a member; `main` hands exactly this
    /// value to `NetworkService::set_consensus_msg_member`.
    #[test]
    fn only_a_profile1_validator_is_a_member() {
        for profile1 in [false, true] {
            for observer in [false, true] {
                for follower in [false, true] {
                    assert_eq!(
                        consensus_msg_member(profile1, observer, follower),
                        profile1 && !observer && !follower,
                        "profile1 {profile1}, observer {observer}, follower {follower}"
                    );
                }
            }
        }
        // The call site: one call, fed by the three role variables.
        let source = include_str!("main.rs");
        let call = "net_service.set_consensus_msg_member(consensus_msg_member(\n                    profile1_node,\n                    observer_mode,\n                    follower_mode,\n                ));";
        assert_eq!(
            source.matches(call).count(),
            1,
            "the member flag is wired once"
        );
    }
}

#[cfg(test)]
mod native_header_persister_tests {
    use super::*;

    /// A block whose native header nobody remembers any more gets into the
    /// store all the same, made from reth's header; a wrong one does not.
    #[test]
    fn a_forgotten_header_is_made_from_reths() {
        let native = n42_chainspec::profile1::Profile1Header {
            header: alloy_consensus::Header {
                number: 77,
                gas_used: 1,
                ..Default::default()
            },
            mobile_registry_root: B256::ZERO,
        };
        let hash = native.hash();
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = n42_consensus_service::native_header_store::NativeHeaderStore::open(
            dir.path().join("h.store"),
        )
        .unwrap();
        let other = alloy_consensus::Header::default();
        for (reths, result) in [
            (None, (0, 1)),
            (Some(other), (0, 1)),
            (Some(native.header.clone()), (1, 0)),
        ] {
            assert_eq!(
                persist_native_headers(&store, [(77, hash)], |_| reths.clone()),
                result
            );
        }
        assert_eq!(store.get(&hash).unwrap(), native.encode());
    }
}

#[cfg(test)]
mod allowlist_gate_tests {
    use super::{AllowlistGate, allowlist_gate, starhub_off_behind_allowlist};

    /// Second review point 4: the list runs on a Profile-1 validator only
    /// (the role is `consensus_msg_member`, tested above); a list there
    /// without `N42_P2P_KEY` refuses the start; elsewhere it is ignored.
    #[test]
    fn the_list_runs_on_a_profile1_validator_with_a_fixed_identity_only() {
        assert_eq!(
            allowlist_gate(true, false, true, false).unwrap(),
            AllowlistGate::On
        );
        let refused = allowlist_gate(true, false, false, false).unwrap_err().to_string();
        assert!(refused.contains("N42_P2P_KEY"), "{refused}");
        assert_eq!(
            allowlist_gate(false, false, true, false).unwrap(),
            AllowlistGate::Ignored
        );
        assert_eq!(
            allowlist_gate(false, false, false, false).unwrap(),
            AllowlistGate::Ignored
        );
        for key in [false, true] {
            assert_eq!(
                allowlist_gate(false, true, key, false).unwrap(),
                AllowlistGate::Off
            );
            // A validator needs the list, or the word that it runs without.
            let refused = allowlist_gate(true, true, key, false)
                .unwrap_err()
                .to_string();
            assert!(refused.contains("N42_PEER_ALLOWLIST_MEMBERS"), "{refused}");
            assert_eq!(
                allowlist_gate(true, true, key, true).unwrap(),
                AllowlistGate::Off
            );
        }
        assert!(allowlist_gate(true, false, true, true).is_err());
        let source = include_str!("main.rs");
        assert_eq!(
            source
                .matches("let profile1_validator = consensus_msg_member(\n                    profile1_max_block_bytes.is_some(),\n                    observer_mode,\n                    follower_mode,\n                );")
                .count(),
            1,
            "the gate takes the validator role from consensus_msg_member"
        );
        assert_eq!(
            source
                .matches("env_bool(\"N42_PEER_ALLOWLIST_OFF\"),\n                )?;")
                .count(),
            1,
            "the gate's refusal stops the start"
        );
    }

    /// Second review point 1: behind the list the StarHub needs an explicit
    /// `N42_STARHUB_PORT`.
    #[test]
    fn the_starhub_needs_an_explicit_port_behind_the_list() {
        assert!(starhub_off_behind_allowlist(true, false));
        assert!(!starhub_off_behind_allowlist(true, true));
        assert!(!starhub_off_behind_allowlist(false, false));
        assert!(!starhub_off_behind_allowlist(false, true));
    }
}

#[cfg(test)]
mod starhub_switch_tests {
    use super::{starhub_disabled, starhub_port};

    /// On Profile 1 a value that is not a port stops the start instead of
    /// binding the default port; unset is still the default, and the other
    /// product lines keep their fallback.
    #[test]
    fn an_unreadable_port_stops_a_profile1_node() {
        use std::ffi::OsStr;
        assert_eq!(starhub_port(true, None).unwrap(), 9443);
        assert_eq!(starhub_port(true, Some(OsStr::new("0"))).unwrap(), 0);
        assert_eq!(starhub_port(true, Some(OsStr::new("9740"))).unwrap(), 9740);
        for raw in ["off", "0 ", "-0", "", "65536", "0x0"] {
            let raw = OsStr::new(raw);
            let error = starhub_port(true, Some(raw)).unwrap_err().to_string();
            assert!(error.contains("N42_STARHUB_PORT"), "{raw:?}: {error}");
            assert_eq!(starhub_port(false, Some(raw)).unwrap(), 9443, "{raw:?}");
        }
        // A value that is not Unicode is not a port either.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw = OsStr::from_bytes(b"94\xff43");
            assert!(starhub_port(true, Some(raw)).is_err());
            assert_eq!(starhub_port(false, Some(raw)).unwrap(), 9443);
        }
    }

    /// Port 0 switches the hub off on Profile 1 only; any other port, and
    /// port 0 on the other product lines, starts it as before.
    #[test]
    fn port_zero_switches_the_hub_off_on_profile1_only() {
        assert!(starhub_disabled(true, 0));
        assert!(!starhub_disabled(true, 9443));
        assert!(!starhub_disabled(false, 0));
        assert!(!starhub_disabled(false, 9443));
    }
}

#[cfg(test)]
mod profile1_snapshot_set_tests {
    use super::refuse_profile1_foreign_snapshot_set;
    use alloy_primitives::Address;
    use n42_chainspec::ValidatorInfo;
    use n42_consensus::ValidatorSet;
    use n42_node::persistence::{self, ConsensusSnapshot};
    use n42_primitives::BlsSecretKey;
    use n42_primitives::consensus::QuorumCertificate;

    fn infos(seeds: [u8; 4]) -> Vec<ValidatorInfo> {
        seeds
            .into_iter()
            .enumerate()
            .map(|(index, seed)| ValidatorInfo {
                address: Address::with_last_byte(index as u8),
                bls_public_key: BlsSecretKey::key_gen(&[seed; 32]).unwrap().public_key(),
                p2p_peer_id: None,
            })
            .collect()
    }

    fn snapshot(current: Option<(u64, Vec<ValidatorInfo>, u32)>) -> ConsensusSnapshot {
        ConsensusSnapshot {
            version: 5,
            current_view: 40,
            locked_qc: QuorumCertificate::genesis(),
            last_committed_qc: QuorumCertificate::genesis(),
            consecutive_timeouts: 0,
            timeout_count_view: 0,
            scheduled_epoch_transition: None,
            authorized_verifiers: Vec::new(),
            committed_block_count: 0,
            last_voted_view: 0,
            last_commit_voted_view: 0,
            current_epoch_validators: current,
            execution_validated_head_view: 0,
            execution_validated_head_hash: Default::default(),
        }
    }

    /// The snapshot as `main` gets it: saved, then loaded from the file.
    fn loaded(snapshot: &ConsensusSnapshot) -> (ConsensusSnapshot, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consensus_state.json");
        persistence::save_consensus_state(&path, snapshot).unwrap();
        (
            persistence::load_consensus_state(&path).unwrap().unwrap(),
            dir,
        )
    }

    /// A Profile-1 node starts on its own snapshot (the genesis set, or none
    /// stored) and with no snapshot, and refuses one that names another
    /// key at an index or stages a transition. Any other line restores the
    /// same snapshots as before.
    #[test]
    fn a_profile1_node_refuses_a_snapshot_of_another_set() {
        let genesis = infos([1, 2, 3, 4]);
        let set = ValidatorSet::try_new(&genesis, 1).unwrap();
        let path = std::path::Path::new("consensus_state.json");
        let check = |profile1: bool, snapshot: Option<&ConsensusSnapshot>| {
            refuse_profile1_foreign_snapshot_set(profile1, &set, snapshot, path)
        };

        check(true, None).expect("no snapshot");
        let (own, _dir) = loaded(&snapshot(Some((13, set.validator_infos(), 1))));
        check(true, Some(&own)).expect("the genesis set");
        let (none_stored, _dir) = loaded(&snapshot(None));
        check(true, Some(&none_stored)).expect("epochs off");

        let (foreign, _dir) = loaded(&snapshot(Some((13, infos([1, 2, 9, 4]), 1))));
        let error = check(true, Some(&foreign)).unwrap_err().to_string();
        assert!(
            error.contains("AM5") && error.contains("index 2"),
            "{error}"
        );
        check(false, Some(&foreign)).expect("another line restores it");

        let mut staged = snapshot(Some((13, set.validator_infos(), 1)));
        staged.scheduled_epoch_transition = Some((14, infos([1, 2, 9, 4]), 1));
        let (staged, _dir) = loaded(&staged);
        let error = check(true, Some(&staged)).unwrap_err().to_string();
        assert!(error.contains("scheduled_epoch_transition"), "{error}");
        check(false, Some(&staged)).expect("another line restores it");
    }

    /// #159 review N4: the genesis set built as `main` builds it
    /// (`Profile1Config::consensus_config()`, then `ValidatorSet::try_new`
    /// on its `initial_validators` and `fault_tolerance`) passes the check
    /// against a snapshot of that chain. The snapshot's set is read from
    /// the genesis JSON here, not from the config, so the order, the keys
    /// and f that `main` derives are what is compared.
    #[test]
    fn the_genesis_set_main_builds_passes_the_snapshot_check() {
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../crates/n42-chainspec/testdata/profile1/V1/genesis_8s.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let config = n42_chainspec::profile1::Profile1Config::from_raw_genesis(&raw).unwrap();
        let consensus_config = config.consensus_config();
        let set = ValidatorSet::try_new(
            &consensus_config.initial_validators,
            consensus_config.fault_tolerance,
        )
        .unwrap();

        let from_json: Vec<ValidatorInfo> = raw["config"]["hotstuff"]["validators"]
            .as_array()
            .unwrap()
            .iter()
            .map(|validator| {
                let key: [u8; 48] = hex::decode(
                    validator["blsKey"]
                        .as_str()
                        .unwrap()
                        .trim_start_matches("0x"),
                )
                .unwrap()
                .try_into()
                .unwrap();
                ValidatorInfo {
                    address: validator["address"].as_str().unwrap().parse().unwrap(),
                    bls_public_key: n42_primitives::BlsPublicKey::from_bytes(&key).unwrap(),
                    p2p_peer_id: None,
                }
            })
            .collect();
        assert_eq!(from_json.len(), 4);
        let path = std::path::Path::new("consensus_state.json");
        let check = |snapshot: &ConsensusSnapshot| {
            let (snapshot, _dir) = loaded(snapshot);
            refuse_profile1_foreign_snapshot_set(true, &set, Some(&snapshot), path)
        };

        check(&snapshot(Some((13, from_json.clone(), 1)))).expect("the chain's own snapshot");

        // The same members in another order, another f, and another key at
        // one index are not this chain's set.
        let mut swapped = from_json.clone();
        swapped.swap(0, 3);
        let error = check(&snapshot(Some((13, swapped, 1)))).unwrap_err();
        assert!(error.to_string().contains("AM5"), "{error}");
        let error = check(&snapshot(Some((13, from_json.clone(), 0)))).unwrap_err();
        assert!(error.to_string().contains("AM5"), "{error}");
        let mut foreign = from_json;
        foreign[1].bls_public_key = BlsSecretKey::key_gen(&[9; 32]).unwrap().public_key();
        let error = check(&snapshot(Some((13, foreign, 1))))
            .unwrap_err()
            .to_string();
        assert!(error.contains("index 1"), "{error}");
    }
}

#[cfg(test)]
mod profile1_execution_base_tests {
    use super::*;

    /// A start from genesis; the start from a snapshot is checked where the
    /// snapshot tests open the store of one.
    #[test]
    fn a_profile1_start_uses_the_default_replay_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut genesis = Genesis::default();
        genesis.alloc.insert(
            alloy_primitives::Address::repeat_byte(1),
            alloy_genesis::GenesisAccount::default().with_balance(U256::from(1)),
        );
        let header = Header {
            state_root: gov5_qmdb_genesis_tree(&genesis).unwrap().root().into(),
            ..Default::default()
        };
        let hash = header.hash_slow();
        let path = dir.path().join("gov5_qmdb_branches.bin");
        let base = load_profile1_execution_base(&genesis, 4453, header, hash, &path, &Ok(StoredChain::default())).unwrap();
        assert_eq!(base.store.max_replay_depth(), DEFAULT_QMDB_REPLAY_DEPTH);
    }
}

#[cfg(test)]
mod profile1_epoch_schedule_tests {
    use super::refuse_profile1_epoch_schedule;

    /// An `epoch_schedule.json` stops a Profile-1 node; any other chain
    /// still loads it, and its absence changes nothing.
    #[test]
    fn a_profile1_node_refuses_an_epoch_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("epoch_schedule.json");
        refuse_profile1_epoch_schedule(true, &path).unwrap();
        std::fs::write(&path, "{}").unwrap();
        let error = refuse_profile1_epoch_schedule(true, &path).unwrap_err();
        assert!(error.to_string().contains("AM5"), "{error}");
        refuse_profile1_epoch_schedule(false, &path).unwrap();
    }
}

#[cfg(test)]
mod observer_identity_tests {
    use super::*;
    use n42_twig_core::qmdb_compat::{QmdbEntrySnapshot, QmdbSlotEntry, QmdbSlotSnapshot};
    use std::io::Write;

    #[test]
    fn immediate_persistence_requires_all_three_windows_disabled() {
        assert!(validate_immediate_persistence(0, 0, 0).is_ok());
        assert!(validate_immediate_persistence(1, 0, 0).is_err());
        assert!(validate_immediate_persistence(0, 1, 0).is_err());
        assert!(validate_immediate_persistence(0, 0, 1).is_err());
    }

    #[test]
    fn rpc_state_cache_defaults_bound_block_and_receipt_bytes() {
        let reth = RpcStateCacheArgs::default();
        let n42 = n42_rpc_state_cache_defaults();
        // Byte budgets are what bind at N42 block sizes; the canonical-chain
        // feed would otherwise retain up to 2 GiB + 1 GiB for an hour.
        assert_eq!(n42.max_blocks_bytes, 64 * 1024 * 1024);
        assert_eq!(n42.max_receipts_bytes, 32 * 1024 * 1024);
        assert!(n42.max_blocks_bytes < reth.max_blocks_bytes);
        assert!(n42.max_receipts_bytes < reth.max_receipts_bytes);
        // Everything else stays at reth's defaults.
        assert_eq!(
            RpcStateCacheArgs {
                max_blocks_bytes: reth.max_blocks_bytes,
                max_receipts_bytes: reth.max_receipts_bytes,
                ..n42
            },
            reth
        );
    }

    #[test]
    fn native_producer_accepts_a_head_authenticated_with_a_zero_registry_root_or_none() {
        let genesis = alloy_consensus::Header::default();
        let legacy_genesis = n42_consensus::Gov5NativeHeader {
            header: genesis.clone(),
            mobile_registry_root: None,
        };
        assert_eq!(
            authenticated_native_producer_head(genesis.clone(), legacy_genesis.hash())
                .unwrap()
                .mobile_registry_root,
            None
        );
        let zero_genesis = n42_consensus::Gov5NativeHeader {
            header: genesis.clone(),
            mobile_registry_root: Some(alloy_primitives::B256::ZERO),
        };
        assert_eq!(
            authenticated_native_producer_head(genesis, zero_genesis.hash())
                .unwrap()
                .mobile_registry_root,
            Some(alloy_primitives::B256::ZERO)
        );
        let child = alloy_consensus::Header {
            number: 1,
            ..Default::default()
        };
        // A post-genesis head without the field, as current Gov5 writes it.
        let current_child = n42_consensus::Gov5NativeHeader {
            header: child.clone(),
            mobile_registry_root: None,
        };
        assert_eq!(
            authenticated_native_producer_head(child.clone(), current_child.hash())
                .unwrap()
                .mobile_registry_root,
            None
        );
        // Any other registry root, or a hash of another header, is refused.
        let other_root = n42_consensus::Gov5NativeHeader {
            header: child.clone(),
            mobile_registry_root: Some(alloy_primitives::B256::repeat_byte(0x77)),
        };
        assert!(authenticated_native_producer_head(child.clone(), other_root.hash()).is_err());
        assert!(
            authenticated_native_producer_head(child, alloy_primitives::B256::repeat_byte(0x33))
                .is_err()
        );
    }

    #[test]
    fn secret_hex_supports_file_reference_without_putting_secret_in_environment() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "001122aabb").unwrap();
        let reference = format!("@{}", file.path().display());

        assert_eq!(
            read_secret_hex("N42_TEST_KEY", &reference).unwrap(),
            "001122aabb"
        );
        assert_eq!(read_secret_hex("N42_TEST_KEY", "ffeedd").unwrap(), "ffeedd");
        assert!(read_secret_hex("N42_TEST_KEY", "@").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn secret_hex_refuses_a_key_file_readable_by_group_or_others() {
        use std::os::unix::fs::PermissionsExt;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "  001122aabb  ").unwrap();
        let reference = format!("@{}", file.path().display());
        assert_eq!(
            read_secret_hex("N42_TEST_KEY", &reference).unwrap(),
            "001122aabb"
        );

        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = read_secret_hex("N42_TEST_KEY", &reference)
            .unwrap_err()
            .to_string();
        assert!(error.contains("chmod 600"), "{error}");
        assert!(
            !error.contains("001122aabb"),
            "the error must not echo the key: {error}"
        );
    }

    #[test]
    fn sequential_historical_replay_checkpoints_each_full_and_final_partial_batch() {
        let checkpoints = (1..=10)
            .filter(|position| historical_replay_checkpoint_due(*position, 10, 4))
            .collect::<Vec<_>>();
        assert_eq!(checkpoints, vec![4, 8, 10]);

        assert!((1..=3).all(|position| { historical_replay_checkpoint_due(position, 3, 1) }));
    }

    fn qmdb_portable_fixture() -> tempfile::NamedTempFile {
        let vector: serde_json::Value = serde_json::from_str(include_str!(
            "../../../crates/n42-twig-core/testdata/cross_client_v1.json"
        ))
        .unwrap();
        let encoded = vector["portable"]["hex"].as_str().unwrap();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&hex::decode(encoded).unwrap()).unwrap();
        file.flush().unwrap();
        file
    }

    fn portable_with_entries(entries: &[QmdbEntrySnapshot]) -> QmdbPortableSnapshot {
        QmdbPortableSnapshot {
            chain_id: 1143,
            genesis_hash: [0x11; 32],
            block_number: 1,
            block_hash: [0x22; 32],
            root: [0x33; 32],
            slots: QmdbSlotSnapshot {
                next_slot: entries.len() as u64,
                entries: entries
                    .iter()
                    .enumerate()
                    .map(|(slot, entry)| QmdbSlotEntry {
                        slot: slot as u64,
                        key: entry.key,
                        value: entry.value.clone(),
                        active: entry.active,
                    })
                    .collect(),
            },
            leaf_form: None,
        }
    }

    #[test]
    fn authenticated_prefix_distinguishes_native_and_replay_execution_genesis() {
        let native = n42_twig_core::qmdb_compat::QmdbSnapshot {
            next_slot: 1,
            entries: vec![QmdbEntrySnapshot {
                key: [0x41; 32],
                value: vec![0x01],
                active: true,
            }],
            leaf_form: None,
        };
        let replay = n42_twig_core::qmdb_compat::QmdbSnapshot {
            next_slot: 2,
            entries: vec![
                native.entries[0].clone(),
                QmdbEntrySnapshot {
                    key: [0x42; 32],
                    value: vec![0x02],
                    active: true,
                },
            ],
            leaf_form: None,
        };

        let native_portable = portable_with_entries(&native.entries);
        assert!(portable_has_genesis_prefix(&native_portable, &native));
        assert!(!portable_has_genesis_prefix(&native_portable, &replay));

        let replay_portable = portable_with_entries(&replay.entries);
        assert!(portable_has_genesis_prefix(&replay_portable, &native));
        assert!(portable_has_genesis_prefix(&replay_portable, &replay));

        let mut forged = replay_portable;
        forged.slots.entries[0].value[0] ^= 1;
        assert!(!portable_has_genesis_prefix(&forged, &native));
        assert!(!portable_has_genesis_prefix(&forged, &replay));

        let mut forged_active_bit = portable_with_entries(&replay.entries);
        forged_active_bit.slots.entries[0].active = false;
        assert!(!portable_has_genesis_prefix(&forged_active_bit, &native));
        assert!(!portable_has_genesis_prefix(&forged_active_bit, &replay));
    }

    #[test]
    fn observer_genesis_hash_defaults_to_local_execution_genesis() {
        let local = B256::repeat_byte(0x11);
        assert_eq!(resolve_observer_genesis_hash(local, None).unwrap(), local);
    }

    #[test]
    fn observer_genesis_hash_accepts_explicit_gov5_identity() {
        let configured = B256::repeat_byte(0x22);
        let encoded = format!("{configured:#x}");

        assert_eq!(
            resolve_observer_genesis_hash(B256::ZERO, Some(&encoded)).unwrap(),
            configured
        );
    }

    #[test]
    fn observer_genesis_hash_rejects_malformed_identity() {
        let error = resolve_observer_genesis_hash(B256::ZERO, Some("0x1234")).unwrap_err();
        assert!(error.to_string().contains("N42_INTEROP_GENESIS_HASH"));
    }

    #[test]
    fn profile1_unbound_validator_only_on_profile1_without_bindings() {
        // Profile-1 validator, several validators, no bindings, no opt-in.
        assert!(profile1_unbound_validator(true, false, 4, true, false));
        // Other chains keep transport-level authentication.
        assert!(!profile1_unbound_validator(false, false, 4, true, false));
        // Explicit bindings keep the PeerId check.
        assert!(!profile1_unbound_validator(true, false, 4, false, false));
        // The explicit deterministic opt-in keeps the old n42-26-only runs.
        assert!(!profile1_unbound_validator(true, false, 4, true, true));
        // A single validator needs no peer authentication; observers and
        // followers have their own (signing-free) handling.
        assert!(!profile1_unbound_validator(true, false, 1, true, false));
        assert!(!profile1_unbound_validator(true, true, 4, true, false));
    }

    /// Every Profile-1 node is a participant, and an observer is none: the
    /// observer's import path never runs there.
    #[test]
    fn no_observer_starts_on_profile1() {
        assert!(ensure_observer_takes_no_part(true, true).is_err());
        assert!(ensure_observer_takes_no_part(true, false).is_ok());
        assert!(ensure_observer_takes_no_part(false, true).is_ok());
        let source = include_str!("main.rs");
        let start: String = [
            "let h2_v4_participant = env_bool(\"N42_GOV5_H2_PARTICIPANT\") ",
            "|| profile1_node;\n        ensure_observer_takes_no_part(observer_mode, h2_v4_participant)?;",
        ]
        .concat();
        assert_eq!(source.matches(&start).count(), 1);
    }

    #[test]
    fn follower_mode_is_profile1_keyless_and_not_an_observer() {
        assert!(!resolve_follower_mode(false, true, false, true).unwrap());
        assert!(resolve_follower_mode(true, true, false, false).unwrap());
        let refused = |profile1, observer, key| {
            resolve_follower_mode(true, profile1, observer, key).unwrap_err().to_string()
        };
        assert!(refused(false, false, false).contains("Profile-1 entry form"));
        assert!(refused(true, true, false).contains("N42_OBSERVER_MODE"));
        assert!(refused(true, false, true).contains("no validator key"));
    }

    #[test]
    fn a_profile1_validator_without_a_key_is_refused() {
        let error = ensure_random_key_allowed(true, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("no validator key configured on a Profile-1 genesis"),
            "{error}"
        );
        assert!(error.contains("N42_FOLLOWER_MODE=1"), "{error}");
        // Keyless roles and legacy (dev) geneses keep the random key.
        assert!(ensure_random_key_allowed(true, true).is_ok());
        assert!(ensure_random_key_allowed(false, false).is_ok());
        assert!(ensure_random_key_allowed(false, true).is_ok());
    }

    #[test]
    fn gov5_header_profile_is_identity_bound_and_observer_only() {
        assert_eq!(
            resolve_header_profile(false, false, None).unwrap(),
            N42HeaderProfile::Ethereum
        );
        assert!(resolve_header_profile(false, true, Some("0x01")).is_err());
        assert!(resolve_header_profile(true, true, None).is_err());
        assert_eq!(
            resolve_header_profile(true, true, Some("0x01")).unwrap(),
            N42HeaderProfile::Gov5H2
        );
    }

    #[test]
    fn authenticated_bootstrap_bundle_is_allowed_for_observers_and_participants() {
        assert!(bootstrap_bundle_mode_allowed(
            true,
            false,
            N42HeaderProfile::Gov5H2
        ));
        assert!(bootstrap_bundle_mode_allowed(
            false,
            true,
            N42HeaderProfile::Gov5H2
        ));
        assert!(!bootstrap_bundle_mode_allowed(
            false,
            false,
            N42HeaderProfile::Gov5H2
        ));
        assert!(!bootstrap_bundle_mode_allowed(
            true,
            false,
            N42HeaderProfile::Ethereum
        ));
    }

    #[test]
    fn gov5_execution_activates_pos_at_genesis() {
        let mut chain = ChainSpec::default();
        activate_gov5_pos_execution(&mut chain);

        assert!(chain.is_paris_active_at_block(0));
        assert_eq!(
            chain.paris_block_and_final_difficulty,
            Some((0, U256::ZERO))
        );
        assert_eq!(
            chain.genesis.config.terminal_total_difficulty,
            Some(U256::ZERO)
        );
        assert_eq!(chain.genesis.config.merge_netsplit_block, Some(0));
    }

    #[test]
    fn observer_qmdb_bootstrap_accepts_exact_checkpoint_identity() {
        let fixture = qmdb_portable_fixture();
        let genesis_hash = "0x1100000000000000000000000000000000000000000000000000000000000000"
            .parse()
            .unwrap();
        let block_hash = "0x2200000000000000000000000000000000000000000000000000000000000000"
            .parse()
            .unwrap();
        let root = "0xbd6c73b724bc0a38c7efa81c2088bfc805d12faa6d12f188b714ebd1e717c646"
            .parse()
            .unwrap();

        let checkpoint = verify_observer_qmdb_bootstrap(
            fixture.path(),
            1143,
            genesis_hash,
            42,
            block_hash,
            root,
        )
        .unwrap();

        assert_eq!(checkpoint.block_number, 42);
        assert_eq!(checkpoint.next_slot, 3);
        assert_eq!(checkpoint.live_count, 1);
    }

    #[test]
    fn bounded_qmdb_execution_checkpoint_materializes_after_authentication() {
        let fixture = qmdb_portable_fixture();
        let genesis_hash = "0x1100000000000000000000000000000000000000000000000000000000000000"
            .parse()
            .unwrap();
        let block_hash = "0x2200000000000000000000000000000000000000000000000000000000000000"
            .parse()
            .unwrap();
        let root = "0xbd6c73b724bc0a38c7efa81c2088bfc805d12faa6d12f188b714ebd1e717c646"
            .parse()
            .unwrap();
        let (portable, checkpoint) = load_qmdb_execution_checkpoint(
            fixture.path(),
            1143,
            genesis_hash,
            42,
            block_hash,
            root,
            3,
            1024 * 1024,
        )
        .unwrap();
        assert_eq!(B256::from(portable.block_hash), block_hash);
        assert_eq!(B256::from(portable.root), root);
        assert_eq!(checkpoint.next_slot, 3);

        let error = load_qmdb_execution_checkpoint(
            fixture.path(),
            1143,
            genesis_hash,
            42,
            block_hash,
            root,
            2,
            1024 * 1024,
        )
        .unwrap_err();
        assert!(error.to_string().contains("materialization limit"));
    }

    #[test]
    fn observer_qmdb_bootstrap_rejects_mismatched_checkpoint_metadata() {
        let fixture = qmdb_portable_fixture();
        let genesis_hash = "0x1100000000000000000000000000000000000000000000000000000000000000"
            .parse()
            .unwrap();
        let block_hash = "0x2200000000000000000000000000000000000000000000000000000000000000"
            .parse()
            .unwrap();

        let error = verify_observer_qmdb_bootstrap(
            fixture.path(),
            1143,
            genesis_hash,
            42,
            block_hash,
            B256::repeat_byte(0xff),
        )
        .unwrap_err();

        assert!(error.to_string().contains("N42_QMDB_BOOTSTRAP_ROOT"));
    }

    #[test]
    fn finalized_range_must_end_at_qmdb_checkpoint() {
        let hash = B256::repeat_byte(0x22);
        let root = B256::repeat_byte(0x33);
        let range = FinalizedRangeVerification {
            chain_id: 1143,
            genesis_hash: B256::repeat_byte(0x11),
            from_block: 7,
            to_block: 9,
            block_count: 3,
            transaction_count: 4,
            first_parent_hash: B256::repeat_byte(0x06),
            last_block_hash: hash,
            last_state_root: root,
            last_receipts_root: B256::repeat_byte(0x44),
        };
        let checkpoint = QmdbPortableVerification {
            chain_id: 1143,
            genesis_hash: [0x11; 32],
            block_number: 9,
            block_hash: hash.into(),
            root: root.into(),
            next_slot: 10,
            live_count: 8,
        };
        ensure_finalized_range_matches_qmdb(&range, &checkpoint).unwrap();

        let mut wrong = range;
        wrong.last_state_root = B256::ZERO;
        assert!(ensure_finalized_range_matches_qmdb(&wrong, &checkpoint).is_err());
    }
}

#[cfg(test)]
mod am50_start_guard_tests {
    use super::refuse_profile1_unverified_restart;
    use n42_consensus::{RestartView, RestartViewSource};

    fn restart(lock: Option<u64>, committed: Option<u64>) -> RestartView {
        RestartView {
            persisted: 40,
            view: 49,
            source: if lock.is_some() {
                RestartViewSource::UnverifiedLock
            } else {
                RestartViewSource::Certificate
            },
            unverified_lock: lock,
            unverified_committed: committed,
        }
    }

    /// AM50 item 7 as code (PR #170 second review, item 4): a Profile-1
    /// node refuses a restart that marked its lock or its committed QC
    /// unverified; a verified restart starts, and off Profile 1 the marks
    /// are AM50's ruled path.
    #[test]
    fn a_profile1_start_refuses_an_unverified_restored_qc() {
        for (lock, committed) in [(Some(48), None), (None, Some(47)), (Some(48), Some(47))] {
            let error = refuse_profile1_unverified_restart(true, &restart(lock, committed), false)
                .unwrap_err()
                .to_string();
            assert!(error.contains("AM50 item 7"), "{error}");
            refuse_profile1_unverified_restart(false, &restart(lock, committed), true).unwrap();
        }
        refuse_profile1_unverified_restart(true, &restart(None, None), false).unwrap();
        let error = refuse_profile1_unverified_restart(true, &restart(None, None), true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("marks its lock unverified"), "{error}");
    }

    /// Durability audit F5 and F6: the start without a snapshot restores the
    /// durable lock before the restart view, and the floor of a lost vote log
    /// is raised to the snapshot's view before it is journalled.
    #[test]
    fn a_start_with_a_lost_file_keeps_the_lock_and_the_view_bound() {
        let source = include_str!("main.rs");
        let body = &source[..source.find("#[cfg(test)]").unwrap()];
        let fresh = body
            .find("ConsensusEngine::with_epoch_manager_and_vote_log(")
            .unwrap();
        let lock = body
            .find("engine.restore_lock_without_snapshot(")
            .expect("lock restored");
        let restart = body.find("orchestrator.restore_restart_view()").unwrap();
        assert!(fresh < lock && lock < restart);
        let raised = body
            .find("persistence::raise_floor_to_snapshot(")
            .expect("floor raised");
        assert!(raised < body.find("vote_log.record_vote_floor(floor)").unwrap());
        // A cut-off vote log is refused before anything reads or extends it.
        let cut = body
            .find("persistence::refuse_cut_vote_log(")
            .expect("cut log refused");
        assert!(
            body[..cut]
                .trim_end()
                .ends_with("if profile1_node && !observer_mode {")
        );
        let classified = body
            .find("persistence::classify_journal_at_start(")
            .unwrap();
        assert!(cut < classified);
        // It is told of the operator's floor, and only a member with others in its
        // set may wait beside a lock alone. No other plan than to wait signs then.
        assert!(body.find("persistence::operator_vote_floor_from_env()").unwrap() < classified);
        let code: String = body.split_whitespace().collect();
        assert!(code.contains(
            "letmay_wait=profile1_node&&!observer_mode&&!follower_mode&&initial_validator_set.len()>1;"
        ));
        assert!(code.contains(
            "persistence::refuse_signing_with_a_lock_alone(lock_alone,vote_floor_plan)\
             .map_err(|e|eyre::eyre!(\"refusingtostart:{e}\"))?;ifabstain_path{\
             persistence::watch_own_key(&mutconsensus_engine,&vote_log_path)\
             .map_err(|e|eyre::eyre!(\"refusingtostart:{e}\"))?;}matchvote_floor_plan{"
        ));
        // Profile 1 refuses a floor for a lost vote log before anything
        // records the floor or creates a log.
        let refused = body
            .find("persistence::refuse_floor_for_lost_vote_log(")
            .expect("refusal wired");
        assert!(
            body[..refused]
                .trim_end()
                .ends_with("if profile1_node && !observer_mode && !follower_mode {")
        );
        assert!(body.find("persistence::operator_vote_floor_from_env()").unwrap() < refused);
        assert!(refused < body.find("persistence::begin_vote_floor_request(").unwrap());
        assert!(refused < body.find("persistence::FileVoteLog::open(").unwrap());
        // Votes without a snapshot are refused before anything is written, and
        // the first snapshot is written before the orchestrator runs.
        let unsaved = body
            .find("persistence::refuse_votes_without_snapshot(")
            .expect("missing snapshot refused");
        assert!(unsaved < refused);
        assert!(body[..unsaved].trim_end().ends_with("if !observer_mode {"));
        let first = body
            .find("orchestrator.save_first_snapshot()")
            .expect("first snapshot wired");
        assert!(restart < first);
        assert!(first < restart + body[restart..].find("orchestrator.run().await").unwrap());
        // So does a lost lock file.
        let lost = body
            .find("persistence::refuse_missing_lock_file(")
            .expect("lock file check wired");
        assert!(
            body[..lost]
                .trim_end()
                .ends_with("if profile1_node && !observer_mode && !follower_mode {")
        );
        assert!(lost < refused);
        // The stored header views are checked before the floor is planned and
        // journalled (devlog-294).
        let stored = body
            .find("persistence::check_stored_views(")
            .expect("stored view check wired");
        // A follower's floor too, but a follower without one starts as before.
        let guard: String = body[..stored].split_whitespace().collect();
        assert!(guard.ends_with(
            "&&!observer_mode&&(!follower_mode||start_floor.is_some()){checked_start="
        ));
        assert!(stored < body.find("persistence::plan_vote_floor(").unwrap());
        let journalled = body.find("vote_log.record_vote_floor(floor)").unwrap();
        assert!(stored < journalled);
        // Floor 0 is made durable before anything is signed.
        let new_key = body
            .find("vote_log_file.mark_new_key(")
            .expect("new-key marker wired");
        assert!(stored < new_key && new_key < restart);
        // In one write, not after another one of the floor.
        let one: String = body[..new_key].split_whitespace().collect();
        assert!(one.ends_with("iffloor==0&&abstain_path{"));
        let other: String = body[new_key..journalled].split_whitespace().collect();
        assert!(other.ends_with("}else{"), "{other}");
        assert!(body.find("persistence::journal_beside_snapshot(").unwrap() < refused);
    }

    /// A floor is decided on before anything is written; that the member waits with it is
    /// the first write. It is held against what is stored before the wait begins, and only
    /// the flag of this command lets a floor come from reports.
    #[test]
    fn a_given_floor_is_the_first_write_of_a_start() {
        let source = include_str!("main.rs");
        let code: String = source[..source.find("#[cfg(test)]").unwrap()]
            .split_whitespace()
            .collect();
        let at = |part: &str| {
            assert_eq!(code.matches(part).count(), 1, "{part}");
            code.find(part).unwrap()
        };
        // The note of the first start stands before everything.
        let noted = at("first_start::begin(&data_dir,");
        assert!(noted < at("floor_given.record(&vote_log_path)"));
        assert!(noted > at("persistence::check_cp1_vote_floor(persistence::VoteFloorPlan::Floor(floor),journal_state"));
        let order = [
            at("persistence::classify_journal_at_start("),
            at("letfloor_given=ifmay_wait{letfirst_start="),
            at("letstart_floor=floor_given.beside(operator_vote_floor);"),
            at("floor_given.record(&vote_log_path)"),
            at("persistence::record_started(&vote_log_path)"),
            at("iffloor_given.waits{given_floor::prove_given_floor(&vote_log_path,highest)"),
            at("journal_state=checked_start.journal;"),
            at("persistence::VoteFloorPlan::Abstain=>{ifgiven_floor::floor_from_reports_allowed(){consensus_engine.allow_floor_from_reports();}"),
        ];
        assert!(order.is_sorted(), "{order:?}");
        assert_eq!(code.matches("allow_floor_from_reports()").count(), 2);
        // A member looks for its own key from its start on.
        assert!(
            at("ifabstain_path{persistence::watch_own_key(&mutconsensus_engine,&vote_log_path)")
                < at("matchvote_floor_plan{")
        );
        // The first start of a chain: the head is that of the import, before the first
        // write; the floor is held against what is stored before the wait is over.
        let first = [
            at("cp1_anchor::Cp1Anchor::first_start_floor(&data_dir,chain_id,genesis_hash,head)"),
            order[3],
            at("given_floor::lies_above(floor,highest())"),
            at(".begin_first_start()"),
            at("journal_state=checked_start.journal;"),
            at("persistence::plan_vote_floor("),
        ];
        assert!(first.is_sorted(), "{first:?}");
        assert!(at("given_floor::check_only_validator(") < order[3]);
        at("elseifonly_validator_lost{given_floor::check_only_validator_followed_nothing(");
        // After it the floor of the command is `start_floor`, none where the member waits.
        let after = &code[order[2] + 60..];
        assert_eq!(after.matches("operator_vote_floor").count(), 3, "the bound of an import, the note of the command, a log line");
    }

    /// Every start that may sign marks the directory after its journal checks and
    /// before its first write there, and ends if it cannot.
    #[test]
    fn a_start_marks_the_directory_before_it_writes() {
        let source = include_str!("main.rs");
        let code: String = source[..source.find("#[cfg(test)]").unwrap()]
            .split_whitespace()
            .collect();
        let marked = code
            .find("if!observer_mode{persistence::record_started(&vote_log_path).map_err(")
            .expect("marker wired");
        assert_eq!(code.matches("persistence::record_started(").count(), 1);
        let end = marked
            + code[marked..]
                .find(")?;")
                .expect("a failure ends the start");
        for before in [
            "persistence::refuse_restore_corruption_marker(",
            "persistence::refuse_cut_vote_log(",
            "persistence::classify_journal_at_start(",
            "persistence::refuse_votes_without_snapshot(",
            "persistence::refuse_missing_lock_file(",
            "persistence::refuse_older_vote_log(",
            "persistence::refuse_floor_for_lost_vote_log(",
            "persistence::check_cp1_vote_floor(",
        ] {
            assert!(code.find(before).expect(before) < marked, "{before}");
        }
        for after in [
            "persistence::begin_vote_floor_request(",
            "=open_block_journal(",
            "=open_native_header_store(",
            "persistence::FileVoteLog::open(",
            "vote_log_file.mark_new_key(",
            "vote_log_file.mark_journal_open(",
            "persistence::begin_abstention(",
        ] {
            assert!(end < code.find(after).expect(after), "{after}");
        }
        // The execution layer's directories, before the floor is planned.
        let above = code
            .find("dir_lock::sync_directories_above(&dir)")
            .expect("wired");
        assert!(end < above && above < code.find("persistence::plan_vote_floor(").unwrap());
    }

    /// The network knows before it takes a message whether this member may
    /// abstain.
    #[test]
    fn the_network_is_told_of_an_abstention_before_it_starts() {
        let source = include_str!("main.rs");
        let body = &source[..source.find("#[cfg(test)]").unwrap()];
        let code: String = body.split_whitespace().collect();
        let told = code
            .find(
                "engine_marks.set_abstaining(resolved_my_index\
                 .filter(|_|!journal_state.rules_out_abstention()),);",
            )
            .expect("told");
        let read = code
            .find("persistence::journal_beside_snapshot(")
            .expect("journal read");
        assert!(read < told);
        // Other ways to start build a service of their own before this one.
        let built = code
            .find("NetworkService::new_profile1_participant(")
            .expect("a member's service");
        for later in [
            ".check_messages(",
            "net_service.listen_on(",
            "net_service.run()",
        ] {
            assert!(told < built + code[built..].find(later).expect(later), "{later}");
        }
    }

    /// An unfinished import is refused before a directory is opened.
    #[test]
    fn an_unfinished_import_is_refused_first() {
        let source = include_str!("main.rs");
        let body = &source[..source.find("#[cfg(test)]").unwrap()];
        let refused = body
            .find("cp1_import::refuse_unfinished_import(")
            .expect("wired");
        for later in [
            "header_window::check_datadir_at(",
            "cli.run_with_components::<N42Node>(",
            "dir_lock::hold_for_process_life(",
        ] {
            assert!(refused < body.find(later).expect(later), "{later}");
        }
        let held = body.find("dir_lock::hold_for_process_life(").unwrap();
        assert!(body[held..].contains("cp1_import::refuse_unfinished_import("));
        // A retired directory in both places as well, before the role is read.
        let retired: Vec<_> = body
            .match_indices("persistence::refuse_retired(")
            .map(|(at, _)| at)
            .collect();
        assert_eq!(retired.len(), 2);
        assert!(retired[0] < held && held < retired[1]);
        let role = held + body[held..].find("let observer_mode =").unwrap();
        assert!(retired[1] < role);
    }

    /// The room on the disks is asked for before a start opens anything, watched once the
    /// directory is locked, and looked at last of all.
    #[test]
    fn the_disk_guard_is_wired() {
        let source = include_str!("main.rs");
        let body = &source[..source.find("#[cfg(test)]").unwrap()];
        let mut from = 0;
        for next in [
            "disk_guard::take_limit(",
            "parse_from(args)",
            "disk_guard.check_start()",
            "cp1_import::refuse_unfinished_import(",
            "header_window::check_datadir_at(",
            "cli.run_with_components::<N42Node>(",
            "dir_lock::hold_for_process_life(",
            "guard.start(&data_dir)?",
            "persistence::record_started(",
            "persistence::FileVoteLog::open(",
            ".with_no_records(guard.no_records())",
            "wait_for_evidence(&resolver,",
            "wait_for_evidence(&halt,",
            "guard.stopped() => Ok(())",
            "disk_guard.end_if_stopped()",
            "std::process::exit(1)",
        ] {
            from += body[from..].find(next).unwrap_or_else(|| panic!("{next}")) + next.len();
        }
        assert_eq!(body.matches("FileVoteLog::open(").count(), 1);
    }

    /// The network knows the highest stored commit before it takes a block.
    #[test]
    fn the_network_is_told_of_the_stored_commit_before_it_starts() {
        let source = include_str!("main.rs");
        let body = &source[..source.find("#[cfg(test)]").unwrap()];
        let code: String = body.split_whitespace().collect();
        let told = code
            .find(
                "net_service.note_committed_view(stored_view::stored_commit_view(\
                 &vote_log_path,snapshot.as_ref(),));",
            )
            .expect("told");
        let built = code
            .find("NetworkService::new_profile1_participant(")
            .expect("a member's service");
        for later in ["net_service.listen_on(", "net_service.run()"] {
            let later = code[built..].find(later).expect(later);
            assert!(told < built + later);
        }
    }

    /// The consensus directory is locked before its first use by the node.
    #[test]
    fn the_consensus_directory_is_locked_first() {
        let source = include_str!("main.rs");
        let body = &source[..source.find("#[cfg(test)]").unwrap()];
        let named = "let data_dir: PathBuf = std::env::var(\"N42_DATA_DIR\")";
        assert_eq!(body.matches(named).count(), 1);
        let start = &body[body.find(named).unwrap() + named.len()..];
        let first_use = start.find("data_dir").expect("used");
        assert!(
            start[..first_use].ends_with("dir_lock::hold_for_process_life(&"),
            "used before it is locked"
        );
    }

    /// The guards are wired: the restore corruption marker refuses before
    /// either engine constructor runs (every start path), and the Profile-1
    /// guard follows the restart view, once.
    #[test]
    fn the_am50_start_guards_are_wired() {
        let source = include_str!("main.rs");
        let body = &source[..source.find("#[cfg(test)]").unwrap()];
        let marker = body
            .find("persistence::refuse_restore_corruption_marker(&vote_log_path)")
            .expect("marker check wired");
        assert_eq!(body.matches("refuse_restore_corruption_marker(").count(), 1);
        for constructor in [
            "ConsensusEngine::with_recovered_state_and_vote_log(",
            "ConsensusEngine::with_epoch_manager_and_vote_log(",
            "persistence::FileVoteLog::open(",
        ] {
            let at = body.find(constructor).expect(constructor);
            assert!(marker < at, "{constructor} runs after the marker check");
        }
        // The operator floor's request is durable before the vote log exists,
        // and ends only after the floor is journalled.
        let begin = body.find("persistence::begin_vote_floor_request(").expect("request wired");
        // The loss record holds for every start that journals a floor, a
        // follower's too; the abstention reads what is stored here.
        let older = body
            .find("persistence::refuse_older_vote_log(")
            .expect("loss record wired");
        assert!(body[..older].trim_end().ends_with("if !observer_mode {"));
        assert!(older < begin);
        let noted = body
            .find(".map(|views| views.for_reports_floor())")
            .unwrap();
        assert!(noted < body.find("persistence::begin_abstention(").unwrap());
        // CP1 refuses a floor before it is recorded.
        assert!(body.find("persistence::check_cp1_vote_floor(").unwrap() < begin);
        assert_eq!(body.matches("persistence::check_cp1_vote_floor(").count(), 3);
        assert_eq!(body.matches("persistence::begin_vote_floor_request(").count(), 1);
        assert!(body[..begin].trim_end().ends_with("if !observer_mode {"));
        assert_eq!(body.matches("persistence::finish_vote_floor_request(").count(), 1);
        assert!(marker < begin && begin < body.find("persistence::FileVoteLog::open(").unwrap());
        assert!(begin < body.find("let block_journal = open_block_journal(").unwrap());
        let journalled = body.find("vote_log.record_vote_floor(floor)").unwrap();
        let end = body.find("persistence::finish_vote_floor_request(").expect("request ended");
        let set = body.find("consensus_engine.set_vote_floor(floor)").unwrap();
        assert!(journalled < end && end < set);
        // The CP1 anchor is required by the restored lock, not by a missing
        // journal or snapshot (devlog-289).
        let anchor = body.find("let cp1_anchor_qc = if profile1_node {").unwrap();
        let read: String = body[anchor..].split_whitespace().collect();
        let end = read.find("StartAnchor::default()").unwrap();
        assert!(
            read[..end].contains("),consensus_engine.locked_qc().view==0,cp1_start.is_some(),)")
        );
        // The committed head is offered it at every start (ruling 60).
        assert!(body.contains("cp1_anchor: cp1_anchor_qc.committed.clone(),"));
        assert!(body.contains(".with_start(seed.commit, inputs.head)"));
        // The commits that waited in the last run are a source, and an unread file is told of.
        assert!(body.contains("waiting: waiting.commits,"));
        assert!(body.contains(".with_unread_waiting_file(waiting.unread)"));
        assert!(body.contains("let untold = seed.untold(&inputs);"));
        assert!(body.contains(".with_untold_commit(untold)"));
        assert!(body.contains("cp1_anchor_qc.committed.as_ref().and_then(|at| at.height),"));
        assert!(body.contains("if let Some(qc) = cp1_anchor_qc.adopt.clone() {"));
        let restore = body.find("orchestrator.restore_restart_view()").unwrap();
        let guard = body
            .find("refuse_profile1_unverified_restart(\n                    profile1_node,")
            .expect("Profile-1 guard wired");
        assert!(restore < guard);
        assert_eq!(
            body.matches("refuse_profile1_unverified_restart(\n                    profile1_node")
                .count(),
            1
        );
    }
}
