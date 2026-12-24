//! BLOCKHASH of a block inside the 256-block window whose hash this node does
//! not hold (reth patch 23, `reth-blockhash-unknown-is-error`).
//!
//! `StateProviderDatabase` used to make zero of such a hash. The block then
//! executed to another state than on every other node, and the answer was a
//! verdict on the block: a wrong own result, or INVALID. It is a database
//! error now. This file holds the engine side of it, over reth's real engine
//! tree task and N42's validator, consensus and QMDB root strategy: the
//! answer is an error and not INVALID, the task goes on, the block is not
//! remembered as invalid, nothing is filed for it, and the same payload is
//! valid once the hash can be read. The orchestrator side (what it does with
//! that error) is `n42-consensus-service`'s `orchestrator/tests/blockhash.rs`.
//!
//! Code that an account names and the database does not hold is the same case
//! (reth patch 24, `reth-missing-bytecode-is-error`): it used to execute as
//! empty code, and has its tests here for the shared engine.
//!
//! The state adapter registry is process-global and write-once, hence a test
//! binary of its own; its tests take turns on the switch.

use alloy_consensus::{BlockBody, EMPTY_OMMER_ROOT_HASH, Header, TxEip1559, proofs};
use alloy_eips::eip4895::{Withdrawal, Withdrawals};
use alloy_primitives::{Address, B256, Bloom, Bytes, TxKind, U256, keccak256};
use alloy_rpc_types_engine::{
    ExecutionData, ForkchoiceState, PayloadAttributes, PayloadStatus, PayloadStatusEnum,
};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, Profile1Config, Profile1Header};
use n42_consensus::N42HeaderProfile;
use n42_execution::N42EvmConfig;
use n42_node::{
    el::{ElError, ExecutionLayer, FollowerImport, RethExecutionLayer},
    engine_types::N42EngineTypes,
    engine_validator::N42EngineValidator,
    native_pool::N42PooledTransaction,
    payload::N42InnerPayloadBuilder,
    qmdb_state::gov5_block_operations,
    qmdb_state_root::Gov5QmdbStateRootStore,
};
use n42_primitives::BlsSecretKey;
use n42_twig_core::qmdb_compat::QmdbCompatTree;
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope};
use reth_chainspec::{ChainSpec, EthChainSpec};
use reth_engine_primitives::{BeaconEngineMessage, ConsensusEngineHandle};
use reth_engine_tree::{
    engine::{EngineApiKind, EngineApiRequest, FromEngine},
    persistence::{PersistenceAction, PersistenceHandle},
    tree::{EngineApiTreeHandler, TreeConfig, payload_validator::BasicEngineValidator},
};
use reth_evm::execute::{BasicBlockExecutor, BlockExecutionOutput, Executor};
use reth_primitives_traits::{Account, RecoveredBlock, SealedHeader, SignedTransaction};
use reth_provider::{
    providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
};
use reth_storage_api::{
    AccountReader, BlockHashReader, BytecodeReader, HashedPostStateProvider, StateProofProvider,
    StateProvider, StateProviderBox, StateProviderFactory, StateRootProvider, StorageRootProvider,
    errors::ProviderResult, n42_state::BlockStateAdapter,
};
use reth_transaction_pool::{
    CoinbaseTipOrdering, Pool, PoolTransaction, TransactionOrigin, TransactionPool,
    blobstore::InMemoryBlobStore, noop::MockTransactionValidator,
};
use secp256k1::{Keypair, SecretKey};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

// ---------------------------------------------------------------------------
// The switch: a block number whose hash the node does not hold.

/// How a hash is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missing {
    /// No header at all: the reader answers `None`.
    Absent,
    /// The placeholder header a snapshot import writes below its anchor: the
    /// reader answers the zero hash.
    Placeholder,
}

/// What this node does not hold.
#[derive(Clone, Copy, Debug)]
enum Gap {
    /// The hash of block 1.
    Hash(Missing),
    /// The asker's code.
    Code,
}

