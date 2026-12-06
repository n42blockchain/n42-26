//! Log filters on a Profile-1 chain (reth patch 22, `reth-p1-logs-bloom`).
//!
//! Deferred execution (A10/AM25): header N carries block N-1's execution
//! result, its `logsBloom` included. reth stores and serves that header
//! unchanged, and its log filters gated block N by header N's bloom, so an
//! address or topic filter found block N's logs only when block N-1 happened
//! to set the same bloom bits. With `deferred_logs_bloom` (set by
//! `n42_node::native_rpc::deferred_logs_bloom` on a Profile-1 genesis) block
//! N is gated by header N+1's bloom, and read without a gate when N+1 is not
//! N's canonical child (the tip).
//!
//! The chain here is produced the way a leader produces it (executed on the
//! engine's state, QMDB root and native receipts root, sealed into the
//! 24-element header by `n42_network::seal_built_payload_for_profile1`) and
//! validated by reth's engine validator with N42's consensus, engine validator
//! and QMDB state-root strategy, then made canonical as a forkchoice update
//! does and, for its first blocks, persisted. reth's JSON-RPC `eth` modules
//! (`EthApi` with N42's converter, `EthFilter`, `EthPubSub`) and n42's
//! committed-head `logs` subscription run over the provider.

use alloy_consensus::{BlockBody, EMPTY_OMMER_ROOT_HASH, Header, TxEip1559, proofs};
use alloy_eips::eip4895::{Withdrawal, Withdrawals};
use alloy_primitives::{Address, B256, Bloom, Bytes, TxKind, U256, keccak256};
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
    SaveBlocksInput, providers::BlockchainProvider,
    test_utils::create_test_provider_factory_with_node_types,
};
use reth_storage_api::StateProviderFactory;
use secp256k1::{Keypair, SecretKey};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc, time::Duration};

