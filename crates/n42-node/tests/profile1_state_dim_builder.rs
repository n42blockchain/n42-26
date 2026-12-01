//! EIP-8037 state dimension in the Profile-1 leader's block builder.
//!
//! Real: `n42_node::native_payload::default_n42_payload` (the builder
//! `parallel_payload::build_with_parallel` always uses on Profile 1), over
//! `N42EvmConfig` and the P1 chain spec of gov5's standard genesis, with a
//! reth `Pool` and its `best_transactions_with_attributes` (the ordinary
//! best-tx source of `payload.rs`); the import is the stock block executor
//! (the same as `profile1_deploy_size.rs`) plus the deferred plan
//! (`deferred_tx_plan`, the includability rule followers judge a proposal
//! by); the pool admission is reth's `EthTransactionValidator` over
//! `N42EvmConfig`, built as `pool.rs` builds it.
//! Simulated: the provider (reth `MockEthProvider` holding the genesis
//! alloc and header), the pool's validator in the builder runs
//! (`MockTransactionValidator`: admission is tested separately), and
//! skip-state-root.

use alloy_consensus::{BlockBody, Header, TxEip1559};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use alloy_rpc_types_engine::PayloadAttributes;
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, Profile1Config, profile1_chain_spec};
use n42_consensus_service::deferred_check::{IntrinsicRules, PlanHeader, PlanTx, deferred_tx_plan};
use n42_execution::{N42EvmConfig, N42EvmFactory};
use n42_node::native_payload::default_n42_payload;
use n42_node::native_pool::N42PooledTransaction;
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope};
use reth_basic_payload_builder::{BuildArguments, PayloadConfig};
use reth_chainspec::ChainSpec;
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_ethereum_primitives::Transaction;
use reth_evm::{BlockExecutor, BlockExecutorFactory, ConfigureEvm};
use alloy_consensus::transaction::SignerRecoverable as _;
use reth_primitives_traits::{SealedHeader, SignedTransaction};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_testing_utils::generators::sign_tx_with_key_pair;
use reth_transaction_pool::{
    CoinbaseTipOrdering, Pool, PoolConfig, PoolTransaction, TransactionOrigin, TransactionPool,
    TransactionPoolExt, TransactionValidationOutcome, blobstore::InMemoryBlobStore, noop::MockTransactionValidator,
    validate::EthTransactionValidatorBuilder,
};
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

const CREATE_GAS: u64 = 101_000_000;
const STATE_PER_CREATE: u64 = 100_453_680;
const BASE_FEE: u64 = 1_000_000_000;

fn key(seed: u8) -> (Keypair, Address) {
    let secret = keccak256([b"p1-state-dim-".as_slice(), &[seed]].concat());
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address)
}

/// Five senders and one funded recipient.
fn senders() -> Vec<(Keypair, Address)> {
    (1..=5).map(key).collect()
}

const RECIPIENT: Address = Address::repeat_byte(0x77);

struct Chain {
    spec: Arc<ChainSpec>,
    config: Profile1Config,
    coinbase: Address,
}

fn chain() -> Chain {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    for (_, sender) in senders() {
        genesis["alloc"][sender.to_string()] = serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    }
    genesis["alloc"][RECIPIENT.to_string()] = serde_json::json!({ "balance": "0x1" });
    let coinbase = genesis["config"]["hotstuff"]["validators"][0]["address"]
        .as_str()
        .expect("validator")
        .parse()
        .expect("address");
    let (spec, config, _) = profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    Chain { spec: Arc::new(spec), config, coinbase }
}

fn provider(chain: &Chain) -> MockEthProvider<N42Primitives> {
    let provider = MockEthProvider::<N42Primitives>::new().with_chain_spec((*chain.spec).clone());
    for (who, account) in &chain.spec.genesis.alloc {
        let mut extended =
            ExtendedAccount::new(account.nonce.unwrap_or_default(), account.balance);
        if let Some(code) = &account.code {
            extended = extended.with_bytecode(code.clone());
        }
        extended = extended.extend_storage(
            account
                .storage
                .iter()
                .flatten()
                .map(|(slot, value)| (*slot, U256::from_be_bytes(value.0))),
        );
        provider.add_account(*who, extended);
    }
    provider.add_block(
        chain.spec.genesis_hash(),
        Block { header: chain.spec.genesis_header().clone(), body: Default::default() },
    );
    provider
}

fn genesis_state(spec: &ChainSpec) -> CacheDB<EmptyDB> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (who, account) in &spec.genesis.alloc {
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
            db.insert_account_storage(who, &U256::from_be_bytes(slot.0), &U256::from_be_bytes(value.0));
        }
    }
    db
}

