//! A Profile-1 chain through reth: V1's `genesis_8s.json` (plus V3's funded
//! sender) -> blocks 1, 2, 3, each produced the way a leader produces it
//! (executed on the engine's state, QMDB root and native receipts root,
//! sealed into the 24-element header by
//! `n42_network::seal_built_payload_for_profile1`), sent over the gov5 wire,
//! decoded and admitted by the Profile-1 header gate, turned into its Engine
//! payload and validated by reth's engine validator with N42's consensus,
//! engine validator and QMDB state-root strategy. Both blocks are then made
//! canonical as a forkchoice update does and persisted, and read back from
//! the provider under their Profile-1 hashes.
//!
//! Deferred execution (A10/AM25): each header carries its parent's five
//! execution fields, written by the leader's seal from the executed-fields
//! registry; the leader files the block's own result under the sealed hash.
//! The engine's QMDB state-root job checks the carried fields against this
//! node's result for the parent and files the block's own again, which must
//! be the same result the leader filed.

#[path = "common/writable_chain.rs"]
mod writable_chain;

use alloy_consensus::{BlockBody, EMPTY_OMMER_ROOT_HASH, Header, proofs};
use alloy_eips::{
    eip2718::Decodable2718,
    eip4895::{Withdrawal, Withdrawals},
};
use alloy_primitives::{Address, B256, Bloom};
use alloy_rpc_types_engine::ExecutionData;
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, Profile1Config, Profile1Header};
use n42_consensus::N42HeaderProfile;
use n42_execution::N42EvmConfig;
use n42_node::{
    engine_types::N42EngineTypes, engine_validator::N42EngineValidator,
    qmdb_state::gov5_block_operations, qmdb_state_root::Gov5QmdbStateRootStore,
};
use n42_primitives::BlsSecretKey;
use n42_tx_types::{Block, N42TxEnvelope};
use reth_chain_state::{ExecutedBlock, NewCanonicalChain};
use reth_chainspec::{ChainSpec, EthChainSpec};
use reth_engine_tree::tree::{
    EngineApiTreeState, TreeConfig,
    payload_validator::{BasicEngineValidator, BlockOrPayload, TreeCtx},
};
use reth_evm::execute::{BasicBlockExecutor, Executor};
use reth_primitives_traits::{RecoveredBlock, SealedHeader, SignedTransaction};
use reth_provider::{
    BlockHashReader, BlockNumReader, HeaderProvider, SaveBlocksInput,
    providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
};
use reth_storage_api::StateProviderFactory;
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

#[path = "common/mismatch_log.rs"]
mod mismatch_log;

