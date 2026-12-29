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
use n42_consensus_service::deferred_check::{
    BlockTx, CheckId, PlanHeader, PlanTx, deferred_tx_plan, plan_tx,
};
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
    chain_with(0)
}

/// The chain with `config.amsterdamTime` = `amsterdam_time`.
fn chain_with(amsterdam_time: u64) -> Chain {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    genesis["config"]["amsterdamTime"] = amsterdam_time.into();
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
    let parent = SealedHeader::new(chain.spec.genesis_header().clone(), chain.spec.genesis_hash());
    build_on(chain, provider(chain), parent, B256::ZERO, pool)
}

fn build_on(
    chain: &Chain,
    provider: MockEthProvider<N42Primitives>,
    parent: SealedHeader<Header>,
    parent_beacon_block_root: B256,
    pool: &Pool<
        MockTransactionValidator<N42PooledTransaction>,
        CoinbaseTipOrdering<N42PooledTransaction>,
        InMemoryBlobStore,
    >,
) -> (reth_primitives_traits::SealedBlock<Block>, u64) {
    let evm_config = N42EvmConfig::with_evm_factory(
        chain.spec.clone(),
        N42EvmFactory::with_fast_transfers(false),
    );
    let parent = Arc::new(parent);
    let rewards = [chain.coinbase, chain.config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
        address,
        amount: chain.config.dev_block_reward,
    });
    let attributes = PayloadAttributes {
        timestamp: parent.timestamp + 1,
        prev_randao: B256::ZERO,
        suggested_fee_recipient: chain.coinbase,
        parent_beacon_block_root: Some(parent_beacon_block_root),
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
        let txs: Vec<BlockTx> =
            txs.iter().map(|tx| Ok(plan_tx(tx, tx.recover_signer().map_err(|e| e.to_string())))).collect();
        let chain_id = chain.spec.chain().id();
        deferred_tx_plan(
            PlanHeader {
                number: 1,
                gas_limit: header.gas_limit,
                base_fee: header.base_fee_per_gas,
                chain_id,
                pq_limit: 0,
                amsterdam: true,
            },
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

/// Every block value a contract can read is final before the leader runs the first
/// transaction: a contract logs what the opcodes 0x30 to 0x4b give, in block 301, and
/// the sealed block as it goes over the wire gives a follower the same logs, gas and
/// state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contract_reads_the_same_block_values_at_the_leader_and_a_follower() {
    const PROBE: Address = Address::repeat_byte(0x99);
    const NUMBER: u64 = 301;
    let mut code = Vec::new();
    let mut words = 0u16;
    let mut log = |value: &[u8]| {
        code.extend_from_slice(value);
        code.push(0x61); // PUSH2, MSTORE
        code.extend_from_slice(&(words * 32).to_be_bytes());
        code.push(0x52);
        words += 1;
    };
    // NUMBER, TIMESTAMP, COINBASE, PREVRANDAO, GASLIMIT, CHAINID, BASEFEE, BLOBBASEFEE, SLOTNUM.
    for op in [0x43, 0x42, 0x41, 0x44, 0x45, 0x46, 0x48, 0x4a, 0x4b] {
        log(&[op]);
    }
    // BLOCKHASH of NUMBER - distance.
    for distance in [0u16, 1, 2, 255, 256, 257] {
        let [high, low] = distance.to_be_bytes();
        log(&[0x61, high, low, 0x43, 0x03, 0x40]);
    }
    // ADDRESS, ORIGIN, CALLER, CALLVALUE, CALLDATASIZE, CODESIZE, GASPRICE,
    // RETURNDATASIZE, SELFBALANCE; then BALANCE, EXTCODESIZE and EXTCODEHASH of
    // itself and of COINBASE, CALLDATALOAD and BLOBHASH of zero.
    for op in [0x30, 0x32, 0x33, 0x34, 0x36, 0x38, 0x3a, 0x3d, 0x47] {
        log(&[op]);
    }
    for op in [0x31, 0x3b, 0x3f] {
        log(&[0x30, op]);
        log(&[0x41, op]);
    }
    log(&[0x5f, 0x35]);
    log(&[0x5f, 0x49]);
    let size = (words * 32).to_be_bytes();
    code.extend_from_slice(&[0x61, size[0], size[1], 0x5f, 0xa0, 0x00]);

    let hash = |number: u64| keccak256(number.to_be_bytes());
    let mut chain = chain();
    let mut spec = (*chain.spec).clone();
    spec.genesis.alloc.insert(
        PROBE,
        alloy_genesis::GenesisAccount::default().with_code(Some(code.into())),
    );
    chain.spec = Arc::new(spec);
    let provider = provider(&chain);
    let mut follower_state = genesis_state(&chain.spec);
    let mut parent = chain.spec.genesis_header().clone();
    for number in 1..NUMBER {
        parent.number = number;
        parent.timestamp = chain.spec.genesis.timestamp + 8 * number;
        provider.add_header(hash(number), parent.clone());
        if number + 256 >= NUMBER {
            follower_state.insert_block_hash(&U256::from(number), &hash(number));
        }
    }
    let pool = mock_pool();
    for (key, _) in senders() {
        let tx = sign(&chain.spec, key, 1_000_000, TxKind::Call(PROBE), U256::from(3), Bytes::from_static(&[7; 9]));
        pool.add_transaction(TransactionOrigin::Local, pooled(tx)).await.expect("pooled");
    }
    let beacon_root = B256::repeat_byte(0x44);
    let parent = SealedHeader::new(parent, hash(NUMBER - 1));
    let (built, _) = build_on(&chain, provider, parent, beacon_root, &pool);
    assert_eq!(built.body().transactions.len(), 5);

    // The leader's seal: only the carried fields, the extra data and the hash change.
    let payload = alloy_rpc_types_engine::ExecutionPayload::from_block_unchecked(built.hash(), &built.clone().into_block());
    let payload = alloy_rpc_types_engine::ExecutionData::new(payload.0, payload.1);
    let carried = n42_consensus::ExecutedFields {
        state_root: B256::repeat_byte(1),
        receipts_root: B256::repeat_byte(2),
        logs_bloom: Default::default(),
        gas_used: 5,
        requests_hash: PROFILE1_REQUESTS_HASH,
    };
    let key = n42_primitives::BlsSecretKey::key_gen(&[7; 32]).expect("key");
    let sealed = n42_network::seal_built_payload_for_profile1_signed(
        &payload, 999, None, &carried, B256::ZERO, &key, || (),
    )
    .expect("sealed");
    assert!(n42_network::profile1_seal_preserves_execution_input(&payload, &sealed.payload));

    // A follower: the environment from the engine payload, and from the sealed header.
    use alloy_consensus::TxReceipt as _;
    use reth_evm::ConfigureEngineEvm;
    let evm_config = N42EvmConfig::new(chain.spec.clone());
    let from_header = evm_config.evm_env(&sealed.header.header).expect("env");
    let from_payload = evm_config.evm_env_for_payload(&sealed.payload).expect("env");
    let mut outputs = Vec::new();
    for env in [from_header, from_payload] {
        let evm = evm_config.block_executor_factory().evm_with_database(follower_state.clone(), env);
        let ctx = evm_config.context_for_payload(&sealed.payload).expect("ctx");
        let mut executor = evm_config.block_executor_factory().create_executor(evm, ctx);
        executor.apply_pre_execution_changes().expect("pre-execution");
        for tx in built.clone().try_recover().expect("senders").transactions_recovered() {
            executor.execute_transaction(tx).expect("included");
        }
        outputs.push(executor.finish().expect("finish"));
    }
    for output in &outputs {
        let receipts = &output.result.receipts;
        assert!(receipts.iter().all(|receipt| receipt.success));
        assert_eq!(output.result.gas_used, built.gas_used);
        let blooms: Vec<_> = receipts.iter().map(|receipt| receipt.with_bloom_ref()).collect();
        assert_eq!(alloy_consensus::proofs::calculate_receipt_root(&blooms), built.receipts_root);
        assert_eq!(output.state, outputs[0].state);
        // The values are the sealed header's.
        let word = |n: usize| B256::from_slice(&receipts[0].logs.last().unwrap().data.data[n * 32..][..32]);
        let number = |n: usize| U256::from_be_bytes(word(n).0);
        let header = &sealed.header.header;
        assert_eq!(number(0), U256::from(NUMBER));
        assert_eq!(number(1), U256::from(header.timestamp));
        assert_eq!(word(2), header.beneficiary.into_word());
        assert_eq!(word(3), header.mix_hash);
        assert_eq!(number(4), U256::from(header.gas_limit));
        assert_eq!(number(5), U256::from(chain.spec.chain().id()));
        assert_eq!(number(6), U256::from(header.base_fee_per_gas.unwrap()));
        assert_eq!(number(7), U256::ONE);
        assert_eq!(number(8), U256::from(header.slot_number.unwrap()));
        assert_eq!(word(9), B256::ZERO);
        assert_eq!(word(10), header.parent_hash);
        assert_eq!([word(11), word(12), word(13)], [2, 255, 256].map(|back| hash(NUMBER - back)));
        assert_eq!(word(14), B256::ZERO);
    }
}

/// AM51: the block one second before `amsterdamTime`, the block at it and
/// the block after it. Leader (builder), follower (deferred plan) and import
/// take the rules of the block's own time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocks_around_amsterdam_time() {
    let genesis_time = chain().spec.genesis.timestamp;
    let block_time = genesis_time + 1;
    let new_account = Address::repeat_byte(0x78);
    for (amsterdam_time, amsterdam) in [
        (block_time + 1, false),
        (block_time, true),
        (block_time - 1, true),
    ] {
        let chain = chain_with(amsterdam_time);
        let keys = senders();
        let one = U256::from(1);
        let txs = [
            sign(
                &chain.spec,
                keys[0].0,
                21_000,
                TxKind::Call(RECIPIENT),
                one,
                Bytes::new(),
            ),
            sign(
                &chain.spec,
                keys[1].0,
                21_000,
                TxKind::Call(new_account),
                one,
                Bytes::new(),
            ),
            // Exactly EIP-7623's floor; below EIP-7976's.
            sign(
                &chain.spec,
                keys[2].0,
                21_000 + 40 * 256,
                TxKind::Call(RECIPIENT),
                one,
                vec![0xff; 256].into(),
            ),
            // Above EIP-7825's cap, which Amsterdam lifts.
            sign(
                &chain.spec,
                keys[3].0,
                (1 << 24) + 1,
                TxKind::Call(RECIPIENT),
                one,
                Bytes::new(),
            ),
            // SLOTNUM POP STOP
            sign(
                &chain.spec,
                keys[4].0,
                300_000,
                TxKind::Create,
                U256::ZERO,
                Bytes::from_static(&[0x4b, 0x50, 0x00]),
            ),
        ];
        let pool = mock_pool();
        for tx in &txs {
            pool.add_transaction(TransactionOrigin::Local, pooled(tx.clone()))
                .await
                .expect("pooled");
        }
        let (block, refused) = build(&chain, &pool);
        assert_eq!(block.header().timestamp, block_time);
        let included: Vec<bool> = txs
            .iter()
            .map(|tx| {
                block
                    .body()
                    .transactions
                    .iter()
                    .any(|other| other.hash() == tx.hash())
            })
            .collect();
        assert_eq!(
            included,
            [true, true, !amsterdam, amsterdam, true],
            "T {amsterdam_time}"
        );
        assert_eq!(refused, 1);
        // The builder drops what Amsterdam made invalid; a transaction that
        // waits for Amsterdam stays.
        assert_eq!(pool.contains(txs[2].hash()), !amsterdam);
        assert!(pool.contains(txs[3].hash()));

        // The followers' rule, on the block and on the transaction left out.
        let plan = |txs: &[N42TxEnvelope], amsterdam| {
            let txs: Vec<BlockTx> = txs
                .iter()
                .map(|tx| Ok(plan_tx(tx, tx.recover_signer().map_err(|e| e.to_string()))))
                .collect();
            let header = PlanHeader {
                number: 1,
                gas_limit: block.header().gas_limit,
                base_fee: block.header().base_fee_per_gas,
                chain_id: chain.spec.chain.id(),
                pq_limit: 0,
                amsterdam,
            };
            deferred_tx_plan(header, &txs)
                .map(|_| ())
                .map_err(|refusal| refusal.id)
        };
        assert_eq!(plan(&block.body().transactions, amsterdam), Ok(()));
        let left_out = if amsterdam {
            (&txs[2], CheckId::FloorGas)
        } else {
            (&txs[3], CheckId::ExecutionGasCap)
        };
        assert_eq!(
            plan(std::slice::from_ref(left_out.0), amsterdam),
            Err(left_out.1)
        );

        // The import.
        let config = N42EvmConfig::new(chain.spec.clone());
        let recovered = block.clone().try_recover().expect("senders");
        let output = reth_evm::execute::Executor::execute(
            reth_evm::execute::BasicBlockExecutor::new(config, genesis_state(&chain.spec)),
            &recovered,
        )
        .expect("the import");
        assert_eq!(output.result.gas_used, block.header().gas_used);
        for (tx, receipt) in block
            .body()
            .transactions
            .iter()
            .zip(&output.result.receipts)
        {
            // EIP-8037: 21,000 gas don't pay for a new account.
            let creates = tx.hash() == txs[1].hash();
            // EIP-7843: SLOTNUM is Amsterdam's.
            let slot = tx.hash() == txs[4].hash();
            assert_eq!(
                receipt.success,
                if slot {
                    amsterdam
                } else {
                    !(amsterdam && creates)
                },
                "T {amsterdam_time}"
            );
            // EIP-7708: a transfer leaves a log.
            let transfers = !creates && !slot;
            assert_eq!(
                receipt.logs.len(),
                usize::from(amsterdam && transfers),
                "T {amsterdam_time}"
            );
        }

        // No system caller leaf on either side of T.
        let operations = n42_node::qmdb_state::gov5_block_operations(
            &output.state,
            &[],
            &*chain.spec,
            block.header().timestamp,
        );
        let mut with_caller = operations.clone();
        n42_node::qmdb_state::with_gov5_prague_system_caller(&mut with_caller);
        assert_eq!(with_caller.len(), operations.len() + 1);
    }
}

