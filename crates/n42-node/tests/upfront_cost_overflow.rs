//! A transaction whose up-front cost overflows 256 bits
//! (`n42_execution::upfront_cost`): the leader's builder leaves it out, the
//! import executor refuses a block carrying it, and the pool does not admit it.
//!
//! The transaction is n42-rs's vector `refuse_balance_value_overflow`
//! (`crates/n42/engine-types/testdata/p1_includability_vectors.json`,
//! origin/main b24284521): a type-2 transfer of `2^256 - 1`, 21,000 gas at a
//! 2 gwei fee cap, chain 1144, from a sender holding `2^256 - 1`.
//!
//! Real: `native_payload::default_n42_payload` over `N42EvmConfig` and a reth
//! `Pool`, the stock import executor (`BasicBlockExecutor`), the pool's
//! admission check and the trusted ingest's `add_prevalidated`.
//! Simulated: the provider (reth `MockEthProvider` over the genesis alloc),
//! the builder's pool validator (`MockTransactionValidator`, so that the
//! transaction reaches the builder) and skip-state-root.
//!
//! Two chains from gov5's standard genesis: as a plain chain (no
//! `n42Profile`), where only execution can refuse the transaction, and as the
//! Profile-1 chain, where the builder's deferred-includability filter
//! refuses it first.

use alloy_consensus::{BlockBody, EMPTY_ROOT_HASH, Header, Transaction as _, TxEip1559};
use alloy_eips::eip2718::Decodable2718;
use alloy_genesis::Genesis;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, address, hex, keccak256};
use alloy_rpc_types_engine::PayloadAttributes;
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use n42_chainspec::profile1::profile1_chain_spec;
use n42_execution::{N42EvmConfig, N42EvmFactory};
use n42_node::ingest::PrevalidatedPool;
use n42_node::native_payload::default_n42_payload;
use n42_node::native_pool::{N42PooledTransaction, UpfrontCostOverflow, check_upfront_cost};
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope};
use reth_basic_payload_builder::{BuildArguments, PayloadConfig};
use reth_chainspec::{Chain, ChainSpec, ChainSpecBuilder};
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_ethereum_primitives::Transaction;
use reth_evm::{
    BlockExecutionError, BlockValidationError,
    execute::{BasicBlockExecutor, Executor},
};
use reth_primitives_traits::{RecoveredBlock, SealedHeader, SignedTransaction};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_testing_utils::generators::sign_tx_with_key_pair;
use reth_transaction_pool::{
    CoinbaseTipOrdering, Pool, PoolConfig, PoolTransaction, TransactionOrigin, TransactionPool,
    TransactionPoolExt, blobstore::InMemoryBlobStore, error::InvalidPoolTransactionError,
    noop::MockTransactionValidator,
};
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

const GAS_LIMIT: u64 = 480_000_000;
const VECTOR_TX: &str = "02f88c82047880843b9aca00847735940082520894fa664da53704ab59def807fe605f2fe6fbf001d3a0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff80c001a0fcda0867ba330be6c6d8328cdce9ae5e577ca2a3154f706f40d8a651039911b1a07aa43e08623b1493474b6a6d63dce4b1759c43e85f1a88a20a4bf7c1de3c88c0";
const VECTOR_SENDER: Address = address!("dECbF93e39B95f6131966E2E930E7eCAE5002876");
const RECIPIENT: Address = Address::repeat_byte(0x77);

type TestPool = Pool<
    MockTransactionValidator<N42PooledTransaction>,
    CoinbaseTipOrdering<N42PooledTransaction>,
    InMemoryBlobStore,
>;

fn key() -> (Keypair, Address) {
    let secret = keccak256(b"upfront-cost-overflow");
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address)
}

fn vector_tx() -> N42TxEnvelope {
    let tx = N42TxEnvelope::decode_2718(&mut hex::decode(VECTOR_TX).expect("hex").as_slice())
        .expect("decode");
    assert_eq!(tx.try_recover().expect("sender"), VECTOR_SENDER);
    assert_eq!(tx.value(), U256::MAX);
    tx
}

/// An ordinary transfer from [`key`], includable on both chains.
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
            value: U256::from(1),
            access_list: Default::default(),
            input: Bytes::new(),
        }),
    )
    .into()
}

struct TestChain {
    spec: Arc<ChainSpec>,
    coinbase: Address,
    /// The block rewards a Profile-1 block pays as withdrawals; none
    /// otherwise.
    rewards: Vec<n42_consensus::Gov5Reward>,
}

fn genesis_json() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    genesis["alloc"][VECTOR_SENDER.to_string()] =
        serde_json::json!({ "balance": format!("{:#x}", U256::MAX) });
    genesis["alloc"][key().1.to_string()] = serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    genesis
}

fn coinbase(genesis: &Value) -> Address {
    genesis["config"]["hotstuff"]["validators"][0]["address"]
        .as_str()
        .expect("validator")
        .parse()
        .expect("address")
}