impl Gap {
    fn open(self) {
        match self {
            Self::Hash(how) => hide(1, how),
            Self::Code => *HIDDEN_CODE.lock().unwrap() = Some(asker_code_hash()),
        }
    }

    /// The end of the engine's error.
    fn error(self) -> String {
        match self {
            // The text the orchestrator's tests feed back (`orchestrator/tests/blockhash.rs`).
            Self::Hash(_) => ": database error: no header found for Number(1)".to_owned(),
            Self::Code => format!(
                "the database holds no code for code hash {}: it is incomplete",
                asker_code_hash()
            ),
        }
    }
}

fn asker_code_hash() -> B256 {
    keccak256(alloy_primitives::hex::decode(ASKER_CODE).unwrap())
}

/// The code hash whose code is out of the database.
static HIDDEN_CODE: Mutex<Option<B256>> = Mutex::new(None);

static HIDDEN: Mutex<Option<(u64, Missing)>> = Mutex::new(None);
/// The tests of this binary take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn hide(number: u64, how: Missing) {
    *HIDDEN.lock().unwrap() = Some((number, how));
}

fn restore() {
    *HIDDEN.lock().unwrap() = None;
    *HIDDEN_CODE.lock().unwrap() = None;
}

/// Every state provider of the process, with the hidden number's hash gone.
struct Adapter;

impl BlockStateAdapter for Adapter {
    fn wrap(&self, _hash: B256, inner: StateProviderBox) -> ProviderResult<StateProviderBox> {
        Ok(Box::new(Hiding { inner }))
    }
}

fn register_adapter() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| assert!(reth_storage_api::n42_state::register(Arc::new(Adapter))));
}

struct Hiding {
    inner: StateProviderBox,
}

impl Hiding {
    fn as_ref(&self) -> &dyn StateProvider {
        self.inner.as_ref()
    }
}

impl BlockHashReader for Hiding {
    fn block_hash(&self, number: u64) -> ProviderResult<Option<B256>> {
        match *HIDDEN.lock().unwrap() {
            Some((hidden, Missing::Absent)) if hidden == number => Ok(None),
            Some((hidden, Missing::Placeholder)) if hidden == number => Ok(Some(B256::ZERO)),
            _ => self.inner.block_hash(number),
        }
    }

    fn canonical_hashes_range(&self, start: u64, end: u64) -> ProviderResult<Vec<B256>> {
        self.inner.canonical_hashes_range(start, end)
    }
}

impl AccountReader for Hiding {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        self.inner.basic_account(address)
    }
}

impl BytecodeReader for Hiding {
    fn bytecode_by_hash(
        &self,
        hash: &B256,
    ) -> ProviderResult<Option<reth_primitives_traits::Bytecode>> {
        if *HIDDEN_CODE.lock().unwrap() == Some(*hash) {
            return Ok(None);
        }
        self.inner.bytecode_by_hash(hash)
    }
}

impl StateProvider for Hiding {
    fn storage(&self, account: Address, key: B256) -> ProviderResult<Option<U256>> {
        self.inner.storage(account, key)
    }
}