fn read_json(path: PathBuf) -> Value {
    serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .expect("json")
}

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// V1's test genesis plus V3's funded sender.
fn genesis() -> Value {
    let mut genesis =
        read_json(manifest().join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json"));
    let v3 = read_json(manifest().join("testdata/profile1/gov5/V3/main.json"));
    for (who, account) in v3["allocAdditions"].as_object().expect("allocAdditions") {
        genesis["alloc"][who] = account.clone();
    }
    genesis
}

/// The raw transactions of V3 `main.json` case `case`.
fn v3_transactions(case: &str) -> Vec<N42TxEnvelope> {
    let v3 = read_json(manifest().join("testdata/profile1/gov5/V3/main.json"));
    let block = v3["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["case"] == case)
        .expect(case);
    block["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|raw| {
            let bytes = alloy_primitives::hex::decode(raw.as_str().unwrap()).unwrap();
            N42TxEnvelope::decode_2718(&mut bytes.as_slice()).expect("a V3 transaction")
        })
        .collect()
}

/// The validators' test BLS secret keys of V1, by index.
fn validator_keys() -> Vec<BlsSecretKey> {
    let v1 = read_json(manifest().join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json"));
    v1["validators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|validator| {
            let bytes: [u8; 32] = alloy_primitives::hex::decode(
                validator["blsSecretKey"].as_str().unwrap(),
            )
            .unwrap()
            .try_into()
            .unwrap();
            BlsSecretKey::from_bytes(&bytes).unwrap()
        })
        .collect()
}

/// A8: `devBlockReward` to the coinbase and to the faucet.
fn rewards(config: &Profile1Config, coinbase: Address) -> Vec<n42_consensus::Gov5Reward> {
    [coinbase, config.dev_faucet_address]
        .map(|address| n42_consensus::Gov5Reward {
            address,
            amount: config.dev_block_reward,
        })
        .to_vec()
}

/// What the leader of `view` builds on `parent`: the block executed on the
/// engine's state of the parent, sealed into its Profile-1 header.
struct Produced {
    header: Profile1Header,
    transactions: Vec<N42TxEnvelope>,
    rewards: Vec<n42_consensus::Gov5Reward>,
    payload: ExecutionData,
    qmdb_root: B256,
    /// The builder's standard payload, before sealing.
    standard: ExecutionData,
    leader: usize,
    /// The block's own result, which its child carries.
    own: n42_consensus::ExecutedFields,
}

#[allow(clippy::too_many_arguments)]
fn produce(
    spec: &Arc<ChainSpec>,
    config: &Profile1Config,
    evm: &N42EvmConfig,
    tree: &mut n42_twig_core::qmdb_compat::QmdbCompatTree,
    state: reth_storage_api::StateProviderBox,
    parent: &Profile1Header,
    view: u64,
    transactions: Vec<N42TxEnvelope>,
    keys: &[BlsSecretKey],
    tamper: impl FnOnce(&mut Vec<Withdrawal>),
) -> eyre::Result<Produced> {
    let leader = (view % config.validators.len() as u64) as usize;
    let coinbase = config.validators[leader].address;
    // `tamper` stands for a leader paying other rewards: it builds,
    // executes and seals the block over the withdrawals it chose.
    let mut withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&rewards(config, coinbase))?;
    tamper(&mut withdrawals);
    let rewards = n42_consensus::gov5_withdrawals_to_rewards(&withdrawals);
    let number = parent.header.number + 1;
    // AM27 (A17/B4): the next slot on the genesis grid.
    let timestamp = parent.header.timestamp + config.block_interval_ms / 1000;
    let base_fee = parent
        .header
        .next_block_base_fee(spec.base_fee_params_at_timestamp(timestamp))
        .expect("London");
    // The builder's standard header: execution inputs as the leader sets
    // them; the result fields are filled in after execution.
    let mut header = Header {
        parent_hash: parent.hash(),
        ommers_hash: EMPTY_OMMER_ROOT_HASH,
        beneficiary: coinbase,
        transactions_root: proofs::calculate_transaction_root(&transactions),
        withdrawals_root: Some(proofs::calculate_withdrawals_root(&withdrawals)),
        number,
        gas_limit: config.gas_limit,
        timestamp,
        base_fee_per_gas: Some(base_fee),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(B256::ZERO),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        ..Default::default()
    };
    let senders = transactions
        .iter()
        .map(|tx| tx.try_recover())
        .collect::<Result<Vec<_>, _>>()?;
    let block = RecoveredBlock::new_unhashed(
        Block {
            header: header.clone(),
            body: BlockBody {
                transactions: transactions.clone(),
                ommers: Vec::new(),
                withdrawals: Some(Withdrawals::new(withdrawals.clone())),
            },
        },
        senders,
    );
    let db = reth_evm::database::StateProviderDatabase::new(
        <reth_storage_api::StateProviderBox as reth_storage_api::StateProvider>::into_evm_state_provider(state),
    );
    let output = BasicBlockExecutor::new(evm.clone(), db).execute(&block)?;
    assert!(output.result.receipts.iter().all(|receipt| receipt.success));
    let operations = gov5_block_operations(&output.state, &[], spec, timestamp);
    let qmdb_root = B256::from(tree.apply_sorted_ops(operations)?);
    let receipts_root = n42_network::gov5_native_receipts_root(&output.result.receipts);
    let own = n42_consensus::ExecutedFields {
        state_root: qmdb_root,
        receipts_root,
        logs_bloom: output
            .result
            .receipts
            .iter()
            .fold(Bloom::ZERO, |bloom, receipt| {
                bloom | alloy_primitives::logs_bloom(receipt.logs.iter())
            }),
        gas_used: output.result.gas_used,
        requests_hash: output.result.requests.requests_hash(),
    };
    // The builder's payload holds the block's own result.
    header.gas_used = own.gas_used;
    header.logs_bloom = own.logs_bloom;
    header.requests_hash = Some(own.requests_hash);
    let standard = Block {
        header,
        body: BlockBody {
            transactions: transactions.clone(),
            ommers: Vec::new(),
            withdrawals: Some(Withdrawals::new(withdrawals)),
        },
    };
    let execution = ExecutionData::from_block_unchecked(standard.header.hash_slow(), &standard);
    assert_eq!(
        n42_network::profile1_built_own_fields(&execution, qmdb_root, receipts_root),
        own,
        "the leader reads its own result from its builder's payload"
    );
    // A10/AM25: the seal writes the parent's result.
    let carried = n42_consensus::executed_fields(&parent.hash()).expect("the parent's result");
    let built = n42_network::seal_built_payload_for_profile1(
        &execution,
        view,
        None,
        &carried,
        B256::ZERO,
        &keys[leader],
    )?;
    assert!(
        n42_network::profile1_seal_preserves_execution_input(&execution, &built.payload),
        "the seal changes no execution input: the leader's execution stands for the sealed block"
    );
    assert_eq!(n42_consensus::ExecutedFields::carried_by(&built.header.header), carried);
    // The leader files its own result under the sealed hash at once.
    n42_consensus::remember_executed_fields(built.header.hash(), own)?;
    built
        .header
        .verify_seal(&keys[leader].public_key())
        .expect("sealed by the leader");
    Ok(Produced {
        header: built.header,
        transactions,
        rewards,
        payload: built.payload,
        qmdb_root,
        standard: execution,
        leader,
        own,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profile1_chain_imports_through_reth_and_becomes_canonical() -> eyre::Result<()> {
    let (spec, config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis()).expect("Profile-1 genesis");
    let spec = Arc::new(spec);
    let genesis_hash = genesis_header.hash();
    assert_eq!(spec.genesis_hash(), genesis_hash);
    mismatch_log::install();
    n42_consensus::remember_gov5_native_header(&genesis_header.encode());
    n42_consensus::remember_executed_fields(
        genesis_hash,
        n42_consensus::ExecutedFields::carried_by(&genesis_header.header),
    )?;
    let keys = validator_keys();

    // reth's database: the genesis header under its Profile-1 hash and the
    // alloc as state.
    let (factory, writer) = writable_chain::factory_and_writer(spec.clone());
    assert_eq!(reth_db_common::init::init_genesis(&factory)?, genesis_hash);
    let overlay = factory.overlay_manager().clone();
    let (provider, writer) = writable_chain::provider_and_writer(&factory, writer)?;

    // QMDB: the genesis tree, as the node's root store starts.
    let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
    let genesis_root = B256::from(tree.root());
    assert_eq!(genesis_header.header.state_root, genesis_root);
    let directory = tempfile::tempdir()?;
    let store = Arc::new(Gov5QmdbStateRootStore::persistent(
        genesis_hash,
        genesis_root,
        tree.snapshot(),
        100,
        directory.path().join("state.bin"),
    )?);

    let mut gate =
        n42_consensus_service::profile1_header::Profile1ImportGate::new(&config, genesis_header.clone())
            .map_err(|e| eyre::eyre!(e))?;
    let evm = N42EvmConfig::new(spec.clone());
    let genesis_sealed: SealedHeader<Header> = spec.sealed_genesis_header();

    let hashes = tokio::task::block_in_place(|| -> eyre::Result<Vec<B256>> {
        let runtime = reth_tasks::Runtime::test();
        let tree_config = TreeConfig::default();
        let mut state = EngineApiTreeState::new(
            10,
            10,
            tree_config.invalid_header_hit_eviction_threshold(),
            genesis_sealed.num_hash(),
            overlay.clone(),
        );
        // The provider's own in-memory canonical chain, which a forkchoice
        // update advances.
        let canonical = provider.canonical_in_memory_state();
        assert_eq!(canonical.get_canonical_head().hash(), genesis_hash);
        let mut engine = BasicEngineValidator::new(
            provider.clone(),
            Arc::new(
                n42_consensus::N42Consensus::new(spec.clone())
                    .with_header_profile(N42HeaderProfile::Gov5H2)
                    .with_profile1_header_gate(
                        n42_node::profile1_header_gate(&spec.genesis)
                            .expect("gate")
                            .expect("a Profile-1 genesis"),
                    ),
            ),
            evm.clone(),
            N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2),
            tree_config,
            Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
            overlay.clone(),
            runtime,
        )
        .with_state_root_strategy(Arc::new(
            n42_node::qmdb_state_root::Gov5QmdbStateRootStrategy::new(store.clone())
                .with_chain_spec(spec.clone()),
        ));

        let mut parent = genesis_header.clone();
        let mut executed: Vec<ExecutedBlock<n42_tx_types::N42Primitives>> = Vec::new();
        for (view, case) in [(1u64, "plain-transfer"), (2, "contract-create"), (3, "storage-set")] {
            // The leader builds on the canonical head's state.
            let parent_state = provider.state_by_block_hash(parent.hash())?;
            let produced = produce(
                &spec,
                &config,
                &evm,
                &mut tree,
                parent_state,
                &parent,
                view,
                v3_transactions(case),
                &keys,
                |_| {},
            )?;
            let hash = produced.header.hash();
            assert_eq!(produced.payload.block_hash(), hash);

            // The follower's path: gov5 wire -> Profile-1 decode -> header
            // gate -> Engine payload.
            let wire = n42_network::encode_profile1_block_rlp(
                &produced.header,
                &produced.transactions,
                &produced.rewards,
            );
            assert_eq!(
                n42_network::encode_gov5_block_rlp(&produced.payload)?,
                wire,
                "the leader's gov5 copy of its payload is the Profile-1 wire block"
            );
            // The serve cache and the gossip fast path name the block by
            // its 24-element header hash; either decoder reads it.
            assert_eq!(n42_network::gov5_attributable_hash(&wire), Some(hash));
            assert_eq!(n42_network::decode_wire_block_rlp(&wire)?.block_hash, hash);
            let decoded = n42_network::decode_profile1_block_rlp(&wire)?;
            assert_eq!(decoded.block_hash, hash);
            gate.admit_block(&decoded)
                .map_err(|refusal| eyre::eyre!("gate refused block {view}: {refusal:?}"))?;
            let payload =
                n42_consensus_service::replay_import::build_gov5_gossip_execution_data(&decoded)?;
            assert_eq!(
                serde_json::to_value(&payload)?,
                serde_json::to_value(&produced.payload)?,
                "the follower's payload is the leader's"
            );

            // The same block carrying a wrong state root is refused by the
            // engine's deferred check, and nothing is committed for it.
            let mut wrong = n42_consensus::executed_fields(&parent.hash()).unwrap();
            wrong.state_root = B256::repeat_byte(0xfe);
            let tampered = n42_network::seal_built_payload_for_profile1(
                &produced.standard,
                view,
                None,
                &wrong,
                B256::ZERO,
                &keys[produced.leader],
            )?;
            // An execution input changed is not the leader's execution.
            let mut moved = tampered.payload.clone();
            moved.payload.as_v1_mut().timestamp += 1;
            assert!(!n42_network::profile1_seal_preserves_execution_input(&produced.standard, &moved));
            let tampered_hash = tampered.payload.block_hash();
            let coinbase = tampered.payload.payload.as_v1().fee_recipient;
            // The consensus side notes the proposal's view and leader for
            // the import; blocks 1 and 3 go through without one (range sync).
            if view == 2 {
                n42_consensus::note_proposal_context(
                    tampered_hash,
                    n42_consensus::ProposalContext::new(view, produced.leader as u32),
                );
            }
            let refused = engine.validate_block_with_state::<N42EngineTypes>(
                BlockOrPayload::Payload(tampered.payload),
                TreeCtx::new(&mut state, &canonical),
            );
            assert!(
                format!("{refused:?}").contains("BodyStateRootDiff"),
                "a wrong QMDB root is refused as such: {refused:?}"
            );
            // The import writes the cross-client divergence line for the one
            // differing field (P1 draft 13.2).
            let tail = if view == 2 {
                format!("leader_index={} view=2", produced.leader)
            } else {
                "leader_index=unknown view=unknown".to_owned()
            };
            assert_eq!(
                mismatch_log::lines_for(tampered_hash),
                [format!(
                    "N42_DEFERRED_MISMATCH number={view} hash={} parent_number={} parent_hash={} \
                     field=state_root carried=0x{} own={} coinbase={} {tail}",
                    alloy_primitives::hex::encode_prefixed(tampered_hash),
                    view - 1,
                    alloy_primitives::hex::encode_prefixed(parent.hash()),
                    "fe".repeat(32),
                    alloy_primitives::hex::encode_prefixed(
                        n42_consensus::executed_fields(&parent.hash()).unwrap().state_root
                    ),
                    alloy_primitives::hex::encode_prefixed(coinbase),
                )]
            );
            assert_eq!(store.root_for(tampered_hash)?, None);

            // reth's engine: payload conversion (binding the 24-element
            // header), consensus, execution, QMDB root, post-execution.
            let checked = engine
                .validate_block_with_state::<N42EngineTypes>(
                    BlockOrPayload::Payload(payload),
                    TreeCtx::new(&mut state, &canonical),
                )
                .map_err(|e| eyre::eyre!("block {view} refused by the engine: {e:?}"))?;
            let block = checked.executed_block.recovered_block();
            assert_eq!(block.hash(), hash);
            assert_eq!(block.header().slot_number, Some(block.header().number));
            assert_eq!(block.header().requests_hash, Some(PROFILE1_REQUESTS_HASH));
            assert_eq!(store.root_for(hash)?, Some(produced.qmdb_root));
            // The engine's own result for the block is the one the leader
            // filed (a different one would have failed the import).
            assert_eq!(n42_consensus::executed_fields(&hash), Some(produced.own));
            assert_eq!(
                n42_consensus::ExecutedFields::carried_by(block.header()),
                n42_consensus::executed_fields(&parent.hash()).unwrap(),
                "the header carries its parent's result"
            );
            // What the engine tree does with a valid block, then with a
            // forkchoice update to it: the block becomes the canonical head.
            writer
                .borrow_mut()
                .insert_executed(checked.executed_block.clone());
            writer.borrow_mut().update_chain(NewCanonicalChain::Commit {
                new: vec![checked.executed_block.clone()],
            });
            assert_eq!(canonical.get_canonical_head().hash(), hash);
            assert_eq!(provider.block_hash(block.header().number)?, Some(hash));
            assert_eq!(
                provider.sealed_header_by_hash(hash)?.map(|header| header.hash()),
                Some(hash)
            );
            executed.push(checked.executed_block);
            parent = produced.header;
        }

        // Persistence writes the canonical chain to the database.
        let database = factory.provider_rw()?;
        database.save_blocks(&SaveBlocksInput::new(executed.clone(), 0, 0, 3, 3))?;
        database.commit()?;
        let reader = factory.provider()?;
        assert_eq!(reader.last_block_number()?, 3);
        for block in &executed {
            let hash = block.recovered_block().hash();
            let number = block.recovered_block().header().number;
            assert_eq!(reader.block_hash(number)?, Some(hash));
            let stored = reader.header(hash)?.expect("stored under its Profile-1 hash");
            assert_eq!(stored.slot_number, Some(number));
            assert_eq!(
                n42_consensus::remembered_profile1_header(&hash).map(|h| h.header),
                Some(stored)
            );
        }

        // Blocks 1 and 2 are served from the database, block 3 from the
        // in-memory chain; safe is block 2 and finalized block 1.
        let block = |number: usize| executed[number - 1].recovered_block();
        writer
            .borrow_mut()
            .on_blocks_persisted(block(2).num_hash(), block(2).num_hash(), None);
        writer.borrow_mut().set_safe(block(2).clone_sealed_header());
        writer
            .borrow_mut()
            .set_finalized(block(1).clone_sealed_header());
        assert!(canonical.state_by_number(2).is_none());
        assert!(canonical.state_by_number(3).is_some());
        Ok(std::iter::once(genesis_hash)
            .chain(executed.iter().map(|block| block.recovered_block().hash()))
            .collect())
    })?;

    profile1_calls_agree_at_every_block_id(&spec, &provider, &hashes).await
}

/// `eth_call`, `eth_estimateGas`, `eth_createAccessList`, `debug_traceCall`
/// and `trace_call` over reth's JSON-RPC modules at a number, `earliest`,
/// `latest`, `safe`, `finalized` and `{blockHash}` on a Profile-1 chain,
/// whose block hashes are not keccak(rlp(stored header)). Every answer
/// succeeds and equals the answer at the same block named by its hash.
/// (`latest`, `safe` and `finalized` reach reth as numbers through the
/// committed-head middleware; the number ids cover that path.) Logs from
/// `eth_getLogs` carry the stored block hash.
async fn profile1_calls_agree_at_every_block_id<P>(
    spec: &Arc<ChainSpec>,
    provider: &BlockchainProvider<P>,
    hashes: &[B256],
) -> eyre::Result<()>
where
    P: reth_provider::providers::ProviderNodeTypes<
            ChainSpec = ChainSpec,
            Primitives = n42_tx_types::N42Primitives,
        >,
{
    use alloy_eips::BlockNumberOrTag;
    use jsonrpsee::RpcModule;
    use reth_rpc_api::{DebugApiServer, TraceApiServer};
    use reth_rpc_eth_api::EthApiServer;
    use reth_storage_api::BlockReaderIdExt;
    use serde_json::json;

    // The provider names every block by its stored hash, which is not the
    // hash of its stored header.
    for (number, hash) in hashes.iter().enumerate() {
        let header = provider
            .sealed_header_by_number_or_tag(BlockNumberOrTag::Number(number as u64))?
            .expect("header by number");
        assert_eq!(header.hash(), *hash, "block {number}");
        assert_ne!(header.header().hash_slow(), *hash, "block {number}");
    }
    let earliest = provider
        .sealed_header_by_number_or_tag(BlockNumberOrTag::Earliest)?
        .expect("earliest header");
    assert_eq!(earliest.hash(), hashes[0]);

    let eth = reth_rpc::EthApiBuilder::new(
        provider.clone(),
        reth_transaction_pool::noop::NoopTransactionPool::<
            n42_node::native_pool::N42PooledTransaction,
        >::new(),
        reth_network_api::noop::NoopNetwork::default(),
        N42EvmConfig::new(spec.clone()),
    )
    .map_converter(|_| {
        let converter: reth_rpc_convert::RpcConverter<
            n42_node::native_rpc::N42RpcTypes,
            N42EvmConfig,
            n42_node::native_rpc::N42ReceiptConverter<ChainSpec>,
        > = reth_rpc_convert::RpcConverter::new(n42_node::native_rpc::n42_receipt_converter(
            spec.clone(),
        ));
        converter
    })
    .build();
    let debug = reth_rpc::DebugApi::new(
        eth.clone(),
        reth_tasks::pool::BlockingTaskGuard::new(4),
        &reth_tasks::Runtime::test(),
        futures::stream::empty(),
    );
    let trace = reth_rpc::TraceApi::new(
        eth.clone(),
        reth_tasks::pool::BlockingTaskGuard::new(4),
        Default::default(),
    );
    let filter = reth_rpc::EthFilter::new(
        eth.clone(),
        Default::default(),
        reth_tasks::Runtime::test(),
    );
    let mut module = RpcModule::new(());
    module.merge(EthApiServer::into_rpc(eth))?;
    module.merge(reth_rpc_eth_api::EthFilterApiServer::into_rpc(filter))?;
    module.merge(DebugApiServer::into_rpc(debug))?;
    module.merge(TraceApiServer::into_rpc(trace))?;

    let request = json!({ "to": "0x000000000000000000000000000000000000dEaD" });
    let call = |method: &'static str, id: Value| {
        let values = match method {
            "trace_call" => vec![request.clone(), json!(["trace"]), id.clone()],
            _ => vec![request.clone(), id.clone()],
        };
        let module = &module;
        async move {
            n42_node::inner_rpc::call::<Value>(module, method, values)
                .await
                .unwrap_or_else(|e| panic!("{method} at {id}: {e}"))
        }
    };
    let by_hash = |number: usize| json!({ "blockHash": hashes[number] });
    let head = hashes.len() - 1;
    for method in [
        "eth_call",
        "eth_estimateGas",
        "eth_createAccessList",
        "debug_traceCall",
        "trace_call",
    ] {
        for number in 0..=head {
            assert_eq!(
                call(method, json!(format!("{number:#x}"))).await,
                call(method, by_hash(number)).await,
                "{method} at block {number}"
            );
        }
        for (tag, number) in [("earliest", 0), ("latest", head), ("safe", 2), ("finalized", 1)] {
            assert_eq!(
                call(method, json!(tag)).await,
                call(method, by_hash(number)).await,
                "{method} at {tag}"
            );
        }
    }

    // `eth_getLogs` names a log's block by its stored hash, also for the
    // last header of a range, whose hash reth reads rather than takes from
    // the next header's parent hash (before the fix: "pruned history
    // unavailable").
    for (from, to) in [(0, head), (1, 2)] {
        let range = json!({ "fromBlock": format!("{from:#x}"), "toBlock": format!("{to:#x}") });
        let logs: Value = n42_node::inner_rpc::call(&module, "eth_getLogs", [range])
            .await
            .unwrap_or_else(|e| panic!("eth_getLogs {from}..={to}: {e}"));
        let logs = logs.as_array().expect("logs");
        assert!(!logs.is_empty(), "the chain has a log in block 1");
        for log in logs {
            let number = u64::from_str_radix(
                log["blockNumber"].as_str().unwrap().trim_start_matches("0x"),
                16,
            )? as usize;
            assert_eq!(log["blockHash"], json!(hashes[number]), "log of block {number}");
        }
    }
    Ok(())
}

/// C1-C4 on block import: a block of a Profile-1 chain carrying a blob
/// transaction (V4 `type-3-blob`, C2) or a 0x50 transaction (C4) is refused
/// before execution; the valid types of V4 pass the type rule. (The other
/// V4 types do not decode at all.)
#[test]
fn profile1_block_import_refuses_transaction_types_outside_c1_c4() {
    use reth_consensus::Consensus;
    let (spec, _, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis()).expect("Profile-1 genesis");
    let consensus = n42_consensus::N42Consensus::new(Arc::new(spec))
        .with_header_profile(N42HeaderProfile::Gov5H2);
    let v4 = read_json(manifest().join("testdata/profile1/gov5/V4/transactions.json"));
    let mut checked = 0;
    for case in v4["cases"].as_array().unwrap() {
        let bytes = alloy_primitives::hex::decode(case["raw"].as_str().unwrap()).unwrap();
        let Ok(transaction) = N42TxEnvelope::decode_2718(&mut bytes.as_slice()) else {
            continue;
        };
        let transactions = vec![transaction];
        let mut header = genesis_header.header.clone();
        header.number = 1;
        header.parent_hash = genesis_header.hash();
        header.transactions_root = proofs::calculate_transaction_root(&transactions);
        header.extra_data = n42_chainspec::profile1::profile1_extra(1, &[]);
        let block = Block {
            header,
            body: BlockBody {
                transactions,
                ommers: Vec::new(),
                withdrawals: Some(Withdrawals::default()),
            },
        };
        let verdict = consensus.validate_block_pre_execution(&reth_primitives_traits::Block::seal_slow(block));
        let refused_by_type = verdict
            .as_ref()
            .err()
            .is_some_and(|error| error.to_string().contains("profile 1 (C"));
        let name = case["case"].as_str().unwrap();
        match case["typeByte"].as_str().unwrap() {
            "0x03" | "0x50" => assert!(refused_by_type, "{name}: {verdict:?}"),
            _ => assert!(!refused_by_type, "{name}: {verdict:?}"),
        }
        checked += 1;
    }
    assert!(checked >= 8, "the decodable V4 cases were checked");
}

/// B6 / A8 on block import: a Profile-1 block whose withdrawals are not
/// exactly this node's rewards for it (`devBlockReward` to its coinbase,
/// then to the faucet; index = position, validator index 0) is refused
/// before execution, even though its leader sealed a header committing to
/// them. gov5 refuses the same blocks (`checkProfile1Rewards`); importing
/// them would split the chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile1_block_import_refuses_withdrawals_that_are_not_the_rewards() -> eyre::Result<()> {
    let (spec, config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis()).expect("Profile-1 genesis");
    let spec = Arc::new(spec);
    let genesis_hash = genesis_header.hash();
    n42_consensus::remember_gov5_native_header(&genesis_header.encode());
    n42_consensus::remember_executed_fields(
        genesis_hash,
        n42_consensus::ExecutedFields::carried_by(&genesis_header.header),
    )?;
    let keys = validator_keys();
    let factory = create_test_provider_factory_with_node_types::<n42_node::N42Node>(spec.clone());
    assert_eq!(reth_db_common::init::init_genesis(&factory)?, genesis_hash);
    let overlay = factory.overlay_manager().clone();
    let provider = BlockchainProvider::new(factory.clone())?;
    let genesis_tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
    let genesis_root = B256::from(genesis_tree.root());
    let directory = tempfile::tempdir()?;
    let store = Arc::new(Gov5QmdbStateRootStore::persistent(
        genesis_hash,
        genesis_root,
        genesis_tree.snapshot(),
        100,
        directory.path().join("state.bin"),
    )?);
    let evm = N42EvmConfig::new(spec.clone());
    let genesis_sealed: SealedHeader<Header> = spec.sealed_genesis_header();
    assert!(
        !config.dev_block_reward.is_zero(),
        "rewards are due on every block"
    );

    type Tamper = fn(&mut Vec<Withdrawal>);
    // The control comes last: the wrong-index blocks share its hash (the
    // rewards root commits neither index field).
    let cases: [(&str, Tamper, bool); 10] = [
        ("wrong amount", |w| w[0].amount += 1, false),
        ("wrong faucet amount", |w| w[1].amount -= 1, false),
        (
            "wrong recipient",
            |w| w[0].address = Address::repeat_byte(0x77),
            false,
        ),
        (
            "extra entry",
            |w| {
                let extra = Withdrawal { index: 2, ..w[1] };
                w.push(extra);
            },
            false,
        ),
        ("missing entry", |w| w.truncate(1), false),
        (
            "swapped order",
            |w| {
                w.swap(0, 1);
                w[0].index = 0;
                w[1].index = 1;
            },
            false,
        ),
        ("empty list where rewards are due", Vec::clear, false),
        ("wrong withdrawal index", |w| w[1].index = 7, false),
        ("wrong validator index", |w| w[0].validator_index = 3, false),
        ("correct rewards", |_| {}, true),
    ];

    tokio::task::block_in_place(|| -> eyre::Result<()> {
        let tree_config = TreeConfig::default();
        let mut state = EngineApiTreeState::new(
            10,
            10,
            tree_config.invalid_header_hit_eviction_threshold(),
            genesis_sealed.num_hash(),
            overlay.clone(),
        );
        let canonical = provider.canonical_in_memory_state();
        let mut engine = BasicEngineValidator::new(
            provider.clone(),
            Arc::new(
                n42_consensus::N42Consensus::new(spec.clone())
                    .with_header_profile(N42HeaderProfile::Gov5H2)
                    .with_profile1_header_gate(
                        n42_node::profile1_header_gate(&spec.genesis)
                            .expect("gate")
                            .expect("a Profile-1 genesis"),
                    ),
            ),
            evm.clone(),
            N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2),
            tree_config,
            Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
            overlay.clone(),
            reth_tasks::Runtime::test(),
        )
        .with_state_root_strategy(Arc::new(
            n42_node::qmdb_state_root::Gov5QmdbStateRootStrategy::new(store.clone())
                .with_chain_spec(spec.clone()),
        ));
        let mut failures = Vec::new();
        for (name, tamper, valid) in cases {
            // Each block is built on genesis from a fresh QMDB tree.
            let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
            let produced = produce(
                &spec,
                &config,
                &evm,
                &mut tree,
                provider.state_by_block_hash(genesis_hash)?,
                &genesis_header,
                1,
                v3_transactions("plain-transfer"),
                &keys,
                tamper,
            )?;
            let coinbase = config.validators[produced.leader].address;
            let due = n42_consensus::gov5_rewards_to_withdrawals(&rewards(&config, coinbase))?;
            assert_eq!(
                valid,
                produced.payload.payload.withdrawals() == Some(&due),
                "{name}: the case carries the due withdrawals exactly when it is the control"
            );
            // The leader's header commits to what it paid: the block binds
            // to its hash, so only the rewards rule can refuse it.
            assert_eq!(
                produced.header.header.withdrawals_root,
                Some(n42_consensus::gov5_native_rewards_root(&produced.rewards)),
                "{name}"
            );
            let verdict = engine.validate_block_with_state::<N42EngineTypes>(
                BlockOrPayload::Payload(produced.payload),
                TreeCtx::new(&mut state, &canonical),
            );
            if valid {
                let checked =
                    verdict.map_err(|e| eyre::eyre!("{name}: refused by the engine: {e:?}"))?;
                assert_eq!(
                    checked.executed_block.recovered_block().hash(),
                    produced.header.hash()
                );
            } else {
                // Every case is tried; the failures are reported together.
                match verdict {
                    Ok(_) => failures.push(format!("{name}: imported")),
                    Err(refused) if !format!("{refused:?}").contains("profile 1 (B6)") => {
                        failures.push(format!("{name}: refused by another rule: {refused:?}"))
                    }
                    Err(_) => {}
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        Ok(())
    })?;
    Ok(())
}

/// The Profile-1 header gate on reth's own intake paths (devlog-232): a
/// block that binds to its Profile-1 hash and executes, but whose header
/// fails `validate_profile1_header` (here B2: sealed by a validator that does
/// not lead its view), is refused by
/// - newPayload (`BlockOrPayload::Payload`, the authenticated Engine API),
/// - a block the engine downloads after a forkchoice update to an unknown
///   head (`BlockOrPayload::Block` under its Profile-1 hash),
/// - the hook the devp2p header downloaders and the file client call
///   (`validate_header_against_parent`),
///
/// while the valid block passes each of them. The valid block in the shape
/// devp2p and the file client hand reth (sealed under its Ethereum header
/// hash) is no Profile-1 block and is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile1_header_gate_runs_on_every_reth_intake_path() -> eyre::Result<()> {
    use reth_consensus::{Consensus, HeaderValidator};

    let (spec, config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis()).expect("Profile-1 genesis");
    let spec = Arc::new(spec);
    let genesis_hash = genesis_header.hash();
    n42_consensus::remember_gov5_native_header(&genesis_header.encode());
    n42_consensus::remember_executed_fields(
        genesis_hash,
        n42_consensus::ExecutedFields::carried_by(&genesis_header.header),
    )?;
    let keys = validator_keys();
    // Every leader's key replaced by the next validator's.
    let mut wrong_keys = validator_keys();
    wrong_keys.rotate_left(1);
    let factory = create_test_provider_factory_with_node_types::<n42_node::N42Node>(spec.clone());
    assert_eq!(reth_db_common::init::init_genesis(&factory)?, genesis_hash);
    let overlay = factory.overlay_manager().clone();
    let provider = BlockchainProvider::new(factory.clone())?;
    let genesis_tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
    let genesis_root = B256::from(genesis_tree.root());
    let directory = tempfile::tempdir()?;
    let store = Arc::new(Gov5QmdbStateRootStore::persistent(
        genesis_hash,
        genesis_root,
        genesis_tree.snapshot(),
        100,
        directory.path().join("state.bin"),
    )?);
    let evm = N42EvmConfig::new(spec.clone());
    let genesis_sealed: SealedHeader<Header> = spec.sealed_genesis_header();
    let consensus = Arc::new(
        n42_consensus::N42Consensus::new(spec.clone())
            .with_header_profile(N42HeaderProfile::Gov5H2)
            .with_profile1_header_gate(
                n42_node::profile1_header_gate(&spec.genesis)?.expect("a Profile-1 genesis"),
            ),
    );

    tokio::task::block_in_place(|| -> eyre::Result<()> {
        let tree_config = TreeConfig::default();
        let mut state = EngineApiTreeState::new(
            10,
            10,
            tree_config.invalid_header_hit_eviction_threshold(),
            genesis_sealed.num_hash(),
            overlay.clone(),
        );
        let canonical = provider.canonical_in_memory_state();
        let mut engine = BasicEngineValidator::new(
            provider.clone(),
            consensus.clone(),
            evm.clone(),
            N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2),
            tree_config,
            Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
            overlay.clone(),
            reth_tasks::Runtime::test(),
        )
        .with_state_root_strategy(Arc::new(
            n42_node::qmdb_state_root::Gov5QmdbStateRootStrategy::new(store.clone())
                .with_chain_spec(spec.clone()),
        ));
        let block_of = |produced: &Produced, hash: Option<B256>| -> eyre::Result<_> {
            let block = Block {
                header: produced.header.header.clone(),
                body: BlockBody {
                    transactions: produced.transactions.clone(),
                    ommers: Vec::new(),
                    withdrawals: Some(Withdrawals::new(
                        n42_consensus::gov5_rewards_to_withdrawals(&produced.rewards)?,
                    )),
                },
            };
            Ok(match hash {
                Some(hash) => reth_primitives_traits::SealedBlock::new_unchecked(block, hash),
                None => reth_primitives_traits::Block::seal_slow(block),
            })
        };
        let mut failures = Vec::new();
        let gate_refusal = |verdict: String, path: &str, rule: &str, failures: &mut Vec<String>| {
            // The gate's error, by its message or (in a Debug of the
            // engine's error) by its type.
            let gate = verdict.contains("profile 1 header gate")
                || verdict.contains("Profile1HeaderGateError");
            if !(gate && verdict.contains(rule)) {
                failures.push(format!(
                    "{path}: not refused by the gate ({rule}): {verdict}"
                ));
            }
        };

        // Each block is built on genesis from a fresh QMDB tree.
        let produce_with = |keys: &[BlsSecretKey]| {
            let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
            produce(
                &spec,
                &config,
                &evm,
                &mut tree,
                provider.state_by_block_hash(genesis_hash)?,
                &genesis_header,
                1,
                v3_transactions("plain-transfer"),
                keys,
                |_| {},
            )
        };
        let bad = produce_with(&wrong_keys)?;
        let good = produce_with(&keys)?;
        assert_ne!(bad.header.hash(), good.header.hash());

        // devp2p / file client: the hook their header validation calls.
        let bad_sealed = SealedHeader::new(bad.header.header.clone(), bad.header.hash());
        gate_refusal(
            format!(
                "{:?}",
                consensus.validate_header_against_parent(&bad_sealed, &genesis_sealed)
            ),
            "validate_header_against_parent",
            "(B2)",
            &mut failures,
        );
        let good_sealed = SealedHeader::new(good.header.header.clone(), good.header.hash());
        if let Err(error) = consensus.validate_header_against_parent(&good_sealed, &genesis_sealed)
        {
            failures.push(format!(
                "validate_header_against_parent: valid block refused: {error}"
            ));
        }
        let ethereum_sealed = SealedHeader::seal_slow(good.header.header.clone());
        assert_ne!(ethereum_sealed.hash(), good.header.hash());
        gate_refusal(
            format!(
                "{:?}",
                consensus.validate_header_against_parent(&ethereum_sealed, &genesis_sealed)
            ),
            "validate_header_against_parent, Ethereum hash",
            "not held under its Profile-1 header hash",
            &mut failures,
        );

        // A rule refusal (B2) is permanent: reth caches the block as invalid.
        let refused = consensus
            .validate_header_against_parent(&bad_sealed, &genesis_sealed)
            .expect_err("B2");
        assert!(
            !<_ as Consensus<n42_tx_types::Block>>::is_transient_error(&*consensus, &refused),
            "a seal refusal is permanent: {refused}"
        );
        // An unbound header is retryable: a block whose mobileRegistryRoot
        // (B11: the proposer's statement, not necessarily zero) is not
        // remembered yet is refused without being cached as invalid, and is
        // admitted once its header is remembered.
        let mut rooted = good.header.clone();
        rooted.mobile_registry_root = B256::repeat_byte(0x42);
        let view = rooted.extra().expect("extra").view;
        let leader = n42_consensus::leader_index(view, keys.len() as u64, config.leader_tenure);
        rooted.seal(&keys[leader as usize]).expect("seal");
        assert!(n42_consensus::remembered_profile1_header(&rooted.hash()).is_none());
        let rooted_sealed = SealedHeader::new(rooted.header.clone(), rooted.hash());
        let unbound = consensus
            .validate_header_against_parent(&rooted_sealed, &genesis_sealed)
            .expect_err("the root is not remembered");
        assert!(
            unbound.to_string().contains("not held under its Profile-1 header hash"),
            "{unbound}"
        );
        assert!(
            <_ as Consensus<n42_tx_types::Block>>::is_transient_error(&*consensus, &unbound),
            "an unbound header is retryable: {unbound}"
        );
        n42_consensus::remember_gov5_native_header(&rooted.encode());
        if let Err(error) = consensus.validate_header_against_parent(&rooted_sealed, &genesis_sealed)
        {
            failures.push(format!(
                "validate_header_against_parent: remembered non-zero root refused: {error}"
            ));
        }

        // A block the engine downloads (forkchoice update to an unknown head).
        let verdict = engine.validate_block_with_state::<N42EngineTypes>(
            BlockOrPayload::Block(reth_primitives_traits::SealedBlockWith::new(
                block_of(&bad, Some(bad.header.hash()))?,
                None,
            )),
            TreeCtx::new(&mut state, &canonical),
        );
        gate_refusal(
            format!("{:?}", verdict.err()),
            "engine block",
            "(B2)",
            &mut failures,
        );
        let verdict = engine.validate_block_with_state::<N42EngineTypes>(
            BlockOrPayload::Block(reth_primitives_traits::SealedBlockWith::new(
                block_of(&good, None)?,
                None,
            )),
            TreeCtx::new(&mut state, &canonical),
        );
        gate_refusal(
            format!("{:?}", verdict.err()),
            "engine block, Ethereum hash",
            "not held under its Profile-1 header hash",
            &mut failures,
        );

        // newPayload.
        let verdict = engine.validate_block_with_state::<N42EngineTypes>(
            BlockOrPayload::Payload(bad.payload.clone()),
            TreeCtx::new(&mut state, &canonical),
        );
        gate_refusal(
            format!("{:?}", verdict.err()),
            "newPayload",
            "(B2)",
            &mut failures,
        );
        match engine.validate_block_with_state::<N42EngineTypes>(
            BlockOrPayload::Payload(good.payload.clone()),
            TreeCtx::new(&mut state, &canonical),
        ) {
            Ok(checked) => assert_eq!(
                checked.executed_block.recovered_block().hash(),
                good.header.hash()
            ),
            Err(error) => failures.push(format!("newPayload: valid block refused: {error:?}")),
        }
        assert!(failures.is_empty(), "{failures:#?}");
        Ok(())
    })?;
    Ok(())
}

