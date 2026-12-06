//! Profile 1: the JSON-RPC `pending` block is empty
//! (`--rpc.pending-block empty`, forced by n42-node on a Profile-1 chain),
//! so `pending` state reads answer the latest state while the pool holds a
//! transaction.
//!
//! Real: reth's `eth_` JSON-RPC module (`EthApiServer`) over N42's RPC
//! types, N42's EVM config, a reth database initialised with gov5's
//! standard genesis as a Profile-1 chain (`BlockchainProvider`), and a reth
//! pool with reth's Ethereum validator holding one transfer. The pending
//! block reth builds is the real one, in either mode.
//!
//! The same requests with reth's default `full` pending block are the
//! control: there the pooled transfer is executed into the `pending` block,
//! and the account reads (`eth_getBalance`, ...) at `pending` show it,
//! which shows the transfer is in the pool and that the `empty` answers are
//! not equal by accident. reth 2.11 runs `eth_call` and `eth_estimateGas`
//! at a locally built `pending` on the latest state with the next block's
//! environment (`evm_env_at` answers the latest block hash as the state),
//! so those two equal `latest` in either mode; they are checked anyway.

use alloy_consensus::TxEip1559;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use jsonrpsee::{Methods, rpc_params};
use n42_chainspec::profile1::{genesis_declares_profile, profile1_chain_spec};
use n42_execution::N42EvmConfig;
use n42_node::{
    N42Node,
    native_pool::N42PooledTransaction,
    native_rpc::{N42RpcTypes, n42_receipt_converter},
};
use n42_tx_types::N42TxEnvelope;
use reth_chainspec::ChainSpec;
use reth_ethereum_primitives::Transaction;
use reth_network_api::noop::NoopNetwork;
use reth_primitives_traits::{SignedTransaction, TxTy};
use reth_provider::{
    providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
};
use reth_rpc::EthApi;
use reth_rpc_convert::{RpcConverter, RpcTxReq};
use reth_rpc_eth_api::{
    EthApiServer, FullEthApiServer, RpcBlock, RpcHeader, RpcReceipt, RpcTransaction,
};
use reth_rpc_eth_types::builder::config::PendingBlockKind;
use reth_testing_utils::generators::sign_tx_with_key_pair;
use reth_transaction_pool::{
    CoinbaseTipOrdering, Pool, PoolConfig, PoolTransaction, TransactionOrigin, TransactionPool,
    TransactionValidationTaskExecutor, blobstore::InMemoryBlobStore,
};
use secp256k1::{Keypair, SecretKey};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};

const RECIPIENT: Address = Address::repeat_byte(0x77);
/// Genesis contract that returns the sender's balance:
/// `PUSH20 sender BALANCE PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN`.
const PROBE: Address = Address::repeat_byte(0x99);
const VALUE: u64 = 1_000_000_000_000_000;

fn key() -> (Keypair, Address) {
    let secret = keccak256(b"p1-pending-block-sender");
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address)
}

fn probe_code(sender: Address) -> Bytes {
    let mut code = vec![0x73];
    code.extend_from_slice(sender.as_slice());
    code.extend_from_slice(&[0x31, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
    code.into()
}

/// gov5's standard genesis with the sender funded, the recipient holding
/// one wei (so the transfer creates no account) and the probe deployed;
/// a Profile-1 chain when `profile1`, else the same genesis as a plain
/// (native) chain.
fn spec(profile1: bool) -> Arc<ChainSpec> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    let sender = key().1;
    genesis["alloc"][sender.to_string()] = json!({ "balance": "0x56bc75e2d63100000" });
    genesis["alloc"][RECIPIENT.to_string()] = json!({ "balance": "0x1" });
    genesis["alloc"][PROBE.to_string()] = json!({ "balance": "0x0", "code": probe_code(sender) });
    let spec = if profile1 {
        let (spec, _, _) = profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
        spec
    } else {
        genesis["config"]
            .as_object_mut()
            .expect("config")
            .remove("n42Profile");
        let genesis: alloy_genesis::Genesis = serde_json::from_value(genesis).expect("genesis");
        ChainSpec::from(genesis)
    };
    assert_eq!(genesis_declares_profile(&spec.genesis), profile1);
    Arc::new(spec)
}

fn transfer(spec: &ChainSpec) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key().0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce: 0,
            gas_limit: 21_000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: TxKind::Call(RECIPIENT),
            value: U256::from(VALUE),
            access_list: Default::default(),
            input: Bytes::new(),
        }),
    )
    .into()
}

/// reth's `eth_` JSON-RPC methods of `api`.
fn eth_methods<A: FullEthApiServer>(api: A) -> Methods {
    EthApiServer::<
        RpcTxReq<A::NetworkTypes>,
        RpcTransaction<A::NetworkTypes>,
        RpcBlock<A::NetworkTypes>,
        RpcReceipt<A::NetworkTypes>,
        RpcHeader<A::NetworkTypes>,
        TxTy<A::Primitives>,
    >::into_rpc(api)
    .into()
}