/// gov5's standard genesis as a plain chain, built as the node builds one
/// (`n42_chainspec_from_genesis`): no Profile-1 includability filter.
fn plain_chain() -> TestChain {
    let mut genesis = genesis_json();
    let coinbase = coinbase(&genesis);
    genesis["config"]
        .as_object_mut()
        .expect("config")
        .remove("n42Profile");
    let genesis: Genesis = serde_json::from_value(genesis).expect("genesis");
    assert!(!n42_chainspec::profile1::genesis_declares_profile(&genesis));
    let spec = ChainSpecBuilder::default()
        .chain(Chain::from_id(1144))
        .genesis(genesis)
        .cancun_activated()
        .build();
    TestChain {
        spec: Arc::new(spec),
        coinbase,
        rewards: Vec::new(),
    }
}

fn profile1_chain() -> TestChain {
    let genesis = genesis_json();
    let coinbase = coinbase(&genesis);
    let (spec, config, _) = profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    let rewards = [coinbase, config.dev_faucet_address]
        .map(|address| n42_consensus::Gov5Reward {
            address,
            amount: config.dev_block_reward,
        })
        .to_vec();
    TestChain {
        spec: Arc::new(spec),
        coinbase,
        rewards,
    }
}

fn provider(chain: &TestChain, head: &SealedHeader<Header>) -> MockEthProvider<N42Primitives> {
    let provider = MockEthProvider::<N42Primitives>::new().with_chain_spec((*chain.spec).clone());
    for (who, account) in &chain.spec.genesis.alloc {
        let mut extended = ExtendedAccount::new(account.nonce.unwrap_or_default(), account.balance);
        if let Some(code) = &account.code {
            extended = extended.with_bytecode(code.clone());
        }
        let storage = account
            .storage
            .iter()
            .flatten()
            .map(|(slot, value)| (*slot, U256::from_be_bytes(value.0)));
        provider.add_account(*who, extended.extend_storage(storage));
    }
    provider.add_block(
        head.hash(),
        Block {
            header: head.header().clone(),
            body: Default::default(),
        },
    );
    provider
}

fn genesis_parent(chain: &TestChain) -> SealedHeader<Header> {
    SealedHeader::new(
        chain.spec.genesis_header().clone(),
        chain.spec.genesis_hash(),
    )
}

fn pool() -> TestPool {
    let pool = Pool::new(
        MockTransactionValidator::<N42PooledTransaction>::default(),
        CoinbaseTipOrdering::default(),
        InMemoryBlobStore::default(),
        PoolConfig::default().with_disabled_protocol_base_fee(),
    );
    let mut info = pool.block_info();
    info.block_gas_limit = GAS_LIMIT;
    pool.set_block_info(info);
    pool
}

fn pooled(tx: &N42TxEnvelope) -> N42PooledTransaction {
    let recovered = SignedTransaction::try_into_recovered(tx.clone()).expect("recover");
    N42PooledTransaction::try_from_consensus(recovered).expect("pooled")
}

/// One leader build on genesis from `pool`: the block's transactions and the
/// deferred-includability refusals the builder counted.
fn build(chain: &TestChain, pool: &TestPool) -> (Vec<B256>, u64) {
    let parent = genesis_parent(chain);
    let provider = provider(chain, &parent);
    let evm_config = N42EvmConfig::with_evm_factory(
        chain.spec.clone(),
        N42EvmFactory::with_fast_transfers(false),
    );
    let attributes = PayloadAttributes {
        timestamp: parent.timestamp + 1,
        prev_randao: B256::ZERO,
        suggested_fee_recipient: chain.coinbase,
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals: Some(
            n42_consensus::gov5_rewards_to_withdrawals(&chain.rewards).expect("gwei"),
        ),
        ..Default::default()
    };
    let args = BuildArguments::new(
        Default::default(),
        Default::default(),
        None,
        PayloadConfig::new(Arc::new(parent), attributes, Default::default()),
        Default::default(),
        None,
    );
    let recorder = DebuggingRecorder::new();
    let payload = metrics::with_local_recorder(&recorder, || {
        default_n42_payload(
            evm_config,
            provider.clone(),
            pool.clone(),
            EthereumBuilderConfig::new()
                .with_gas_limit(GAS_LIMIT)
                .with_skip_state_root(true),
            args,
            |attributes| Box::new(pool.best_transactions_with_attributes(attributes)),
            &Default::default(),
        )
        .expect("the build")
        .into_payload()
        .expect("a payload")
    });
    let refused = recorder
        .snapshotter()
        .snapshot()
        .into_vec()
        .into_iter()
        .find_map(|(key, _, _, value)| match value {
            DebugValue::Counter(count)
                if key.key().name() == "n42_builder_not_includable_total" =>
            {
                Some(count)
            }
            _ => None,
        })
        .unwrap_or(0);
    (
        payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|tx| *tx.hash())
            .collect(),
        refused,
    )
}