/// B10 on block import: on a Profile-1 chain every header carries
/// `slotNumber`. A block that is otherwise valid but omits it - the leader
/// writes the block's own result, as a plain gov5 H2 header does, so
/// execution and the QMDB root agree with it - is refused before execution
/// by the consensus hooks and on the engine's block path, with the rewards
/// due or with arbitrary ones. So is a block with `slotNumber` and
/// arbitrary rewards (B6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile1_block_import_refuses_headers_without_slot_number() -> eyre::Result<()> {
    use reth_consensus::{Consensus, HeaderValidator};

    let (spec, config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis()).expect("Profile-1 genesis");
    let spec = Arc::new(spec);
    let genesis_hash = genesis_header.hash();
    n42_consensus::remember_gov5_native_header(&genesis_header.encode());
    n42_consensus::remember_executed_fields(
        genesis_hash,
        n42_consensus::ExecutedFields::carried_by(&genesis_header.header),
    )?;
    let keys = validator_keys();
    let factory = create_test_provider_factory_with_node_types::<n42_node::N42Node>(spec.clone());
    assert_eq!(reth_db_common::init::init_genesis(&factory)?, genesis_hash);
    let overlay = factory.overlay_manager().clone();
    let provider = BlockchainProvider::new(factory.clone())?;
    let genesis_tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
    let genesis_root = B256::from(genesis_tree.root());
    let directory = tempfile::tempdir()?;
    let store = Arc::new(Gov5QmdbStateRootStore::persistent(
        genesis_hash,
        genesis_root,
        genesis_tree.snapshot(),
        100,
        directory.path().join("state.bin"),
    )?);
    let evm = N42EvmConfig::new(spec.clone());
    let genesis_sealed: SealedHeader<Header> = spec.sealed_genesis_header();
    let consensus = Arc::new(
        n42_consensus::N42Consensus::new(spec.clone())
            .with_header_profile(N42HeaderProfile::Gov5H2)
            .with_profile1_header_gate(
                n42_node::profile1_header_gate(&spec.genesis)
                    .expect("gate")
                    .expect("a Profile-1 genesis"),
            ),
    );

    type Tamper = fn(&mut Vec<Withdrawal>);
    let cases: [(&str, Tamper); 2] = [
        ("rewards due", |_| {}),
        ("arbitrary rewards", |w| w[0].amount *= 1000),
    ];
    tokio::task::block_in_place(|| -> eyre::Result<()> {
        let tree_config = TreeConfig::default();
        let mut state = EngineApiTreeState::new(
            10,
            10,
            tree_config.invalid_header_hit_eviction_threshold(),
            genesis_sealed.num_hash(),
            overlay.clone(),
        );
        let canonical = provider.canonical_in_memory_state();
        let mut engine = BasicEngineValidator::new(
            provider.clone(),
            consensus.clone(),
            evm.clone(),
            N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2),
            tree_config,
            Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
            overlay.clone(),
            reth_tasks::Runtime::test(),
        )
        .with_state_root_strategy(Arc::new(
            n42_node::qmdb_state_root::Gov5QmdbStateRootStrategy::new(store.clone())
                .with_chain_spec(spec.clone()),
        ));
        let mut failures = Vec::new();
        for (name, tamper) in cases {
            let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
            let produced = produce(
                &spec,
                &config,
                &evm,
                &mut tree,
                provider.state_by_block_hash(genesis_hash)?,
                &genesis_header,
                1,
                v3_transactions("plain-transfer"),
                &keys,
                tamper,
            )?;
            let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&produced.rewards)?;
            let body = BlockBody {
                transactions: produced.transactions.clone(),
                ommers: Vec::new(),
                withdrawals: Some(Withdrawals::new(withdrawals)),
            };
            let senders = produced
                .transactions
                .iter()
                .map(|tx| tx.try_recover())
                .collect::<Result<Vec<_>, _>>()?;

            // The sealed Profile-1 block: only the rewards can be wrong.
            let sealed = Block {
                header: produced.header.header.clone(),
                body: body.clone(),
            };
            let sealed =
                reth_primitives_traits::SealedBlock::new_unchecked(sealed, produced.header.hash());
            if name == "arbitrary rewards" {
                for (hook, verdict) in [
                    (
                        "validate_body_against_header",
                        consensus
                            .validate_body_against_header(sealed.body(), sealed.sealed_header()),
                    ),
                    (
                        "validate_block_pre_execution",
                        consensus.validate_block_pre_execution(&sealed),
                    ),
                ] {
                    match verdict {
                        Err(error) if error.to_string().contains("profile 1 (B6)") => {}
                        other => failures.push(format!("slotted, {name}: {hook}: {other:?}")),
                    }
                }
            }

            // The same block without `slotNumber`, committing its own
            // result the way a plain gov5 H2 header does.
            let mut header = produced.header.header.clone();
            header.slot_number = None;
            header.state_root = produced.qmdb_root;
            header.receipts_root = produced.own.receipts_root;
            header.logs_bloom = produced.own.logs_bloom;
            header.gas_used = produced.own.gas_used;
            header.requests_hash = Some(produced.own.requests_hash);
            // The Engine payload of the same block: its hash is the plain
            // header's (no Profile-1 elements), which the engine validator
            // binds as a gov5 H2 header with zero ommers hash.
            let mut plain = Block {
                header: header.clone(),
                body: body.clone(),
            };
            plain.header.ommers_hash = B256::ZERO;
            plain.header.withdrawals_root = Some(proofs::calculate_withdrawals_root(
                plain.body.withdrawals.as_deref().unwrap(),
            ));
            let payload = ExecutionData::from_block_unchecked(plain.header.hash_slow(), &plain);
            let block = RecoveredBlock::new_unhashed(Block { header, body }, senders);
            let sealed_header = block.clone_sealed_header();
            for (hook, verdict) in [
                ("validate_header", consensus.validate_header(&sealed_header)),
                (
                    "validate_header_against_parent",
                    consensus.validate_header_against_parent(&sealed_header, &genesis_sealed),
                ),
                (
                    "validate_body_against_header",
                    consensus.validate_body_against_header(block.body(), &sealed_header),
                ),
                (
                    "validate_block_pre_execution",
                    consensus.validate_block_pre_execution(block.sealed_block()),
                ),
            ] {
                match verdict {
                    Err(error) if error.to_string().contains("profile 1 (B10)") => {}
                    other => failures.push(format!("no slotNumber, {name}: {hook}: {other:?}")),
                }
            }
            let verdict = engine.validate_block_with_state::<N42EngineTypes>(
                BlockOrPayload::Block(reth_primitives_traits::SealedBlockWith::new(
                    block.into_sealed_block(),
                    None,
                )),
                TreeCtx::new(&mut state, &canonical),
            );
            match verdict {
                Ok(_) => failures.push(format!("no slotNumber, {name}: the engine imports it")),
                Err(refused) if !format!("{refused:?}").contains("profile 1 (B10)") => failures
                    .push(format!(
                        "no slotNumber, {name}: the engine refuses by another rule: {refused:?}"
                    )),
                Err(_) => {}
            }
            // newPayload: the engine validator binds only the Profile-1
            // header on this chain (B10-B12), before the consensus hooks.
            let verdict = engine.validate_block_with_state::<N42EngineTypes>(
                BlockOrPayload::Payload(payload),
                TreeCtx::new(&mut state, &canonical),
            );
            match verdict {
                Ok(_) => failures.push(format!("no slotNumber, {name}: newPayload imports it")),
                Err(refused) if !format!("{refused:?}").contains("profile 1 (B10-B12)") => failures
                    .push(format!(
                        "no slotNumber, {name}: newPayload refuses by another rule: {refused:?}"
                    )),
                Err(_) => {}
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
        Ok(())
    })?;
    Ok(())
}