reth_storage_api::macros::delegate_impls_to_as_ref!(
    for Hiding =>
    HashedPostStateProvider {
        fn hashed_post_state(&self, state: &reth_trie_common::bundle_state::BundleState) -> ProviderResult<reth_trie_common::HashedPostState>;
    }
    StateRootProvider {
        fn state_root(&self, state: reth_trie_common::HashedPostState) -> ProviderResult<B256>;
        fn state_root_from_nodes(&self, input: reth_trie_common::TrieInput) -> ProviderResult<B256>;
        fn state_root_with_updates(&self, state: reth_trie_common::HashedPostState) -> ProviderResult<(B256, reth_trie_common::updates::TrieUpdates)>;
        fn state_root_from_nodes_with_updates(&self, input: reth_trie_common::TrieInput) -> ProviderResult<(B256, reth_trie_common::updates::TrieUpdates)>;
    }
    StorageRootProvider {
        fn storage_root(&self, address: Address, state: reth_trie_common::HashedStorage) -> ProviderResult<B256>;
        fn storage_proof(&self, address: Address, slot: B256, state: reth_trie_common::HashedStorage) -> ProviderResult<reth_trie_common::StorageProof>;
        fn storage_multiproof(&self, address: Address, slots: &[B256], state: reth_trie_common::HashedStorage) -> ProviderResult<reth_trie_common::StorageMultiProof>;
    }
    StateProofProvider {
        fn proof(&self, input: reth_trie_common::TrieInput, address: Address, slots: &[B256]) -> ProviderResult<reth_trie_common::AccountProof>;
        fn multiproof(&self, input: reth_trie_common::TrieInput, targets: reth_trie_common::MultiProofTargets) -> ProviderResult<reth_trie_common::MultiProof>;
        fn multiproof_v2(&self, targets: reth_trie_common::MultiProofTargetsV2, requires_masks: bool) -> ProviderResult<reth_trie_common::DecodedMultiProofV2>;
        fn witness(&self, input: reth_trie_common::TrieInput, target: reth_trie_common::HashedPostState, mode: reth_trie_common::ExecutionWitnessMode) -> ProviderResult<Vec<Bytes>>;
    }
);

// ---------------------------------------------------------------------------
// The chain.

/// Stores BLOCKHASH(calldata[0..32]) in slot 0: PUSH1 0, CALLDATALOAD,
/// BLOCKHASH, PUSH1 0, SSTORE, STOP.
const ASKER: Address = Address::with_last_byte(0xb1);
const ASKER_CODE: &str = "0x6000354060005500";
const RECIPIENT: Address = Address::with_last_byte(0x70);