async fn builder_leaves_it_out(chain: TestChain, expect_filter_refusals: u64) {
    let overflow = vector_tx();
    let ordinary = transfer(&chain.spec);
    let pool = pool();
    // The overflowing transaction pays the higher tip: the builder meets it
    // first.
    for tx in [&overflow, &ordinary] {
        pool.add_transaction(TransactionOrigin::Local, pooled(tx))
            .await
            .expect("pooled");
    }
    let (included, refused) = build(&chain, &pool);
    println!("block 1: {included:?}, includability refusals {refused}");
    assert_eq!(included, vec![*ordinary.hash()]);
    assert_eq!(refused, expect_filter_refusals);
}

/// A plain chain has no includability filter: execution (the registry
/// guard) refuses the transaction and the builder skips it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_builder_skips_it_on_a_plain_chain() {
    builder_leaves_it_out(plain_chain(), 0).await;
}

/// Profile 1: the builder's includability filter (checked arithmetic,
/// `deferred_check`) refuses it before execution.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_builder_skips_it_on_profile1() {
    builder_leaves_it_out(profile1_chain(), 1).await;
}

fn import(chain: &TestChain, txs: Vec<N42TxEnvelope>) -> Result<(), BlockExecutionError> {
    let senders = txs
        .iter()
        .map(|tx| tx.try_recover().expect("sender"))
        .collect();
    let mut db = CacheDB::new(EmptyDB::default());
    for (who, account) in &chain.spec.genesis.alloc {
        let mut info = AccountInfo {
            balance: account.balance,
            nonce: account.nonce.unwrap_or_default(),
            ..Default::default()
        };
        if let Some(code) = &account.code {
            info.code_hash = keccak256(code);
            info.code = Some(Bytecode::new_raw(code.clone()));
        }
        db.insert_account_info(who, info);
        for (slot, value) in account.storage.iter().flatten() {
            db.insert_account_storage(
                who,
                &U256::from_be_bytes(slot.0),
                &U256::from_be_bytes(value.0),
            );
        }
    }
    let header = Header {
        number: 1,
        timestamp: chain.spec.genesis.timestamp + 1,
        parent_hash: chain.spec.genesis_hash(),
        beneficiary: chain.coinbase,
        gas_limit: GAS_LIMIT,
        base_fee_per_gas: Some(875_000_000),
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals_root: Some(EMPTY_ROOT_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        slot_number: Some(1),
        ..Default::default()
    };
    let block = RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions: txs,
                ommers: vec![],
                withdrawals: Some(
                    n42_consensus::gov5_rewards_to_withdrawals(&chain.rewards)
                        .expect("gwei")
                        .into(),
                ),
            },
        },
        senders,
    );
    for fast in [false, true] {
        let config = N42EvmConfig::with_evm_factory(
            chain.spec.clone(),
            N42EvmFactory::with_fast_transfers(fast),
        );
        BasicBlockExecutor::new(config, db.clone()).execute(&block)?;
    }
    Ok(())
}

/// The import executor refuses a block carrying the vector's transaction on
/// both chains; the same block without it executes.
#[test]
fn the_import_refuses_a_block_carrying_it() {
    for chain in [plain_chain(), profile1_chain()] {
        let id = chain.spec.chain.id();
        assert!(
            import(&chain, vec![transfer(&chain.spec)]).is_ok(),
            "chain {id}"
        );
        match import(&chain, vec![transfer(&chain.spec), vector_tx()]) {
            Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                error, ..
            })) => {
                assert!(error.to_string().contains("lack of funds"), "{error}");
            }
            other => panic!("chain {id}: the block was not refused as invalid: {other:?}"),
        }
    }
}

/// The pool's admission check (the validator's additional stateless check)
/// and the trusted ingest refuse it; an ordinary transaction passes both.
#[test]
fn the_pool_does_not_admit_it() {
    let chain = plain_chain();
    let overflow = pooled(&vector_tx());
    let ordinary = pooled(&transfer(&chain.spec));
    match check_upfront_cost(&overflow) {
        Err(InvalidPoolTransactionError::Other(error)) => {
            assert!(error.as_any().is::<UpfrontCostOverflow>());
            assert!(error.is_bad_transaction());
        }
        other => panic!("admitted: {other:?}"),
    }
    assert!(check_upfront_cost(&ordinary).is_ok());

    let pool = pool();
    // Both senders at state nonce 0 (the ingest reads it from state).
    let nonces = [&overflow, &ordinary]
        .iter()
        .map(|tx| (reth_transaction_pool::PoolTransaction::sender(*tx), 0))
        .collect();
    let results =
        pool.add_prevalidated_with_nonces(vec![overflow.clone(), ordinary.clone()], &nonces);
    assert!(results[0].is_err(), "{:?}", results[0]);
    assert!(results[1].is_ok(), "{:?}", results[1]);
    assert!(!pool.contains(overflow.hash()));
    assert!(pool.contains(ordinary.hash()));
}