fn read_json(path: PathBuf) -> Value {
    serde_json::from_slice(
        &std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
    .expect("json")
}

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Emits LOG2 with topics calldata[0..32] and calldata[32..64]:
/// PUSH1 32, CALLDATALOAD, PUSH1 0, CALLDATALOAD, PUSH1 0, PUSH1 0, LOG2, STOP.
const EMITTER_CODE: &str = "0x60203560003560006000a200";

/// The emitters of the random traffic.
const EMITTERS: [Address; 4] = [
    Address::with_last_byte(0xe1),
    Address::with_last_byte(0xe2),
    Address::with_last_byte(0xe3),
    Address::with_last_byte(0xe4),
];
/// Each emits in one block only.
const SOLO: Address = Address::with_last_byte(0xa1);
const BEFORE_SOLO: Address = Address::with_last_byte(0xa2);
const AT_HEAD: Address = Address::with_last_byte(0xa3);
const POLLED: Address = Address::with_last_byte(0xa4);
const REORGED: Address = Address::with_last_byte(0xa5);
const SUBSCRIBED_PAIR: Address = Address::with_last_byte(0xa6);
const SUBSCRIBED_TIP: Address = Address::with_last_byte(0xa7);
const COMMITTED: Address = Address::with_last_byte(0xa8);
const COMMITTED_TIP: Address = Address::with_last_byte(0xa9);
/// The sibling of the reorged block emits from here instead.
const SIBLING: Address = Address::with_last_byte(0xaa);
/// Logs in a block that is canonical but never committed (replaced by a
/// sibling), and in the sibling that is committed instead.
const ABANDONED: Address = Address::with_last_byte(0xab);
const COMMITTED_LATER: Address = Address::with_last_byte(0xac);
const SPECIAL: [Address; 12] = [
    SOLO,
    BEFORE_SOLO,
    AT_HEAD,
    POLLED,
    REORGED,
    SUBSCRIBED_PAIR,
    SUBSCRIBED_TIP,
    COMMITTED,
    COMMITTED_TIP,
    SIBLING,
    ABANDONED,
    COMMITTED_LATER,
];
/// EIP-7708: a value transfer logs from this address.
const TRANSFER_LOGGER: Address = Address::new([
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xfe,
]);

fn topic(n: u8) -> B256 {
    B256::with_last_byte(0x10 + n)
}

/// V1's test genesis plus V3's funded sender, the transfer recipients and
/// the emitter contracts.
fn genesis() -> Value {
    let mut genesis =
        read_json(manifest().join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json"));
    let v3 = read_json(manifest().join("testdata/profile1/gov5/V3/main.json"));
    for (who, account) in v3["allocAdditions"].as_object().expect("allocAdditions") {
        genesis["alloc"][who] = account.clone();
    }
    // The recipients of the transfers exist, so a transfer creates no
    // account (whose state gas a test transaction would not cover).
    for recipient in 0x70..0x74 {
        genesis["alloc"][format!("{:#x}", Address::with_last_byte(recipient))] =
            json!({ "balance": "0x1" });
    }
    for emitter in EMITTERS.iter().chain(SPECIAL.iter()) {
        genesis["alloc"][format!("{emitter:#x}")] =
            json!({ "balance": "0x0", "code": EMITTER_CODE });
    }
    genesis
}

/// V3's funded sender (key = keccak256("n42-profile1-vectors-sender")).
fn sender() -> Keypair {
    let secret = keccak256(b"n42-profile1-vectors-sender");
    Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"))
}

/// One transaction of the test traffic.
#[derive(Clone, Copy, Debug)]
enum Tx {
    /// A call to `emitter`, which logs `(topic0, topic1)`.
    Emit(Address, B256, B256),
    /// A transfer of 1 wei (an EIP-7708 log).
    Transfer(Address),
    /// A call without value to an account without code (no log).
    Silent(Address),
}

struct Signer {
    key: Keypair,
    chain_id: u64,
    nonce: u64,
}

impl Signer {
    fn sign(&mut self, tx: Tx) -> N42TxEnvelope {
        let (to, value, input) = match tx {
            Tx::Emit(emitter, topic0, topic1) => (
                emitter,
                U256::ZERO,
                Bytes::from([topic0.0, topic1.0].concat()),
            ),
            Tx::Transfer(to) => (to, U256::from(1), Bytes::new()),
            Tx::Silent(to) => (to, U256::ZERO, Bytes::new()),
        };
        let signed = reth_testing_utils::generators::sign_tx_with_key_pair(
            self.key,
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

/// A small deterministic generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

/// The random traffic of one block: none in about a fifth of the blocks,
/// else one to four transactions from the emitters (six topic0 values, three
/// topic1 values), transfers and silent calls.
fn random_traffic(rng: &mut Rng) -> Vec<Tx> {
    if rng.below(5) == 0 {
        return Vec::new();
    }
    (0..1 + rng.below(4))
        .map(|_| match rng.below(10) {
            0..=5 => Tx::Emit(
                rng.pick(&EMITTERS),
                topic(rng.below(6) as u8),
                topic(0x20 + rng.below(3) as u8),
            ),
            6 | 7 => Tx::Transfer(Address::with_last_byte(0x70 + rng.below(4) as u8)),
            _ => Tx::Silent(Address::with_last_byte(0x80 + rng.below(4) as u8)),
        })
        .collect()
}

/// The validators' test BLS secret keys of V1, by index.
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
) -> eyre::Result<(Profile1Header, ExecutionData)> {
    let leader = (view % config.validators.len() as u64) as usize;
    let coinbase = config.validators[leader].address;
    let withdrawals: Vec<Withdrawal> =
        n42_consensus::gov5_rewards_to_withdrawals(&rewards(config, coinbase))?;
    let number = parent.header.number + 1;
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
    assert!(
        output.result.receipts.iter().all(|receipt| receipt.success),
        "block {}: a transaction failed: {:?} {:?}",
        parent.header.number + 1,
        output.result.receipts,
        block.body().transactions
    );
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
    let standard = Block {
        header,
        body: BlockBody {
            transactions,
            ommers: Vec::new(),
            withdrawals: Some(Withdrawals::new(withdrawals)),
        },
    };
    let execution = ExecutionData::from_block_unchecked(standard.header.hash_slow(), &standard);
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
    n42_consensus::remember_executed_fields(built.header.hash(), own)?;
    Ok((built.header, built.payload))
}

/// The result of JSON-RPC `method` over HTTP at `addr`.
async fn post(addr: std::net::SocketAddr, method: &str, params: Value) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "POST / HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8(raw).unwrap();
    let (_, body) = raw.split_once("\r\n\r\n").unwrap();
    let mut answer: Value = serde_json::from_str(body).unwrap();
    assert!(answer.get("error").is_none(), "{method} {params}: {answer}");
    answer["result"].take()
}

fn quantity(number: u64) -> Value {
    json!(format!("{number:#x}"))
}

fn number_of(log: &Value) -> u64 {
    u64::from_str_radix(
        log["blockNumber"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x"),
        16,
    )
    .unwrap()
}

/// An address or topic filter of the differential check.
#[derive(Clone, Debug)]
struct Criteria {
    addresses: Vec<Address>,
    topic0: Option<Vec<B256>>,
    topic1: Option<Vec<B256>>,
}

impl Criteria {
    fn matches(&self, log: &Value) -> bool {
        let address: Address = serde_json::from_value(log["address"].clone()).unwrap();
        let topics: Vec<B256> = serde_json::from_value(log["topics"].clone()).unwrap();
        let topic_ok = |position: usize, wanted: &Option<Vec<B256>>| match wanted {
            None => true,
            Some(wanted) => topics
                .get(position)
                .is_some_and(|topic| wanted.contains(topic)),
        };
        (self.addresses.is_empty() || self.addresses.contains(&address))
            && topic_ok(0, &self.topic0)
            && topic_ok(1, &self.topic1)
    }

    fn json(&self) -> serde_json::Map<String, Value> {
        let mut filter = serde_json::Map::new();
        if !self.addresses.is_empty() {
            filter.insert("address".into(), json!(self.addresses));
        }
        if self.topic0.is_some() || self.topic1.is_some() {
            filter.insert("topics".into(), json!([self.topic0, self.topic1]));
        }
        filter
    }

    fn random(rng: &mut Rng) -> Self {
        let addresses_pool = [
            EMITTERS[0],
            EMITTERS[1],
            EMITTERS[2],
            EMITTERS[3],
            TRANSFER_LOGGER,
            SOLO,
            Address::with_last_byte(0x99),
        ];
        let topic0_pool = [
            topic(0),
            topic(1),
            topic(2),
            topic(3),
            topic(4),
            topic(5),
            topic(9),
        ];
        let topic1_pool = [topic(0x20), topic(0x21), topic(0x22)];
        loop {
            let addresses = pick_set(rng, &addresses_pool, 2);
            let topic0 = (rng.below(2) == 0).then(|| pick_set(rng, &topic0_pool, 2));
            let topic1 = (rng.below(4) == 0).then(|| pick_set(rng, &topic1_pool, 1));
            let topic0 = topic0.filter(|topics| !topics.is_empty());
            let topic1 = topic1.filter(|topics| !topics.is_empty());
            // Only an address or topic filter can be missed by a bloom gate.
            if !addresses.is_empty() || topic0.is_some() || topic1.is_some() {
                return Self {
                    addresses,
                    topic0,
                    topic1,
                };
            }
        }
    }
}

/// Up to `most` distinct items of `pool`.
fn pick_set<T: Copy + PartialEq>(rng: &mut Rng, pool: &[T], most: u64) -> Vec<T> {
    let mut items: Vec<T> = Vec::new();
    for _ in 0..rng.below(most + 1) {
        let item = rng.pick(pool);
        if !items.contains(&item) {
            items.push(item);
        }
    }
    items
}

/// Block numbers of the special emitters.
const BLOCKS: u64 = 300;
const SOLO_AT: u64 = 100;
const POLLED_AT: u64 = 200;
const SUBSCRIBED_PAIR_AT: u64 = 150;
const SUBSCRIBED_TIP_AT: u64 = 160;
const COMMITTED_AT: u64 = 170;
const COMMITTED_TIP_AT: u64 = 180;
const REORGED_AT: u64 = 250;
const ABANDONED_AT: u64 = 220;
/// Blocks 1..=PERSISTED are written to the database; the rest stay in memory.
const PERSISTED: u64 = 270;

fn special_traffic(number: u64) -> Option<Vec<Tx>> {
    let emit = |emitter| Tx::Emit(emitter, topic(7), topic(0x27));
    Some(match number {
        n if n == SOLO_AT - 1 => vec![
            emit(BEFORE_SOLO),
            Tx::Emit(EMITTERS[0], topic(8), topic(0x28)),
        ],
        SOLO_AT => vec![emit(SOLO), Tx::Transfer(Address::with_last_byte(0x71))],
        n if n == SOLO_AT + 1 => Vec::new(),
        SUBSCRIBED_PAIR_AT => vec![emit(SUBSCRIBED_PAIR)],
        SUBSCRIBED_TIP_AT => vec![emit(SUBSCRIBED_TIP)],
        COMMITTED_AT => vec![emit(COMMITTED)],
        COMMITTED_TIP_AT => vec![emit(COMMITTED_TIP)],
        POLLED_AT => vec![emit(POLLED)],
        REORGED_AT => vec![emit(REORGED)],
        ABANDONED_AT => vec![emit(ABANDONED)],
        BLOCKS => vec![emit(AT_HEAD)],
        _ => return None,
    })
}

/// Profile 1: `eth_getLogs` (ranges and `blockHash`), `eth_newFilter` with
/// `eth_getFilterChanges`/`eth_getFilterLogs`, reth's `logs` subscription and
/// n42's committed-head `logs` subscription find every block's logs under
/// address and topic filters; a differential check over the whole chain
/// compares filtered `eth_getLogs` with a scan of the receipts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn profile1_log_filters_gate_block_n_by_header_n_plus_one() -> eyre::Result<()> {
    use reth_rpc_eth_api::{EthFilterApiServer, EthPubSubApiServer};

    let (spec, config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis()).expect("Profile-1 genesis");
    let spec = Arc::new(spec);
    let genesis_hash = genesis_header.hash();
    assert_eq!(spec.genesis_hash(), genesis_hash);
    // The Profile-1 switch is on here and off on any other chain.
    assert!(n42_node::native_rpc::deferred_logs_bloom(&spec.genesis));
    assert!(!n42_node::native_rpc::deferred_logs_bloom(
        &alloy_genesis::Genesis::default()
    ));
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
    let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
    let genesis_root = B256::from(tree.root());
    assert_eq!(genesis_header.header.state_root, genesis_root);
    let directory = tempfile::tempdir()?;
    let store = Arc::new(Gov5QmdbStateRootStore::persistent(
        genesis_hash,
        genesis_root,
        tree.snapshot(),
        // Every block of the test chain is replayable from genesis.
        BLOCKS as usize + 10,
        directory.path().join("state.bin"),
    )?);
    let evm = N42EvmConfig::new(spec.clone());
    let genesis_sealed: SealedHeader<Header> = spec.sealed_genesis_header();

    // reth's `eth` modules over the provider, as the node builds them
    // (`N42EthApiBuilder`), and the same without the switch.
    let eth_module = |deferred: bool| -> eyre::Result<jsonrpsee::RpcModule<()>> {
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
        .deferred_logs_bloom(deferred)
        .build();
        let filter =
            reth_rpc::EthFilter::new(eth.clone(), Default::default(), reth_tasks::Runtime::test());
        let pubsub = reth_rpc::EthPubSub::new(eth.clone(), reth_tasks::Runtime::test());
        let mut module = jsonrpsee::RpcModule::new(());
        module.merge(reth_rpc_eth_api::EthApiServer::into_rpc(eth))?;
        module.merge(EthFilterApiServer::into_rpc(filter))?;
        module.merge(EthPubSubApiServer::into_rpc(pubsub))?;
        Ok(module)
    };
    let module = eth_module(n42_node::native_rpc::deferred_logs_bloom(&spec.genesis))?;
    let ungated = eth_module(false)?;

    // n42's committed-head `logs` subscription over the same methods.
    let head = n42_consensus_service::committed_head::CommittedHeadHandle::default();
    let tip = n42_node::committed_rpc::CommittedTip::new(Some(head.clone()));
    tip.set_chain(Arc::new(n42_node::committed_rpc::ProviderChain(
        provider.clone(),
    )));
    let committed_module = tip.pubsub_module(module.clone().into());
    // And the node's committed-head middleware over HTTP: `latest`,
    // `eth_getLogs` and the log filters it keeps.
    let server = jsonrpsee::server::Server::builder()
        .set_rpc_middleware(jsonrpsee::core::middleware::RpcServiceBuilder::new().layer(
            n42_node::committed_rpc::CommittedLatestLayer::new(tip.clone()),
        ))
        .build("127.0.0.1:0")
        .await?;
    let addr = server.local_addr()?;
    let _server = server.start(module.clone());

    let runtime = tokio::runtime::Handle::current();
    let http = |method: &'static str, params: Value| runtime.block_on(post(addr, method, params));
    let call = |module: &jsonrpsee::RpcModule<()>, method: &'static str, params: Value| -> Value {
        let mut array = jsonrpsee::core::params::ArrayParams::new();
        for param in params.as_array().expect("params").clone() {
            array.insert(param).expect("a JSON parameter");
        }
        runtime
            .block_on(module.call::<_, Value>(method, array))
            .unwrap_or_else(|e| panic!("{method} {params}: {e}"))
    };
    let logs = |module: &jsonrpsee::RpcModule<()>, filter: Value| -> Vec<Value> {
        call(module, "eth_getLogs", json!([filter]))
            .as_array()
            .expect("logs")
            .clone()
    };
    let range = |address: Address, from: u64, to: u64| json!({ "address": address, "fromBlock": quantity(from), "toBlock": quantity(to) });
    let numbers = |logs: Vec<Value>| logs.iter().map(number_of).collect::<Vec<_>>();
    let next_item = |subscription: &mut jsonrpsee::core::server::Subscription| -> Option<Value> {
        runtime
            .block_on(tokio::time::timeout(
                Duration::from_millis(500),
                subscription.next::<Value>(),
            ))
            .ok()
            .flatten()
            .map(|item| item.unwrap().0)
    };

    let mut reth_subscription = module
        .subscribe_unbounded(
            "eth_subscribe",
            vec![
                json!("logs"),
                json!({ "address": [SUBSCRIBED_PAIR, SUBSCRIBED_TIP] }),
            ],
        )
        .await?;
    // The same subscription without the switch misses the block whose child
    // is in the same update.
    let mut ungated_subscription = ungated
        .subscribe_unbounded(
            "eth_subscribe",
            vec![
                json!("logs"),
                json!({ "address": [SUBSCRIBED_PAIR, SUBSCRIBED_TIP] }),
            ],
        )
        .await?;

    let mut checks = 0usize;
    let hashes = tokio::task::block_in_place(|| -> eyre::Result<Vec<B256>> {
        let tree_config = TreeConfig::default();
        let mut state = EngineApiTreeState::new(
            10,
            10,
            tree_config.invalid_header_hit_eviction_threshold(),
            genesis_sealed.num_hash(),
            reth_engine_tree::engine::EngineApiKind::Ethereum,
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

        let mut signer = Signer {
            key: sender(),
            chain_id: spec.chain.id(),
            nonce: 0,
        };
        let mut rng = Rng(0x5eed_b100);
        let mut parent = genesis_header.clone();
        let mut executed: Vec<ExecutedBlock<n42_tx_types::N42Primitives>> = Vec::new();
        let mut hashes = vec![genesis_hash];
        let mut polled_filter = None;
        let mut committed_subscription = None;
        let mut committed_watch = None;
        let mut raw_subscription: Option<jsonrpsee::core::server::Subscription> = None;
        let mut abandoned_filter: Option<Value> = None;

        // Validates the block, makes it canonical and returns it.
        let mut import = |tree: &mut n42_twig_core::qmdb_compat::QmdbCompatTree,
                          parent: &Profile1Header,
                          view: u64,
                          transactions: Vec<N42TxEnvelope>|
         -> eyre::Result<(
            Profile1Header,
            ExecutedBlock<n42_tx_types::N42Primitives>,
        )> {
            let (header, payload) = produce(
                &spec,
                &config,
                &evm,
                tree,
                provider.state_by_block_hash(parent.hash())?,
                parent,
                view,
                transactions,
                &keys,
            )?;
            let checked = engine
                .validate_block_with_state::<N42EngineTypes>(
                    BlockOrPayload::Payload(payload),
                    TreeCtx::new(&mut state, &canonical),
                )
                .map_err(|e| eyre::eyre!("block {view} refused by the engine: {e:?}"))?;
            assert_eq!(
                checked.executed_block.recovered_block().hash(),
                header.hash()
            );
            overlay.insert_block(checked.executed_block.clone());
            Ok((header, checked.executed_block))
        };
        let make_canonical = |block: &ExecutedBlock<n42_tx_types::N42Primitives>| {
            canonical.update_chain(NewCanonicalChain::Commit {
                new: vec![block.clone()],
            });
            canonical.set_canonical_head(block.recovered_block().clone_sealed_header());
        };

        for number in 1..=BLOCKS {
            let traffic = special_traffic(number).unwrap_or_else(|| random_traffic(&mut rng));
            let nonce_before = signer.nonce;
            let transactions = traffic.into_iter().map(|tx| signer.sign(tx)).collect();
            if number == ABANDONED_AT {
                // Block N (a log of ABANDONED) becomes reth's canonical head
                // while the committed head is N-1, as a leader's build on a
                // certified block or a follower's import does; then a
                // sibling (a log of COMMITTED_LATER) replaces it and is the
                // block that commits.
                let mut sibling_tree = tree.clone();
                let mut sibling_signer = Signer {
                    key: signer.key,
                    chain_id: signer.chain_id,
                    nonce: nonce_before,
                };
                let sibling_tx =
                    vec![sibling_signer.sign(Tx::Emit(COMMITTED_LATER, topic(7), topic(0x27)))];
                let (_, abandoned) = import(&mut tree, &parent, number, transactions)?;
                make_canonical(&abandoned);
                canonical.notify_canon_state(
                    NewCanonicalChain::Commit {
                        new: vec![abandoned.clone()],
                    }
                    .to_chain_notification(),
                );
                // reth's own stream delivers the uncommitted block's log.
                let raw = next_item(raw_subscription.as_mut().unwrap())
                    .expect("reth streams the canonical block");
                assert_eq!(
                    (number_of(&raw), raw["removed"].clone()),
                    (number, json!(false))
                );
                // The committed paths deliver nothing for it.
                let watch = committed_watch.as_mut().unwrap();
                assert_eq!(next_item(watch), None, "an uncommitted block's log");
                let filter = abandoned_filter.clone().unwrap();
                assert_eq!(
                    http("eth_getFilterChanges", json!([filter.clone()])),
                    json!([])
                );
                assert_eq!(http("eth_blockNumber", json!([])), quantity(number - 1));
                assert_eq!(
                    http(
                        "eth_getLogs",
                        json!([{ "address": [ABANDONED, COMMITTED_LATER] }])
                    ),
                    json!([])
                );

                let (sibling, replacement) =
                    import(&mut sibling_tree, &parent, number, sibling_tx)?;
                let reorg = || NewCanonicalChain::Reorg {
                    new: vec![replacement.clone()],
                    old: vec![abandoned.clone()],
                };
                canonical.update_chain(reorg());
                canonical.set_canonical_head(replacement.recovered_block().clone_sealed_header());
                canonical.notify_canon_state(reorg().to_chain_notification());
                // reth's own stream: removed:true for the abandoned log,
                // then the sibling's log.
                let reverted =
                    next_item(raw_subscription.as_mut().unwrap()).expect("the reverted log");
                assert_eq!(reverted["removed"], json!(true));
                assert_eq!(reverted["address"], json!(ABANDONED));
                let replaced =
                    next_item(raw_subscription.as_mut().unwrap()).expect("the sibling's log");
                assert_eq!(replaced["address"], json!(COMMITTED_LATER));
                // The committed paths: still nothing, and never removed:true.
                let watch = committed_watch.as_mut().unwrap();
                assert_eq!(next_item(watch), None, "a reorg of an uncommitted block");
                assert_eq!(
                    http("eth_getFilterChanges", json!([filter.clone()])),
                    json!([])
                );

                // The sibling commits: its log, once, not removed.
                head.publish(n42_consensus_service::committed_head::CommittedHead {
                    hash: sibling.hash(),
                    view: number,
                });
                let watch = committed_watch.as_mut().unwrap();
                let item = next_item(watch).expect("the committed sibling's log");
                assert_eq!(item["address"], json!(COMMITTED_LATER));
                assert_eq!(item["blockHash"], json!(sibling.hash()));
                assert_eq!(item["removed"], json!(false));
                assert_eq!(next_item(watch), None, "each log once");
                let changes = http("eth_getFilterChanges", json!([filter.clone()]));
                assert_eq!(changes.as_array().unwrap().len(), 1);
                assert_eq!(changes[0]["address"], json!(COMMITTED_LATER));
                assert_eq!(changes[0]["removed"], json!(false));
                assert_eq!(http("eth_getFilterChanges", json!([filter])), json!([]));
                let latest = http(
                    "eth_getLogs",
                    json!([{ "address": [ABANDONED, COMMITTED_LATER] }]),
                );
                assert_eq!(latest.as_array().unwrap().len(), 1);
                assert_eq!(latest[0]["address"], json!(COMMITTED_LATER));
                assert_eq!(
                    numbers(logs(&module, range(ABANDONED, 0, number))),
                    Vec::<u64>::new()
                );
                checks += 14;
                tree = sibling_tree;
                signer.nonce = sibling_signer.nonce;
                hashes.push(sibling.hash());
                executed.push(replacement);
                parent = sibling;
                continue;
            }
            if number == REORGED_AT + 1 {
                // A sibling of block N+1 on block N, built from the same
                // state with other transactions.
                let mut sibling_tree = tree.clone();
                let mut sibling_signer = Signer {
                    key: signer.key,
                    chain_id: signer.chain_id,
                    nonce: nonce_before,
                };
                let sibling_tx =
                    vec![sibling_signer.sign(Tx::Emit(SIBLING, topic(5), topic(0x25)))];
                let (_, first) = import(&mut tree, &parent, number, transactions)?;
                make_canonical(&first);
                // N+1 is canonical, not persisted (the uncommitted LockedQC
                // block of a leader): N's log is found.
                assert_eq!(
                    numbers(logs(&module, range(REORGED, REORGED_AT, REORGED_AT))),
                    [REORGED_AT]
                );
                let (sibling, second) = import(&mut sibling_tree, &parent, number, sibling_tx)?;
                // The sibling replaces N+1.
                canonical.update_chain(NewCanonicalChain::Reorg {
                    new: vec![second.clone()],
                    old: vec![first],
                });
                canonical.set_canonical_head(second.recovered_block().clone_sealed_header());
                assert_eq!(
                    numbers(logs(&module, range(REORGED, REORGED_AT, REORGED_AT))),
                    [REORGED_AT]
                );
                assert_eq!(
                    numbers(logs(&module, range(REORGED, REORGED_AT, REORGED_AT + 1))),
                    [REORGED_AT]
                );
                assert_eq!(
                    numbers(logs(&module, range(SIBLING, REORGED_AT, REORGED_AT + 1))),
                    [REORGED_AT + 1]
                );
                // Block N+1 is the sibling's: the reorged-out block's logs are gone.
                let replaced = logs(
                    &module,
                    json!({ "fromBlock": quantity(REORGED_AT + 1), "toBlock": quantity(REORGED_AT + 1) }),
                );
                assert_eq!(replaced.len(), 1);
                assert_eq!(replaced[0]["address"], json!(SIBLING));
                checks += 4;
                tree = sibling_tree;
                signer.nonce = sibling_signer.nonce;
                hashes.push(sibling.hash());
                executed.push(second);
                parent = sibling;
                continue;
            }
            let (header, block) = import(&mut tree, &parent, number, transactions)?;
            hashes.push(header.hash());
            executed.push(block.clone());
            parent = header;

            // reth's `logs` subscription: block SUBSCRIBED_PAIR_AT is
            // announced with its child, the others alone.
            make_canonical(&block);
            if number != SUBSCRIBED_PAIR_AT {
                let announced = if number == SUBSCRIBED_PAIR_AT + 1 {
                    executed[executed.len() - 2..].to_vec()
                } else {
                    vec![block.clone()]
                };
                canonical.notify_canon_state(
                    NewCanonicalChain::Commit { new: announced }.to_chain_notification(),
                );
            }

            match number {
                n if n == POLLED_AT - 1 => {
                    let id = call(&module, "eth_newFilter", json!([{ "address": POLLED }]));
                    assert!(
                        call(&module, "eth_getFilterChanges", json!([id]))
                            .as_array()
                            .unwrap()
                            .is_empty()
                    );
                    polled_filter = Some(id);
                }
                n if n == ABANDONED_AT - 1 => {
                    // The committed head is N-1 when block N arrives.
                    head.publish(n42_consensus_service::committed_head::CommittedHead {
                        hash: hashes[number as usize],
                        view: number,
                    });
                    let addresses = json!({ "address": [ABANDONED, COMMITTED_LATER] });
                    committed_watch =
                        Some(runtime.block_on(committed_module.subscribe_unbounded(
                            "eth_subscribe",
                            vec![json!("logs"), addresses.clone()],
                        ))?);
                    raw_subscription = Some(runtime.block_on(module.subscribe_unbounded(
                        "eth_subscribe",
                        vec![json!("logs"), addresses.clone()],
                    ))?);
                    abandoned_filter = Some(http("eth_newFilter", json!([addresses])));
                    assert_eq!(http("eth_blockNumber", json!([])), quantity(number));
                }
                n if n == COMMITTED_AT - 1 => {
                    // The committed-head subscription starts here.
                    head.publish(n42_consensus_service::committed_head::CommittedHead {
                        hash: hashes[number as usize],
                        view: number,
                    });
                    committed_subscription =
                        Some(runtime.block_on(committed_module.subscribe_unbounded(
                            "eth_subscribe",
                            vec![
                                json!("logs"),
                                json!({ "address": [COMMITTED, COMMITTED_TIP] }),
                            ],
                        ))?);
                }
                POLLED_AT => {
                    // The head has no child: its receipts are read.
                    let id = polled_filter.clone().unwrap();
                    assert_eq!(
                        numbers(
                            call(&module, "eth_getFilterChanges", json!([id]))
                                .as_array()
                                .unwrap()
                                .clone()
                        ),
                        [POLLED_AT]
                    );
                    checks += 1;
                }
                n if n == POLLED_AT + 1 => {
                    let id = polled_filter.clone().unwrap();
                    assert!(
                        call(&module, "eth_getFilterChanges", json!([id]))
                            .as_array()
                            .unwrap()
                            .is_empty()
                    );
                    // A filter installed before the block and polled once
                    // its child is there: gated by the child's bloom.
                    let late = call(
                        &module,
                        "eth_newFilter",
                        json!([{ "address": POLLED, "topics": [topic(7)], "fromBlock": quantity(POLLED_AT - 1) }]),
                    );
                    assert_eq!(
                        numbers(
                            call(&module, "eth_getFilterLogs", json!([late.clone()]))
                                .as_array()
                                .unwrap()
                                .clone()
                        ),
                        [POLLED_AT]
                    );
                    assert_eq!(
                        numbers(
                            call(&module, "eth_getFilterChanges", json!([late]))
                                .as_array()
                                .unwrap()
                                .clone()
                        ),
                        [POLLED_AT]
                    );
                    checks += 3;
                }
                SUBSCRIBED_PAIR_AT | SUBSCRIBED_TIP_AT => {}
                n if n == SUBSCRIBED_PAIR_AT + 1 => {
                    let item = next_item(&mut reth_subscription).expect("the pair's log");
                    assert_eq!(number_of(&item), SUBSCRIBED_PAIR_AT);
                    assert_eq!(
                        item["blockHash"],
                        json!(hashes[SUBSCRIBED_PAIR_AT as usize])
                    );
                    assert_eq!(
                        next_item(&mut ungated_subscription),
                        None,
                        "reth's own gate misses it"
                    );
                    checks += 2;
                }
                n if n == SUBSCRIBED_TIP_AT + 1 => {
                    let item = next_item(&mut reth_subscription).expect("the tip's log");
                    assert_eq!(number_of(&item), SUBSCRIBED_TIP_AT);
                    assert_eq!(
                        next_item(&mut ungated_subscription),
                        None,
                        "reth's own gate misses it"
                    );
                    assert_eq!(next_item(&mut reth_subscription), None, "each log once");
                    checks += 3;
                }
                n if n == COMMITTED_AT + 1 || n == COMMITTED_TIP_AT => {
                    // The committed head is N while reth's canonical head is
                    // N+1 (uncommitted) or N itself.
                    let committed = if n == COMMITTED_AT + 1 {
                        COMMITTED_AT
                    } else {
                        COMMITTED_TIP_AT
                    };
                    head.publish(n42_consensus_service::committed_head::CommittedHead {
                        hash: hashes[committed as usize],
                        view: committed,
                    });
                    let subscription = committed_subscription.as_mut().unwrap();
                    let item = next_item(subscription).expect("the committed block's log");
                    assert_eq!(number_of(&item), committed);
                    assert_eq!(item["blockHash"], json!(hashes[committed as usize]));
                    assert_eq!(next_item(subscription), None, "each log once");
                    checks += 2;
                }
                _ => {}
            }
        }
        // Nothing else reached the subscriptions.
        assert_eq!(next_item(&mut reth_subscription), None);

        // Persistence writes blocks 1..=PERSISTED; the rest stay in memory.
        let writer = factory.provider_rw()?;
        writer.save_blocks(&SaveBlocksInput::new(
            executed[..PERSISTED as usize].to_vec(),
            0,
            0,
            PERSISTED,
            PERSISTED,
        ))?;
        writer.commit()?;
        canonical.remove_persisted_blocks(
            executed[PERSISTED as usize - 1]
                .recovered_block()
                .num_hash(),
        );
        assert!(canonical.state_by_number(PERSISTED).is_none());
        assert!(canonical.state_by_number(PERSISTED + 1).is_some());
        Ok(hashes)
    })?;
    let head_number = BLOCKS;
    assert_eq!(hashes.len() as u64, head_number + 1);

    tokio::task::block_in_place(|| {
        // Every block's logs by a scan of its receipts, and the shift of the
        // stored blooms: header N+1 carries block N's.
        let mut receipt_logs: Vec<Vec<Value>> = Vec::new();
        let mut blocks_with_logs = 0;
        for number in 0..=head_number {
            let receipts = call(&module, "eth_getBlockReceipts", json!([quantity(number)]));
            let mut own = Bloom::ZERO;
            let mut block_logs = Vec::new();
            for receipt in receipts.as_array().unwrap() {
                own |= serde_json::from_value::<Bloom>(receipt["logsBloom"].clone()).unwrap();
                block_logs.extend(receipt["logs"].as_array().unwrap().iter().cloned());
            }
            if number < head_number {
                let child = call(
                    &module,
                    "eth_getBlockByNumber",
                    json!([quantity(number + 1), false]),
                );
                assert_eq!(
                    serde_json::from_value::<Bloom>(child["logsBloom"].clone()).unwrap(),
                    own,
                    "block {number}"
                );
            }
            blocks_with_logs += usize::from(!block_logs.is_empty());
            receipt_logs.push(block_logs);
        }
        let empty = receipt_logs.iter().filter(|logs| logs.is_empty()).count();
        assert!(
            empty > 30 && blocks_with_logs > 150,
            "{empty} blocks without logs"
        );
        let emitters: BTreeSet<String> = receipt_logs
            .iter()
            .flatten()
            .map(|log| log["address"].to_string())
            .collect();
        assert!(emitters.len() >= 10, "{emitters:?}");

        // The named shapes, for an address and a topic0 filter of block K
        // (SOLO_AT), whose neighbours carry neither.
        let k = SOLO_AT;
        let solo_topic = |from: u64, to: u64| json!({ "address": [SOLO, EMITTERS[0]], "topics": [[topic(7)]], "fromBlock": quantity(from), "toBlock": quantity(to) });
        for (from, to, expected) in [
            (k, k, vec![k]),
            (k + 1, k + 1, vec![]),
            (k - 1, k + 1, vec![k]),
        ] {
            assert_eq!(
                numbers(logs(&module, range(SOLO, from, to))),
                expected,
                "address [{from},{to}]"
            );
            assert_eq!(
                numbers(logs(&module, solo_topic(from, to))),
                expected,
                "topic0 [{from},{to}]"
            );
            checks += 2;
        }
        let at_k = json!({ "address": SOLO, "blockHash": hashes[k as usize] });
        assert_eq!(numbers(logs(&module, at_k)), [k]);
        let topic_at_k = json!({ "topics": [topic(7)], "blockHash": hashes[k as usize] });
        assert_eq!(logs(&module, topic_at_k)[0]["address"], json!(SOLO));
        // An EIP-7708 transfer log of block K.
        assert!(
            logs(
                &module,
                json!({ "address": TRANSFER_LOGGER, "blockHash": hashes[k as usize] })
            )
            .len()
                == 1
        );
        // A log only in K-1 is not reported for K, nor block K-1's other log.
        assert!(logs(&module, range(BEFORE_SOLO, k, k)).is_empty());
        assert!(
            logs(
                &module,
                json!({ "address": BEFORE_SOLO, "blockHash": hashes[k as usize] })
            )
            .is_empty()
        );
        assert_eq!(
            numbers(logs(&module, range(BEFORE_SOLO, k - 1, k))),
            [k - 1]
        );
        assert!(
            logs(
                &module,
                json!({ "topics": [topic(8)], "blockHash": hashes[k as usize] })
            )
            .is_empty()
        );
        // K = head: no header N+1.
        assert_eq!(
            numbers(logs(&module, range(AT_HEAD, head_number, head_number))),
            [head_number]
        );
        assert_eq!(
            numbers(logs(
                &module,
                json!({ "address": AT_HEAD, "blockHash": hashes[head_number as usize] })
            )),
            [head_number]
        );
        assert_eq!(
            numbers(logs(
                &module,
                json!({ "address": AT_HEAD, "fromBlock": quantity(head_number - 3) })
            )),
            [head_number]
        );
        // Across the database / memory boundary.
        assert_eq!(
            numbers(logs(&module, range(REORGED, PERSISTED - 30, PERSISTED + 5))),
            [REORGED_AT]
        );
        checks += 10;
        // Without the switch the same queries miss block K's log.
        assert!(logs(&ungated, range(SOLO, k, k)).is_empty());
        assert!(
            logs(
                &ungated,
                json!({ "address": SOLO, "blockHash": hashes[k as usize] })
            )
            .is_empty()
        );

        // DIFFERENTIAL: random address/topic filters over random ranges and
        // block hashes equal a scan of the receipts without a bloom.
        let mut rng = Rng(0xd1ff);
        let (mut queries, mut found, mut missed_ungated) = (0usize, 0usize, 0usize);
        for round in 0..800 {
            let criteria = Criteria::random(&mut rng);
            let mut filter = criteria.json();
            let (from, to) = match round % 8 {
                0 => {
                    let number = rng.below(head_number + 1);
                    filter.insert("blockHash".into(), json!(hashes[number as usize]));
                    (number, number)
                }
                1 => (0, head_number),
                2 => {
                    let number = rng.below(head_number + 1);
                    (number, number)
                }
                3 => {
                    let from = head_number - rng.below(6);
                    (from, head_number)
                }
                _ => {
                    let from = rng.below(head_number + 1);
                    (from, (from + rng.below(40)).min(head_number))
                }
            };
            if !filter.contains_key("blockHash") {
                filter.insert("fromBlock".into(), quantity(from));
                filter.insert("toBlock".into(), quantity(to));
            }
            let expected: Vec<Value> = (from..=to)
                .flat_map(|number| receipt_logs[number as usize].iter())
                .filter(|log| criteria.matches(log))
                .cloned()
                .collect();
            let got = logs(&module, Value::Object(filter.clone()));
            assert_eq!(got, expected, "filter {}", Value::Object(filter.clone()));
            queries += 1;
            found += expected.len();
            if logs(&ungated, Value::Object(filter)) != expected {
                missed_ungated += 1;
            }
        }
        assert!(found > 1000, "the filters found {found} logs");
        assert!(
            missed_ungated > 100,
            "reth's own gate missed {missed_ungated} queries"
        );
        eprintln!(
            "differential: {queries} filtered queries over {} blocks ({blocks_with_logs} with logs, {} logs), \
             {found} logs expected and found; reth's own gate gets {missed_ungated} wrong; {checks} named checks",
            head_number + 1,
            receipt_logs.iter().map(Vec::len).sum::<usize>(),
        );
    });
    Ok(())
}