/// B10-B12 at newPayload: on a Profile-1 chain the engine validator binds a
/// payload to the 24-element Profile-1 header only. The gov5 H2 shapes it
/// tries on other chains (current, legacy difficulty 1, the remembered
/// native header) and replay-v2 are refused by name, even the remembered
/// native header that carries the rewards due under the correct gov5 root
/// and would otherwise bind. (Non-P1 chains keep binding them:
/// `engine_validator` unit tests `gov5_nonempty_body_survives_current_and_legacy_header_variants`,
/// `gov5_profile_seals_native_headers_through_the_registry`,
/// `gov5_replay_v2_preserves_nonempty_body_and_exact_decoding`.)
#[test]
fn profile1_new_payload_binds_only_the_profile1_header() -> eyre::Result<()> {
    use reth_engine_primitives::PayloadValidator;

    let (spec, config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis()).expect("Profile-1 genesis");
    let spec = Arc::new(spec);
    let genesis_hash = genesis_header.hash();
    n42_consensus::remember_gov5_native_header(&genesis_header.encode());
    n42_consensus::remember_executed_fields(
        genesis_hash,
        n42_consensus::ExecutedFields::carried_by(&genesis_header.header),
    )?;
    let factory = create_test_provider_factory_with_node_types::<n42_node::N42Node>(spec.clone());
    assert_eq!(reth_db_common::init::init_genesis(&factory)?, genesis_hash);
    let provider = BlockchainProvider::new(factory)?;
    let evm = N42EvmConfig::new(spec.clone());
    let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
    let produced = produce(
        &spec,
        &config,
        &evm,
        &mut tree,
        provider.state_by_block_hash(genesis_hash)?,
        &genesis_header,
        1,
        v3_transactions("plain-transfer"),
        &validator_keys(),
        |_| {},
    )?;
    let validator = N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2);
    let convert = |payload: ExecutionData| {
        <N42EngineValidator<ChainSpec> as PayloadValidator<N42EngineTypes>>::convert_payload_to_block(
            &validator, payload,
        )
    };

    // Control: the Profile-1 payload binds to its sealed header.
    let sealed = convert(produced.payload.clone())
        .map_err(|e| eyre::eyre!("the Profile-1 payload is refused: {e:?}"))?;
    assert_eq!(sealed.hash(), produced.header.hash());

    let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&produced.rewards)?;
    let body = BlockBody {
        transactions: produced.transactions.clone(),
        ommers: Vec::new(),
        withdrawals: Some(Withdrawals::new(withdrawals.clone())),
    };
    let mut h2 = produced.header.header.clone();
    h2.slot_number = None;
    h2.ommers_hash = B256::ZERO;
    let shape = |header: Header| {
        let hash = header.hash_slow();
        let block = Block {
            header,
            body: body.clone(),
        };
        ExecutionData::from_block_unchecked(hash, &block)
    };
    let mut cases = Vec::new();
    // The current gov5 H2 shape: difficulty 0, the Ethereum withdrawals root
    // the payload's own header carries.
    let mut current = h2.clone();
    current.withdrawals_root = Some(proofs::calculate_withdrawals_root(&withdrawals));
    cases.push(("current gov5 H2 shape", shape(current.clone())));
    let mut legacy = current;
    legacy.difficulty = alloy_primitives::U256::from(1);
    cases.push(("legacy difficulty-1 shape", shape(legacy)));
    // The remembered native header: the gov5 rewards root of the rewards
    // due, every field the payload's.
    let native = n42_consensus::Gov5NativeHeader {
        header: h2.clone(),
        mobile_registry_root: Some(produced.header.mobile_registry_root),
    };
    assert_eq!(
        h2.withdrawals_root,
        Some(n42_consensus::gov5_native_rewards_root(&rewards(
            &config,
            config.validators[produced.leader].address
        )))
    );
    let native_hash = n42_consensus::remember_gov5_native_header(&native.encode());
    cases.push((
        "remembered native header",
        ExecutionData::from_block_unchecked(
            native_hash,
            &Block {
                header: h2.clone(),
                body: body.clone(),
            },
        ),
    ));
    let mut replay = h2;
    replay.extra_data = alloy_primitives::Bytes::from(vec![0_u8; 32]);
    replay.withdrawals_root = Some(alloy_primitives::keccak256([]));
    cases.push(("replay-v2 shape", shape(replay)));

    let mut failures = Vec::new();
    for (name, payload) in cases {
        match convert(payload) {
            Ok(block) => failures.push(format!("{name}: binds as {}", block.hash())),
            Err(error) if !error.to_string().contains("profile 1 (B10-B12)") => {
                failures.push(format!("{name}: refused by another rule: {error}"))
            }
            Err(_) => {}
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

/// A contract made, written and destroyed in one transaction, then paid or made again by a later
/// one of the same block or of the next: nothing of its first storage is left, in the state and
/// in the QMDB root, whatever road the number of CPUs picks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_of_a_destroyed_contract_is_gone_when_it_is_paid_or_made_again() -> eyre::Result<()> {
    for amsterdam in [false, true] {
        tokio::task::block_in_place(|| destroyed_then_again(amsterdam))?;
    }
    Ok(())
}

fn destroyed_then_again(amsterdam: bool) -> eyre::Result<()> {
    use alloy_consensus::TxEip1559;
    use alloy_primitives::{TxKind, U256, keccak256, hex};
    use n42_twig_core::qmdb_compat::QmdbOperation;
    use secp256k1::{Keypair, SecretKey};
    // SSTORE(word 0, 0x42); SELFDESTRUCT(caller) if word 1.
    const CHILD: &str = "60425f3555602035600c57005b33ff";
    let init = hex::decode(format!("6e{CHILD}5f52600f6011f3"))?;
    // CREATE2 of `init` with salt 0, then a call of it with the same 64 bytes and the value.
    let factory_code = format!("76{}5f525f601760095ff560405f5f375f5f60405f34855af1505000", hex::encode(&init));
    let factories = [0xf1, 0xf2, 0xf3].map(Address::with_last_byte);
    let children = factories.map(|factory| factory.create2(B256::ZERO, keccak256(&init)));
    let mut raw = genesis();
    for factory in factories {
        raw["alloc"][format!("{factory:#x}")] = serde_json::json!({ "balance": "0x0", "nonce": "0x1", "code": format!("0x{factory_code}") });
    }
    if amsterdam {
        raw["config"]["amsterdamTime"] = raw["config"]["osakaTime"].clone();
    }
    let (spec, config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&raw).expect("Profile-1 genesis");
    let spec = Arc::new(spec);
    let genesis_hash = genesis_header.hash();
    n42_consensus::remember_gov5_native_header(&genesis_header.encode());
    n42_consensus::remember_executed_fields(
        genesis_hash,
        n42_consensus::ExecutedFields::carried_by(&genesis_header.header),
    )?;
    let keys = validator_keys();
    let (factory, writer) = writable_chain::factory_and_writer(spec.clone());
    assert_eq!(reth_db_common::init::init_genesis(&factory)?, genesis_hash);
    let overlay = factory.overlay_manager().clone();
    let (provider, writer) = writable_chain::provider_and_writer(&factory, writer)?;
    let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
    let mut by_hand = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
    let directory = tempfile::tempdir()?;
    let store = Arc::new(Gov5QmdbStateRootStore::persistent(
        genesis_hash,
        B256::from(tree.root()),
        tree.snapshot(),
        100,
        directory.path().join("state.bin"),
    )?);
    let evm = N42EvmConfig::new(spec.clone());
    let tree_config = TreeConfig::default();
    println!("amsterdam {amsterdam}, enough CPUs for the sparse road: {}", tree_config.has_enough_parallelism());
    let mut state = EngineApiTreeState::new(
        10,
        10,
        tree_config.invalid_header_hit_eviction_threshold(),
        spec.sealed_genesis_header().num_hash(),
        overlay.clone(),
    );
    let canonical = provider.canonical_in_memory_state();
    let mut engine = BasicEngineValidator::new(
        provider.clone(),
        Arc::new(
            n42_consensus::N42Consensus::new(spec.clone())
                .with_header_profile(N42HeaderProfile::Gov5H2)
                .with_profile1_header_gate(n42_node::profile1_header_gate(&spec.genesis).expect("gate").expect("Profile 1")),
        ),
        evm.clone(),
        N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2),
        tree_config,
        Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
        overlay.clone(),
        reth_tasks::Runtime::test(),
    )
    .with_state_root_strategy(Arc::new(
        n42_node::qmdb_state_root::Gov5QmdbStateRootStrategy::new(store.clone()).with_chain_spec(spec.clone()),
    ));

    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(keccak256(b"n42-profile1-vectors-sender").0)?);
    let mut nonce = 0;
    let mut sign = |to: Address, value: u64, words: &[u64]| -> N42TxEnvelope {
        let input: Vec<u8> = words.iter().flat_map(|word| U256::from(*word).to_be_bytes::<32>()).collect();
        let tx = TxEip1559 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit: 1_000_000,
            max_fee_per_gas: 10_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: TxKind::Call(to),
            value: U256::from(value),
            access_list: Default::default(),
            input: input.into(),
        };
        nonce += 1;
        reth_testing_utils::generators::sign_tx_with_key_pair(key, reth_ethereum_primitives::Transaction::Eip1559(tx)).into()
    };
    let [made, paid, later] = children;
    let blocks = [
        vec![
            sign(factories[0], 0, &[1, 1]), // made, slot 1, destroyed
            sign(made, 1, &[]),             // paid
            sign(factories[0], 0, &[2, 0]), // made again, slot 2
            sign(factories[1], 0, &[1, 1]),
            sign(paid, 5, &[]), // only paid
            sign(factories[2], 0, &[1, 1]),
        ],
        vec![sign(factories[2], 0, &[3, 0])], // made again in the next block
    ];
    let code = keccak256(hex::decode(CHILD)?);
    let empty = alloy_primitives::KECCAK256_EMPTY;
    // (account, nonce, balance, code, its storage), by hand.
    let want = [
        vec![(made, 1u64, 1u64, code, Some(2u64)), (paid, 0, 5, empty, None)],
        vec![(later, 1, 0, code, Some(3))],
    ];
    let mut parent = genesis_header;
    for (view, transactions) in blocks.into_iter().enumerate() {
        let parent_state = provider.state_by_block_hash(parent.hash())?;
        let produced = produce(&spec, &config, &evm, &mut tree, parent_state, &parent, view as u64 + 1, transactions, &keys, |_| {})?;
        let checked = engine
            .validate_block_with_state::<N42EngineTypes>(
                BlockOrPayload::Payload(produced.payload.clone()),
                TreeCtx::new(&mut state, &canonical),
            )
            .map_err(|e| eyre::eyre!("refused: {e:?}"))?;
        // The block's writes, with those of the three contracts replaced by the ones by hand.
        let ours: Vec<_> = children
            .iter()
            .flat_map(|child| {
                let child = child.into_array();
                (0u64..5)
                    .map(move |slot| n42_twig_core::qmdb_compat::gov5_storage_key(&child, &U256::from(slot).to_be_bytes()))
                    .chain([n42_twig_core::qmdb_compat::gov5_account_key(&child)])
            })
            .collect();
        let output = &checked.executed_block.execution_output;
        let mut operations = gov5_block_operations(&output.state, &[], spec.as_ref(), parent.header.timestamp + config.block_interval_ms / 1000);
        let before = operations.len();
        operations.retain(|operation| !ours.contains(&operation.key));
        assert!(operations.len() < before);
        for (who, nonce, balance, code, slot) in &want[view] {
            let who = who.into_array();
            operations.push(QmdbOperation {
                key: n42_twig_core::qmdb_compat::gov5_account_key(&who),
                value: Some(n42_twig_core::qmdb_compat::encode_gov5_account_value(*nonce, &U256::from(*balance).to_be_bytes(), &code.0)),
            });
            if let Some(slot) = slot {
                operations.push(QmdbOperation {
                    key: n42_twig_core::qmdb_compat::gov5_storage_key(&who, &U256::from(*slot).to_be_bytes()),
                    value: Some(U256::from(0x42).to_be_bytes::<32>().to_vec()),
                });
            }
        }
        let root = B256::from(by_hand.apply_sorted_ops(operations)?);
        assert_eq!(store.root_for(produced.header.hash())?, Some(root), "the engine's QMDB root is the one by hand");
        writer.borrow_mut().insert_executed(checked.executed_block.clone());
        writer.borrow_mut().update_chain(NewCanonicalChain::Commit { new: vec![checked.executed_block] });
        parent = produced.header;
    }
    let read = provider.state_by_block_hash(parent.hash())?;
    for (child, slot) in [(made, Some(2)), (paid, None), (later, Some(3))] {
        for at in 0u64..5 {
            let value = read.storage(child, B256::from(U256::from(at)))?.unwrap_or_default();
            assert_eq!(value, if slot == Some(at) { U256::from(0x42) } else { U256::ZERO }, "{child} slot {at}");
        }
    }
    Ok(())
}