fn read_json(path: PathBuf) -> Value {
    serde_json::from_slice(
        &std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
    .expect("json")
}

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// V1's test genesis plus V3's funded sender, a recipient and the asker.
fn genesis() -> Value {
    let mut genesis =
        read_json(manifest().join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json"));
    let v3 = read_json(manifest().join("testdata/profile1/gov5/V3/main.json"));
    for (who, account) in v3["allocAdditions"].as_object().expect("allocAdditions") {
        genesis["alloc"][who] = account.clone();
    }
    genesis["alloc"][format!("{RECIPIENT:#x}")] = json!({ "balance": "0x1" });
    genesis["alloc"][format!("{ASKER:#x}")] = json!({
        "balance": "0x0",
        "code": ASKER_CODE,
        "storage": { format!("{:#x}", B256::ZERO): format!("{:#x}", B256::with_last_byte(1)) },
    });
    genesis
}

/// V3's funded sender (key = keccak256("n42-profile1-vectors-sender")).
fn sender() -> Keypair {
    let secret = keccak256(b"n42-profile1-vectors-sender");
    Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"))
}

fn validator_keys() -> Vec<BlsSecretKey> {
    let v1 =
        read_json(manifest().join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json"));
    v1["validators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|validator| {
            let bytes: [u8; 32] =
                alloy_primitives::hex::decode(validator["blsSecretKey"].as_str().unwrap())
                    .unwrap()
                    .try_into()
                    .unwrap();
            BlsSecretKey::from_bytes(&bytes).unwrap()
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Tx {
    Transfer,
    /// Asks for the hash of this block number and stores it.
    Ask(u64),
}

struct Signer {
    chain_id: u64,
    nonce: u64,
}

impl Signer {
    fn sign(&mut self, tx: Tx) -> N42TxEnvelope {
        let (to, value, input) = match tx {
            Tx::Transfer => (RECIPIENT, U256::from(1), Bytes::new()),
            Tx::Ask(number) => (
                ASKER,
                U256::ZERO,
                Bytes::from(U256::from(number).to_be_bytes::<32>().to_vec()),
            ),
        };
        let signed = reth_testing_utils::generators::sign_tx_with_key_pair(
            sender(),
            reth_ethereum_primitives::Transaction::Eip1559(TxEip1559 {
                chain_id: self.chain_id,
                nonce: self.nonce,
                gas_limit: 100_000,
                max_fee_per_gas: 10_000_000_000,
                max_priority_fee_per_gas: 1_000_000_000,
                to: TxKind::Call(to),
                value,
                access_list: Default::default(),
                input,
            }),
        );
        self.nonce += 1;
        signed.into()
    }
}

/// What the leader of `view` builds on `parent`: the block executed on the
/// parent's state, sealed into its Profile-1 header.
#[allow(clippy::too_many_arguments)]
fn produce(
    spec: &Arc<ChainSpec>,
    config: &Profile1Config,
    evm: &N42EvmConfig,
    tree: &mut QmdbCompatTree,
    state: StateProviderBox,
    parent: &Profile1Header,
    view: u64,
    transactions: Vec<N42TxEnvelope>,
    keys: &[BlsSecretKey],
) -> eyre::Result<(Profile1Header, ExecutionData)> {
    let leader = (view % config.validators.len() as u64) as usize;
    let coinbase = config.validators[leader].address;
    let rewards = [coinbase, config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
        address,
        amount: config.dev_block_reward,
    });
    let withdrawals: Vec<Withdrawal> = n42_consensus::gov5_rewards_to_withdrawals(&rewards)?;
    let timestamp = parent.header.timestamp + config.block_interval_ms / 1000;
    let base_fee = parent
        .header
        .next_block_base_fee(spec.base_fee_params_at_timestamp(timestamp))
        .expect("London");
    let mut header = Header {
        parent_hash: parent.hash(),
        ommers_hash: EMPTY_OMMER_ROOT_HASH,
        beneficiary: coinbase,
        transactions_root: proofs::calculate_transaction_root(&transactions),
        withdrawals_root: Some(proofs::calculate_withdrawals_root(&withdrawals)),
        number: parent.header.number + 1,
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
    let body = BlockBody {
        transactions,
        ommers: Vec::new(),
        withdrawals: Some(Withdrawals::new(withdrawals)),
    };
    let block = RecoveredBlock::new_unhashed(
        Block {
            header: header.clone(),
            body: body.clone(),
        },
        senders,
    );
    let db = reth_evm::database::StateProviderDatabase::new(
        <StateProviderBox as StateProvider>::into_evm_state_provider(state),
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
    header.gas_used = own.gas_used;
    header.logs_bloom = own.logs_bloom;
    header.requests_hash = Some(own.requests_hash);
    let standard = Block { header, body };
    let execution = ExecutionData::from_block_unchecked(standard.header.hash_slow(), &standard);
    let carried = n42_consensus::executed_fields(&parent.hash()).expect("the parent's result");
    let built = n42_network::seal_built_payload_for_profile1(
        &execution,
        view,
        None,
        &carried,
        B256::ZERO,
        &keys[leader],
    )?;
    n42_consensus::remember_executed_fields(built.header.hash(), own)?;
    Ok((built.header, built.payload))
}

// ---------------------------------------------------------------------------
// One node's execution side: database, QMDB store and a running engine tree.

type Provider = BlockchainProvider<
    reth_node_types::NodeTypesWithDBAdapter<
        n42_node::N42Node,
        Arc<reth_db::test_utils::TempDatabase<reth_db::DatabaseEnv>>,
    >,
>;

struct Node {
    provider: Provider,
    engine: ConsensusEngineHandle<N42EngineTypes>,
    store: Arc<Gov5QmdbStateRootStore>,
    evm: N42EvmConfig,
    // Held so their senders do not fail and the store's file stays.
    _persistence: std::sync::mpsc::Receiver<PersistenceAction<N42Primitives>>,
    _events: Box<dyn std::any::Any + Send>,
    _payloads: Box<dyn std::any::Any + Send>,
    _directory: tempfile::TempDir,
}

struct Chain {
    spec: Arc<ChainSpec>,
    config: Profile1Config,
    genesis: Profile1Header,
}

impl Chain {
    fn new() -> eyre::Result<Self> {
        register_adapter();
        let (spec, config, genesis) =
            n42_chainspec::profile1::profile1_chain_spec(&genesis()).expect("Profile-1 genesis");
        n42_consensus::remember_gov5_native_header(&genesis.encode());
        n42_consensus::remember_executed_fields(
            genesis.hash(),
            n42_consensus::ExecutedFields::carried_by(&genesis.header),
        )?;
        Ok(Self {
            spec: Arc::new(spec),
            config,
            genesis,
        })
    }

    fn node(&self, tree_config: TreeConfig) -> eyre::Result<Node> {
        let spec = self.spec.clone();
        let factory =
            create_test_provider_factory_with_node_types::<n42_node::N42Node>(spec.clone());
        assert_eq!(
            reth_db_common::init::init_genesis(&factory)?,
            self.genesis.hash()
        );
        let overlay = factory.overlay_manager().clone();
        let provider = BlockchainProvider::new(factory)?;
        let tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
        let directory = tempfile::tempdir()?;
        let store = Arc::new(Gov5QmdbStateRootStore::persistent(
            self.genesis.hash(),
            B256::from(tree.root()),
            tree.snapshot(),
            100,
            directory.path().join("state.bin"),
        )?);
        let evm = N42EvmConfig::new(spec.clone());
        let consensus = Arc::new(
            n42_consensus::N42Consensus::new(spec.clone())
                .with_header_profile(N42HeaderProfile::Gov5H2)
                .with_profile1_header_gate(
                    n42_node::profile1_header_gate(&spec.genesis)
                        .expect("gate")
                        .expect("a Profile-1 genesis"),
                ),
        );
        let runtime = reth_tasks::Runtime::test();
        let validator = BasicEngineValidator::new(
            provider.clone(),
            consensus.clone(),
            evm.clone(),
            N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2),
            tree_config.clone(),
            Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
            overlay.clone(),
            runtime.clone(),
        )
        .with_state_root_strategy(Arc::new(
            n42_node::qmdb_state_root::Gov5QmdbStateRootStrategy::new(store.clone())
                .with_chain_spec(spec),
        ));
        let (persistence_tx, persistence) = std::sync::mpsc::channel();
        let (payload_tx, payloads) = tokio::sync::mpsc::unbounded_channel();
        let (to_tree, events) = EngineApiTreeHandler::spawn_new(
            provider.clone(),
            consensus,
            validator,
            PersistenceHandle::<N42Primitives>::new(persistence_tx),
            reth_payload_builder::PayloadBuilderHandle::<N42EngineTypes>::new(payload_tx),
            provider.canonical_in_memory_state(),
            overlay,
            tree_config,
            EngineApiKind::Ethereum,
            evm.clone(),
            runtime,
        );
        // The engine's message handler: every request of the handle goes to
        // the tree task as it is.
        let (engine_tx, mut requests) =
            tokio::sync::mpsc::unbounded_channel::<BeaconEngineMessage<N42EngineTypes>>();
        std::thread::spawn(move || {
            while let Some(message) = requests.blocking_recv() {
                let request = FromEngine::Request(EngineApiRequest::Beacon(message));
                if to_tree.send(request).is_err() {
                    break;
                }
            }
        });
        Ok(Node {
            provider,
            engine: ConsensusEngineHandle::new(engine_tx),
            store,
            evm,
            _persistence: persistence,
            _events: Box::new(events),
            _payloads: Box::new(payloads),
            _directory: directory,
        })
    }

    /// Blocks 1.. with these transactions, produced on a node of their own.
    async fn blocks(
        &self,
        traffic: &[Vec<Tx>],
    ) -> eyre::Result<Vec<(Profile1Header, ExecutionData)>> {
        let node = self.node(tree_config())?;
        let el = RethExecutionLayer::engine_only(node.engine.clone());
        let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&self.spec.genesis)?;
        let keys = validator_keys();
        let mut signer = Signer {
            chain_id: self.spec.chain().id(),
            nonce: 0,
        };
        let mut parent = self.genesis.clone();
        let mut blocks = Vec::new();
        for (index, txs) in traffic.iter().enumerate() {
            let transactions = txs.iter().map(|tx| signer.sign(*tx)).collect();
            let state = node.provider.state_by_block_hash(parent.hash())?;
            let (header, payload) = produce(
                &self.spec,
                &self.config,
                &node.evm,
                &mut tree,
                state,
                &parent,
                index as u64 + 1,
                transactions,
                &keys,
            )?;
            import_canonical(&el, &payload).await;
            blocks.push((header.clone(), payload));
            parent = header;
        }
        Ok(blocks)
    }
}

/// No persistence during a test: its service is a channel nobody reads.
fn tree_config() -> TreeConfig {
    TreeConfig::default()
        // The default of 4 GiB a node is allocated at once; this file builds many nodes.
        .with_cross_block_cache_size(16 << 20)
        .with_persistence_backpressure_threshold(2_000)
        .with_persistence_threshold(1_000)
        .with_has_enough_parallelism(true)
}

async fn import_canonical(el: &RethExecutionLayer, payload: &ExecutionData) {
    let hash = payload.block_hash();
    let status = el.new_payload(payload.clone()).await.expect("an answer");
    assert_eq!(status.status, PayloadStatusEnum::Valid, "{status:?}");
    let updated = el
        .fork_choice_updated(ForkchoiceState {
            head_block_hash: hash,
            safe_block_hash: B256::ZERO,
            finalized_block_hash: B256::ZERO,
        })
        .await
        .expect("an answer");
    assert!(updated.is_valid(), "{updated:?}");
}

/// The answer that is no verdict: an error naming what is missing.
#[track_caller]
fn assert_no_verdict(answer: &Result<PayloadStatus, ElError>, gap: Gap) {
    match answer {
        Ok(status) => panic!("a verdict on a block this node could not execute: {status:?}"),
        Err(error) => assert!(
            error
                .0
                .starts_with("internal EVM error occurred when executing transaction 0x")
                && error.0.ends_with(&gap.error()),
            "another error than {gap:?}: {error:?}"
        ),
    }
}

type Cached = (BlockExecutionOutput<n42_tx_types::Receipt>, Vec<Address>);

/// The asking block 3 on a node that holds blocks 1 and 2, with the gap open:
/// refused without a verdict, then valid once it is closed.
async fn unknown_then_known(
    chain: &Chain,
    blocks: &[(Profile1Header, ExecutionData)],
    config: TreeConfig,
    gap: Gap,
) -> eyre::Result<()> {
    let node = chain.node(config)?;
    let el = RethExecutionLayer::engine_only(node.engine.clone());
    for (_, payload) in &blocks[..2] {
        import_canonical(&el, payload).await;
    }
    let (asking, child) = (&blocks[2].1, &blocks[3].1);
    let hash = asking.block_hash();
    let head = node
        .provider
        .canonical_in_memory_state()
        .get_canonical_head()
        .hash();

    gap.open();
    // Twice: the second answer would be INVALID from the tree's cache, with
    // no execution, had the first one put the block on the invalid list.
    for _ in 0..2 {
        assert_no_verdict(&el.new_payload(asking.clone()).await, gap);
        assert_eq!(node.store.root_for(hash)?, None, "no root for the block");
        assert!(
            reth_evm::payload_cache::take_payload_execution::<Cached>(&hash).is_none(),
            "no output is filed for the block"
        );
    }
    // Its child is a block on an unknown parent, not one on an invalid one.
    let status = el
        .new_payload(child.clone())
        .await
        .expect("the engine answers");
    assert_eq!(status.status, PayloadStatusEnum::Syncing, "{status:?}");
    assert_eq!(
        node.provider
            .canonical_in_memory_state()
            .get_canonical_head()
            .hash(),
        head,
        "the head has not moved"
    );

    restore();
    import_canonical(&el, asking).await;
    import_canonical(&el, child).await;
    Ok(())
}

/// Blocks 1 and 2 (transfers), 3 (asks for hash 1) and 4 (transfers).
fn traffic(asking: Vec<Tx>) -> Vec<Vec<Tx>> {
    vec![
        vec![Tx::Transfer],
        vec![Tx::Transfer],
        asking,
        vec![Tx::Transfer],
    ]
}

/// A block the engine executes itself, alone and with enough transactions
/// for the prewarm workers, whose results the validation may take over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_gives_no_verdict_on_an_unknown_blockhash() -> eyre::Result<()> {
    let _turn = TURN.lock().await;
    restore();
    let chain = Chain::new()?;
    for txs in [1usize, 40] {
        let blocks = chain.blocks(&traffic(vec![Tx::Ask(1); txs])).await?;
        for how in [Missing::Absent, Missing::Placeholder] {
            for reuse in [false, true] {
                let config = tree_config().with_prewarm_reuse(reuse);
                unknown_then_known(&chain, &blocks, config, Gap::Hash(how)).await?;
            }
        }
    }
    Ok(())
}

/// Code that is not in the database: an error naming the code hash, no
/// verdict, and the same block is valid once the code is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_gives_no_verdict_on_code_it_does_not_hold() -> eyre::Result<()> {
    let _turn = TURN.lock().await;
    restore();
    let chain = Chain::new()?;
    for txs in [1usize, 40] {
        let blocks = chain.blocks(&traffic(vec![Tx::Ask(1); txs])).await?;
        for reuse in [false, true] {
            let config = tree_config().with_prewarm_reuse(reuse);
            unknown_then_known(&chain, &blocks, config, Gap::Code).await?;
        }
    }
    Ok(())
}

/// The follower's parallel import: the transfers in front run in batches, the
/// asking transaction behind them ends it and nothing is filed: the engine
/// executes the block itself, as above. On a Cancun chain, since the import
/// leaves every block with Profile 1's Amsterdam rules to the engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_parallel_import_files_nothing_on_an_unknown_blockhash() -> eyre::Result<()> {
    let _turn = TURN.lock().await;
    restore();
    register_adapter();
    let alloc: alloy_genesis::Genesis = serde_json::from_value(genesis())?;
    let mut spec = (*n42_chainspec::n42_dev_chainspec()).clone();
    spec = ChainSpec::builder()
        .chain(spec.chain)
        .genesis(alloy_genesis::Genesis {
            alloc: alloc.alloc,
            gas_limit: 30_000_000,
            ..Default::default()
        })
        .cancun_activated()
        .build();
    let spec = Arc::new(spec);
    let factory = create_test_provider_factory_with_node_types::<n42_node::N42Node>(spec.clone());
    let parent = reth_db_common::init::init_genesis(&factory)?;
    let provider = BlockchainProvider::new(factory)?;
    let mut signer = Signer {
        chain_id: spec.chain().id(),
        nonce: 0,
    };
    // Block 1 asks for the genesis.
    let mut transactions: Vec<_> = (0..8).map(|_| signer.sign(Tx::Transfer)).collect();
    transactions.push(signer.sign(Tx::Ask(0)));
    let block = Block {
        header: Header {
            parent_hash: parent,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            transactions_root: proofs::calculate_transaction_root(&transactions),
            withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
            number: 1,
            gas_limit: 30_000_000,
            timestamp: 1,
            base_fee_per_gas: Some(7),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        },
        body: BlockBody {
            transactions,
            ommers: Vec::new(),
            withdrawals: Some(Default::default()),
        },
    };
    let hash = block.header.hash_slow();
    let payload = ExecutionData::from_block_unchecked(hash, &block);
    let import = FollowerImport::new(N42EvmConfig::new(spec), move |hash| {
        provider.state_by_block_hash(hash).ok()
    });
    let gaps: [fn(); 3] = [
        || hide(0, Missing::Absent),
        || hide(0, Missing::Placeholder),
        || Gap::Code.open(),
    ];
    for open in gaps {
        open();
        assert!(!tokio::task::block_in_place(|| import.prepare(&payload)));
        assert!(reth_evm::payload_cache::take_payload_execution::<Cached>(&hash).is_none());
        // It is the gap it stopped at: without it the import takes the block.
        restore();
        assert!(tokio::task::block_in_place(|| import.prepare(&payload)));
        let (output, _) = reth_evm::payload_cache::take_payload_execution::<Cached>(&hash)
            .expect("the output is filed");
        assert_eq!(
            output.state.storage(&ASKER, U256::ZERO),
            Some(U256::from_be_bytes(parent.0)),
            "the real hash was stored"
        );
        FollowerImport::discard(&hash);
    }
    Ok(())
}

/// A number outside the window is zero by the opcode's definition and never
/// reaches the reader: the block stays valid whatever this node holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_number_outside_the_window_is_still_zero() -> eyre::Result<()> {
    let _turn = TURN.lock().await;
    restore();
    let chain = Chain::new()?;
    // Block 3 asks for itself and for a later block.
    let blocks = chain.blocks(&traffic(vec![Tx::Ask(3), Tx::Ask(9)])).await?;
    let node = chain.node(tree_config())?;
    let el = RethExecutionLayer::engine_only(node.engine.clone());
    import_canonical(&el, &blocks[0].1).await;
    import_canonical(&el, &blocks[1].1).await;
    for number in [3, 9] {
        hide(number, Missing::Absent);
        assert_eq!(
            el.new_payload(blocks[2].1.clone())
                .await
                .expect("an answer")
                .status,
            PayloadStatusEnum::Valid
        );
    }
    restore();
    Ok(())
}