/// No block is built before `osakaTime`.
#[test]
#[should_panic(expected = "is before config.osakaTime")]
fn no_block_is_built_before_osaka_time() {
    let mut chain = chain();
    let spec = Arc::make_mut(&mut chain.spec);
    spec.genesis.config.osaka_time = Some(spec.genesis.timestamp + 2);
    build(&chain, &mock_pool());
}

/// The stateless gas checks of the deferred plan are evm2's, before and at
/// `amsterdamTime`: the smallest gas limit it takes and the largest init code.
#[test]
fn the_plan_takes_evm2s_gas_rules_on_both_sides_of_amsterdam_time() {
    use reth_evm::EvmEnv as _;
    const T: u64 = 2_000_000_000;
    let chain = chain_with(T);
    let config = N42EvmConfig::new(chain.spec.clone());
    let sender = senders()[0].1;
    for (timestamp, amsterdam) in [(T - 8, false), (T - 1, false), (T, true), (T + 8, true)] {
        let mut header = chain.spec.genesis_header().clone();
        header.timestamp = timestamp;
        let env = config.evm_env(&header).expect("env");
        assert_eq!(config.amsterdam_execution_active_at(timestamp), amsterdam);
        let (limits, rules) = (
            env.transaction_validation_limits(),
            env.transaction_validation_gas_rules(),
        );
        let verdict = |tx: PlanTx| {
            let header = PlanHeader {
                number: 1,
                gas_limit: 480_000_000,
                base_fee: Some(BASE_FEE),
                chain_id: chain.spec.chain.id(),
                pq_limit: 0,
                amsterdam,
            };
            deferred_tx_plan(header, &[Ok(tx)])
                .map(|_| ())
                .map_err(|refusal| refusal.id)
        };
        let inputs = [
            vec![],
            vec![0; 33],
            vec![7; 64],
            [vec![0; 100], vec![9; 100]].concat(),
            vec![1; 40_000],
        ];
        for (to, input, value, list, auths) in [Some(RECIPIENT), Some(sender), None]
            .into_iter()
            .flat_map(|to| inputs.iter().map(move |input| (to, input)))
            .flat_map(|(to, input)| [U256::ZERO, U256::from(1)].map(|value| (to, input, value)))
            .flat_map(|(to, input, value)| {
                [None, Some((3, 5))].map(|list| (to, input, value, list))
            })
            .flat_map(|(to, input, value, list)| {
                [0, 2].map(|auths| (to, input, value, list, auths))
            })
        {
            let input = Bytes::from(input.clone());
            let (accounts, slots) = list.unwrap_or_default();
            let kind = to.map_or(TxKind::Create, TxKind::Call);
            let gas = rules.calculate(sender, kind, value, &input, accounts, slots, auths);
            let tx = |gas_limit| PlanTx {
                tx_type: if auths > 0 { 4 } else { 2 },
                chain_id: Some(chain.spec.chain.id()),
                sender: Ok(sender),
                nonce: 0,
                gas_limit,
                max_fee_per_gas: BASE_FEE.into(),
                max_priority_fee_per_gas: Some(0),
                to,
                value,
                input: input.clone(),
                access_list: list,
                authorizations: auths,
                authorities: Default::default(),
            };
            let least = gas.intrinsic_gas.max(gas.floor_gas);
            assert_eq!(verdict(tx(least)), Ok(()), "{timestamp} {gas:?}");
            let refused = if gas.intrinsic_gas > least - 1 {
                CheckId::IntrinsicGas
            } else {
                CheckId::FloorGas
            };
            assert_eq!(verdict(tx(least - 1)), Err(refused), "{timestamp} {gas:?}");
        }
        let create = |size: usize, gas_limit| PlanTx {
            tx_type: 2,
            chain_id: Some(chain.spec.chain.id()),
            sender: Ok(sender),
            nonce: 0,
            gas_limit,
            max_fee_per_gas: BASE_FEE.into(),
            max_priority_fee_per_gas: Some(0),
            to: None,
            value: U256::ZERO,
            input: vec![0; size].into(),
            access_list: None,
            authorizations: 0,
            authorities: Default::default(),
        };
        assert_eq!(verdict(create(limits.max_initcode_size, 1 << 24)), Ok(()));
        assert_eq!(
            verdict(create(limits.max_initcode_size + 1, 1 << 24)),
            Err(CheckId::InitcodeSize)
        );
        let above_cap = if amsterdam {
            Ok(())
        } else {
            Err(CheckId::ExecutionGasCap)
        };
        assert_eq!(verdict(create(0, (1 << 24) + 1)), above_cap);

        // The pool's view of a head at this time, one 8 s slot ahead.
        let ahead = config
            .clone()
            .judging_next_block(8)
            .evm_env(&header)
            .expect("env");
        header.timestamp += 8;
        let next = config.evm_env(&header).expect("env");
        assert_eq!(
            ahead.transaction_validation_limits(),
            next.transaction_validation_limits()
        );
        assert_eq!(ahead.spec_id(), next.spec_id());
    }
}