fn sign(spec: &ChainSpec, key: Keypair, gas: u64, to: TxKind, value: U256, input: Bytes) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce: 0,
            gas_limit: gas,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to,
            value,
            access_list: Default::default(),
            input,
        }),
    )
    .into()
}

/// PUSH3 65536, PUSH0, RETURN.
fn create_65536(spec: &ChainSpec, key: Keypair) -> N42TxEnvelope {
    sign(spec, key, CREATE_GAS, TxKind::Create, U256::ZERO, Bytes::from_static(&[0x62, 0x01, 0x00, 0x00, 0x5f, 0xf3]))
}

fn transfer_1g(spec: &ChainSpec, key: Keypair) -> N42TxEnvelope {
    sign(spec, key, 1_000_000_000, TxKind::Call(RECIPIENT), U256::from(1), Bytes::new())
}

fn mock_pool() -> Pool<
    MockTransactionValidator<N42PooledTransaction>,
    CoinbaseTipOrdering<N42PooledTransaction>,
    InMemoryBlobStore,
> {
    let pool = Pool::new(
        MockTransactionValidator::<N42PooledTransaction>::default(),
        CoinbaseTipOrdering::default(),
        InMemoryBlobStore::default(),
        PoolConfig::default().with_disabled_protocol_base_fee(),
    );
    // The pool tracks the P1 genesis (480M block gas limit).
    let mut info = pool.block_info();
    info.block_gas_limit = 480_000_000;
    pool.set_block_info(info);
    pool
}

fn pooled(tx: N42TxEnvelope) -> N42PooledTransaction {
    N42PooledTransaction::try_from_consensus(SignedTransaction::try_into_recovered(tx).expect("recover")).expect("pooled")
}