/// The payload builder: no payload is built on a hash this node does not
/// hold, the transaction is not dropped as invalid, and the next build has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_builder_seals_no_block_on_an_unknown_blockhash() -> eyre::Result<()> {
    let _turn = TURN.lock().await;
    restore();
    let chain = Chain::new()?;
    // Empty blocks: the pool's test validator takes every sender at nonce 0.
    let blocks = chain.blocks(&[vec![], vec![]]).await?;
    let node = chain.node(tree_config())?;
    let el = RethExecutionLayer::engine_only(node.engine.clone());
    for (_, payload) in &blocks {
        import_canonical(&el, payload).await;
    }
    let pool = Pool::new(
        MockTransactionValidator::<N42PooledTransaction>::default(),
        CoinbaseTipOrdering::default(),
        InMemoryBlobStore::default(),
        Default::default(),
    );
    let mut signer = Signer {
        chain_id: chain.spec.chain().id(),
        nonce: 0,
    };
    for tx in [Tx::Transfer, Tx::Ask(1)] {
        let recovered = signer
            .sign(tx)
            .try_into_recovered()
            .map_err(|_| eyre::eyre!("signature recovery failed"))?;
        pool.add_transaction(
            TransactionOrigin::Local,
            N42PooledTransaction::try_from_consensus(recovered)?,
        )
        .await?;
    }
    let parent: SealedHeader = node
        .provider
        .canonical_in_memory_state()
        .get_canonical_head();
    let attributes = PayloadAttributes {
        timestamp: parent.timestamp + chain.config.block_interval_ms / 1000,
        suggested_fee_recipient: chain.config.validators[0].address,
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals: Some(Default::default()),
        ..Default::default()
    };
    for parallel in [false, true] {
        let builder = N42InnerPayloadBuilder::new(
            node.provider.clone(),
            pool.clone(),
            node.evm.clone(),
            reth_ethereum_payload_builder::EthereumBuilderConfig::new()
                .with_gas_limit(chain.config.gas_limit)
                .with_skip_state_root(true),
            Arc::new(n42_node::SharedConsensusState::new(
                n42_consensus::ValidatorSet::new(&[], 0),
            )),
        )
        .with_parallel_transfers(parallel);
        for how in [Missing::Absent, Missing::Placeholder] {
            hide(1, how);
            let error = tokio::task::block_in_place(|| {
                builder.build_on(parent.clone(), attributes.clone())
            })
            .expect_err("no payload on an unknown hash");
            assert!(
                error.to_string().contains("no header found for"),
                "{error:?}"
            );
            restore();
            let payload = tokio::task::block_in_place(|| {
                builder.build_on(parent.clone(), attributes.clone())
            })?;
            assert_eq!(payload.block().body().transactions.len(), 2);
        }
    }
    Ok(())
}