/// The `eth_` methods of a node on `spec` with pending block `kind`, its
/// pool holding one transfer from the sender (not yet in any block).
async fn node(spec: Arc<ChainSpec>, kind: PendingBlockKind) -> eyre::Result<Methods> {
    let factory = create_test_provider_factory_with_node_types::<N42Node>(spec.clone());
    reth_db_common::init::init_genesis(&factory)?;
    let provider = BlockchainProvider::new(factory)?;
    let evm_config = N42EvmConfig::new(spec.clone());

    let validator =
        TransactionValidationTaskExecutor::eth_builder(provider.clone(), evm_config.clone())
            .no_eip4844()
            .build::<N42PooledTransaction, _>(InMemoryBlobStore::default());
    let pool = Pool::new(
        validator,
        CoinbaseTipOrdering::default(),
        InMemoryBlobStore::default(),
        PoolConfig::default(),
    );
    let tx = transfer(&spec);
    let pooled = N42PooledTransaction::try_from_consensus(
        SignedTransaction::try_into_recovered(tx).expect("recover"),
    )
    .expect("pooled");
    pool.add_transaction(TransactionOrigin::External, pooled)
        .await
        .expect("the transfer is admitted");
    assert_eq!(pool.pending_transactions().len(), 1);

    let converter: RpcConverter<N42RpcTypes, N42EvmConfig, _> =
        RpcConverter::new(n42_receipt_converter(spec));
    let api = EthApi::builder(provider, pool, NoopNetwork::default(), evm_config)
        .pending_block_kind(kind)
        .map_converter(|_| converter)
        .build();
    Ok(eth_methods(api))
}

/// The state reads under test, at `tag`.
async fn reads(methods: &Methods, tag: &str) -> Vec<Value> {
    let sender = key().1;
    let call = json!({ "from": RECIPIENT, "to": PROBE });
    let mut answers = Vec::new();
    for (method, params) in [
        ("eth_getBalance", rpc_params![sender, tag]),
        ("eth_getBalance", rpc_params![RECIPIENT, tag]),
        ("eth_call", rpc_params![call.clone(), tag]),
        ("eth_getCode", rpc_params![PROBE, tag]),
        ("eth_getStorageAt", rpc_params![PROBE, B256::ZERO, tag]),
        ("eth_estimateGas", rpc_params![call.clone(), tag]),
    ] {
        let answer: Value = methods
            .call(method, params)
            .await
            .unwrap_or_else(|error| panic!("{method} at {tag}: {error}"));
        answers.push(answer);
    }
    answers
}

fn balance(answer: &Value) -> U256 {
    serde_json::from_value(answer.clone()).expect("a quantity")
}

/// The hashes of the transactions in the `pending` block.
async fn pending_block_transactions(methods: &Methods) -> Value {
    let block: Value = methods
        .call("eth_getBlockByNumber", rpc_params!["pending", false])
        .await
        .expect("eth_getBlockByNumber pending");
    block["transactions"].clone()
}

/// The `full` control: the pooled transfer is in the `pending` block and
/// in the `pending` balances; the calls run on the latest state.
async fn assert_pool_built_pending(full: &Methods, latest: &[Value]) {
    assert_eq!(
        pending_block_transactions(full)
            .await
            .as_array()
            .map(Vec::len),
        Some(1),
        "the transfer is in the pending block"
    );
    let pending = reads(full, "pending").await;
    assert!(balance(&pending[0]) < balance(&latest[0]), "sender paid");
    assert_eq!(
        balance(&pending[1]),
        U256::from(1 + VALUE),
        "recipient paid"
    );
    assert_eq!(pending[2..], latest[2..], "calls, code and storage");
}

/// Profile 1: with the empty pending block every `pending` read equals
/// `latest` although the pool holds a transfer, and the `pending` block has
/// no transactions; with reth's `full` (the control) the transfer shows in
/// `pending`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile1_pending_reads_answer_the_latest_state() -> eyre::Result<()> {
    let spec = spec(true);
    let empty = node(spec.clone(), PendingBlockKind::Empty).await?;
    let latest = reads(&empty, "latest").await;
    assert_eq!(balance(&latest[1]), U256::from(1));
    assert_eq!(reads(&empty, "pending").await, latest);
    assert_eq!(pending_block_transactions(&empty).await, json!([]));

    let full = node(spec, PendingBlockKind::Full).await?;
    assert_eq!(reads(&full, "latest").await, latest);
    assert_pool_built_pending(&full, &latest).await;
    Ok(())
}

/// A native chain keeps reth's default `full` pending block (n42-node
/// changes nothing there): the pooled transfer shows in `pending`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_pending_reads_keep_the_pool_built_block() -> eyre::Result<()> {
    let full = node(spec(false), PendingBlockKind::Full).await?;
    let latest = reads(&full, "latest").await;
    assert_eq!(balance(&latest[1]), U256::from(1));
    assert_pool_built_pending(&full, &latest).await;
    Ok(())
}