/// One build of block 1 on the genesis; returns the block and the builder's
/// counter of deferred-includability refusals.
fn build(
    chain: &Chain,
    pool: &Pool<
        MockTransactionValidator<N42PooledTransaction>,
        CoinbaseTipOrdering<N42PooledTransaction>,
        InMemoryBlobStore,
    >,
) -> (reth_primitives_traits::SealedBlock<Block>, u64) {
    let provider = provider(chain);
    let evm_config = N42EvmConfig::with_evm_factory(
        chain.spec.clone(),
        N42EvmFactory::with_fast_transfers(false),
    );
    let parent = Arc::new(SealedHeader::new(chain.spec.genesis_header().clone(), chain.spec.genesis_hash()));
    let rewards = [chain.coinbase, chain.config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
        address,
        amount: chain.config.dev_block_reward,
    });
    let attributes = PayloadAttributes {
        timestamp: chain.spec.genesis.timestamp + 1,
        prev_randao: B256::ZERO,
        suggested_fee_recipient: chain.coinbase,
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals: Some(n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("gwei")),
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
    let recorder = DebuggingRecorder::new();
    let payload = metrics::with_local_recorder(&recorder, || {
        default_n42_payload(
            evm_config,
            provider.clone(),
            pool.clone(),
            EthereumBuilderConfig::new()
                .with_gas_limit(chain.spec.genesis.gas_limit)
                .with_skip_state_root(true),
            args,
            |attributes| Box::new(pool.best_transactions_with_attributes(attributes)),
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
            DebugValue::Counter(count) if key.key().name() == "n42_builder_not_includable_total" => Some(count),
            _ => None,
        })
        .unwrap_or(0);
    let block = payload.block().clone();
    (block, refused)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_65536_byte_creates_build_a_block_of_four_that_imports() {
    let chain = chain();
    let pool = mock_pool();
    let mut hashes = Vec::new();
    for (key, _) in senders() {
        let tx = create_65536(&chain.spec, key);
        hashes.push(*tx.hash());
        pool.add_transaction(TransactionOrigin::Local, pooled(tx)).await.expect("pooled");
    }
    let (block, refused) = build(&chain, &pool);
    let header = block.header().clone();
    let included = block.body().transactions.len();
    println!(
        "built: {included} txs, gasLimit {}, gasUsed {}, not-includable refusals {refused}",
        header.gas_limit, header.gas_used
    );
    assert_eq!(header.gas_limit, 480_000_000);
    assert_eq!(included, 4, "at most 4 creates fit");
    let skipped: Vec<_> = hashes
        .iter()
        .filter(|hash| !block.body().transactions.iter().any(|tx| tx.hash() == *hash))
        .collect();
    assert_eq!(skipped.len(), 1);
    println!(
        "5th tx {} still in pool after the build: {}; refused by the deferred includability filter: {}",
        skipped[0],
        pool.contains(skipped[0]),
        refused
    );

    // Import: the stock executor on the built block's header and txs.
    let recovered = block.clone().try_recover().expect("senders");
    let evm_config = N42EvmConfig::new(chain.spec.clone());
    let env = evm_config.evm_env(recovered.header()).expect("env");
    let evm = evm_config.block_executor_factory().evm_with_database(genesis_state(&chain.spec), env);
    let ctx = evm_config.context_for_block(recovered.sealed_block()).expect("ctx");
    let mut executor = evm_config.block_executor_factory().create_executor(evm, ctx);
    executor.apply_pre_execution_changes().expect("pre-execution");
    for tx in recovered.transactions_recovered() {
        executor.execute_transaction(tx).expect("each tx passes the executor's inclusion check");
    }
    let inner = &executor.inner_mut().inner;
    let (regular, state) = (inner.block_regular_gas_used, inner.block_state_gas_used);
    let receipts = executor.receipts().to_vec();
    let output = executor.finish().expect("finish");
    println!(
        "import: cumExec {regular} cumState {state} gasUsed {} header gasUsed {} statuses {:?}",
        output.result.gas_used,
        header.gas_used,
        receipts.iter().map(|r| r.success).collect::<Vec<_>>()
    );
    assert!(receipts.iter().all(|r| r.success));
    assert_eq!(state, 4 * STATE_PER_CREATE);
    assert_eq!(output.result.gas_used, regular.max(state));
    assert_eq!(header.gas_used, output.result.gas_used);
    // Also the whole-block path the engine uses.
    let whole = reth_evm::execute::Executor::execute(
        reth_evm::execute::BasicBlockExecutor::new(evm_config.clone(), genesis_state(&chain.spec)),
        &recovered,
    )
    .expect("BasicBlockExecutor imports the built block");
    assert_eq!(whole.result.gas_used, header.gas_used);

    // The followers' includability rule (gov5 deferredTxPlan) on the block.
    let plan = |txs: &[N42TxEnvelope]| {
        let txs: Vec<PlanTx> = txs
            .iter()
            .map(|tx| PlanTx {
                sender: tx.recover_signer().map_err(|e| e.to_string()),
                nonce: alloy_consensus::Transaction::nonce(tx),
                gas_limit: alloy_consensus::Transaction::gas_limit(tx),
                max_fee_per_gas: alloy_consensus::Transaction::max_fee_per_gas(tx),
                max_priority_fee_per_gas: alloy_consensus::Transaction::max_priority_fee_per_gas(tx),
                to: alloy_consensus::Transaction::kind(tx).to().copied(),
                value: alloy_consensus::Transaction::value(tx),
                blob_hashes: 0,
                input: alloy_consensus::Transaction::input(tx).clone(),
                access_list: Some((0, 0)),
                authorizations: 0,
            })
            .collect();
        deferred_tx_plan(
            PlanHeader { number: 1, gas_limit: header.gas_limit, base_fee: header.base_fee_per_gas },
            IntrinsicRules::ALL,
            &txs,
        )
    };
    assert!(plan(&block.body().transactions).is_ok(), "followers' deferred plan accepts the block");
    // A hand-made block with all five is refused by that rule.
    let five: Vec<_> = senders().into_iter().map(|(key, _)| create_65536(&chain.spec, key)).collect();
    let refusal = plan(&five).expect_err("five creates exceed the plan's gas");
    println!("deferred plan on all five: {refusal}");
}

/// What the stock executor's inclusion check (evm2
/// `validate_transaction_gas_limit`) says of five creates in one block.
#[test]
fn the_executor_refuses_a_fifth_create() {
    let chain = chain();
    let evm_config = N42EvmConfig::new(chain.spec.clone());
    let header = Header {
        number: 1,
        timestamp: chain.spec.genesis.timestamp + 1,
        parent_hash: chain.spec.genesis_hash(),
        beneficiary: chain.coinbase,
        gas_limit: chain.spec.genesis.gas_limit,
        base_fee_per_gas: Some(BASE_FEE),
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(1),
        ..Default::default()
    };
    let txs: Vec<_> = senders().into_iter().map(|(key, _)| create_65536(&chain.spec, key)).collect();
    let senders_list = senders().into_iter().map(|(_, a)| a).collect();
    let block = reth_primitives_traits::RecoveredBlock::new_unhashed(
        Block { header, body: BlockBody { transactions: txs, ommers: vec![], withdrawals: Some(vec![].into()) } },
        senders_list,
    );
    let env = evm_config.evm_env(block.header()).expect("env");
    let evm = evm_config.block_executor_factory().evm_with_database(genesis_state(&chain.spec), env);
    let ctx = evm_config.context_for_block(block.sealed_block()).expect("ctx");
    let mut executor = evm_config.block_executor_factory().create_executor(evm, ctx);
    executor.apply_pre_execution_changes().expect("pre");
    for (i, tx) in block.transactions_recovered().enumerate() {
        let result = executor.execute_transaction(tx);
        println!("tx {i}: {:?}", result.as_ref().map(|g| g.state_gas_used()).map_err(|e| e.to_string()));
        if i < 4 {
            result.expect("fits");
        } else {
            let error = result.expect_err("the fifth exceeds the state dimension").to_string();
            assert!(error.contains("101000000") && error.contains(&(480_000_000 - 4 * STATE_PER_CREATE).to_string()), "{error}");
        }
    }
}

/// The 1e9-gas transfer: the P1 pool validator, the builder, and the
/// executor's inclusion check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_1g_gas_transfer_on_profile1() {
    let chain = chain();
    let (key, _) = senders()[0];
    let tx = transfer_1g(&chain.spec, key);
    let hash = *tx.hash();

    // Pool admission as pool.rs:141-163 builds the validator (no blobs on P1;
    // `txpool.max_tx_gas_limit` defaults to none).
    let validator = EthTransactionValidatorBuilder::new(
        provider(&chain),
        N42EvmConfig::new(chain.spec.clone()),
    )
    .no_eip4844()
    .with_max_tx_gas_limit(None)
    .build::<N42PooledTransaction, _>(InMemoryBlobStore::default());
    let outcome = validator.validate_one(TransactionOrigin::External, pooled(tx.clone()));
    match &outcome {
        TransactionValidationOutcome::Invalid(_, error) => println!("pool: Invalid({error:?}) / {error}"),
        other => println!("pool: {:?}", other.is_valid()),
    }
    assert!(matches!(outcome, TransactionValidationOutcome::Invalid(..)));

    // The pool's own insert check (txpool.rs `ensure_valid`), which also
    // applies to prevalidated inserts (ingest.rs `add_prevalidated`), refuses
    // it even past the validator.
    let pool = mock_pool();
    let insert = pool.add_transaction(TransactionOrigin::Local, pooled(tx.clone())).await;
    println!("pool insert past the validator: {:?}", insert.as_ref().map_err(|e| e.to_string()));
    assert!(insert.is_err());
    // Builder, with the tx forced in (simulated: the pool's tracked block
    // gas limit raised to 2^32 so it accepts the tx).
    let mut info = pool.block_info();
    info.block_gas_limit = 1 << 32;
    pool.set_block_info(info);
    pool.add_transaction(TransactionOrigin::Local, pooled(tx.clone())).await.expect("pooled");
    let (block, refused) = build(&chain, &pool);
    println!(
        "builder: {} txs; not-includable refusals {refused}; still in pool {}",
        block.body().transactions.len(),
        pool.contains(&hash)
    );
    assert!(block.body().transactions.is_empty());

    // evm2's stock inclusion check.
    let evm_config = N42EvmConfig::new(chain.spec.clone());
    let header = Header {
        number: 1,
        timestamp: chain.spec.genesis.timestamp + 1,
        parent_hash: chain.spec.genesis_hash(),
        beneficiary: chain.coinbase,
        gas_limit: chain.spec.genesis.gas_limit,
        base_fee_per_gas: Some(BASE_FEE),
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(1),
        ..Default::default()
    };
    let sender = tx.recover_signer().expect("sender");
    let block = reth_primitives_traits::RecoveredBlock::new_unhashed(
        Block { header, body: BlockBody { transactions: vec![tx], ommers: vec![], withdrawals: Some(vec![].into()) } },
        vec![sender],
    );
    let env = evm_config.evm_env(block.header()).expect("env");
    let evm = evm_config.block_executor_factory().evm_with_database(genesis_state(&chain.spec), env);
    let ctx = evm_config.context_for_block(block.sealed_block()).expect("ctx");
    let mut executor = evm_config.block_executor_factory().create_executor(evm, ctx);
    executor.apply_pre_execution_changes().expect("pre");
    let result = executor.execute_transaction(block.transactions_recovered().next().expect("tx"));
    println!("executor inclusion check: {:?}", result.as_ref().map_err(|e| e.to_string()));
    assert!(result.is_err());
}
