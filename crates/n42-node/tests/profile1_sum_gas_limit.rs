//! Profile 1: the deferred includability rule (Σ tx gasLimit ≤ block gas
//! limit, gov5 `deferredTxPlan`) against EIP-8037 execution, on three
//! 170M-gas transfers and on a block declaring exactly 480M.
//!
//! Real: the leader's builder `native_payload::default_n42_payload` over
//! `N42EvmConfig` and a reth `Pool` (`best_transactions_with_attributes`);
//! the follower's pre-vote check `n42_node::el::DeferredChecker::check`
//! (the check `RethExecutionLayer::deferred_check` runs before the Round-1
//! vote), with the header and parent result registries it reads; the stock
//! import executor (`BasicBlockExecutor`).
//! Simulated: the provider (reth `MockEthProvider` rebuilt from a state
//! model after each built block), pool maintenance between blocks (the
//! included transactions are removed by hand), the pool's validator
//! (`MockTransactionValidator`) and skip-state-root.

use alloy_consensus::{BlockBody, EMPTY_ROOT_HASH, Header, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use alloy_rpc_types_engine::{ExecutionData, PayloadAttributes};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, Profile1Config, Profile1Header, profile1_chain_spec};
use n42_consensus::ExecutedFields;
use n42_consensus_service::deferred_check::{CheckId, DeferredCheck};
use n42_execution::{N42EvmConfig, N42EvmFactory};
use n42_node::el::DeferredChecker;
use n42_node::native_payload::default_n42_payload;
use n42_node::native_pool::N42PooledTransaction;
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope, Receipt};
use reth_basic_payload_builder::{BuildArguments, PayloadConfig};
use reth_chainspec::ChainSpec;
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_ethereum_primitives::Transaction;
use reth_evm::execute::{BasicBlockExecutor, BlockExecutionOutput, Executor};
use reth_primitives_traits::{RecoveredBlock, SealedBlock, SealedHeader, SignedTransaction};
use reth_provider::{
    StateProviderFactory as _,
    test_utils::{ExtendedAccount, MockEthProvider},
};
use reth_testing_utils::generators::sign_tx_with_key_pair;
use reth_transaction_pool::{
    CoinbaseTipOrdering, Pool, PoolConfig, PoolTransaction, TransactionOrigin, TransactionPool,
    TransactionPoolExt, blobstore::InMemoryBlobStore, noop::MockTransactionValidator,
};
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

const GAS_LIMIT: u64 = 480_000_000;
const RECIPIENT: Address = Address::repeat_byte(0x77);

type TestPool = Pool<
    MockTransactionValidator<N42PooledTransaction>,
    CoinbaseTipOrdering<N42PooledTransaction>,
    InMemoryBlobStore,
>;
type Cached = (BlockExecutionOutput<Receipt>, Vec<Address>);

fn key(seed: u8) -> (Keypair, Address) {
    let secret = keccak256([b"p1-sum-gas-".as_slice(), &[seed]].concat());
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address)
}

/// An account as the tests track it.
#[derive(Clone, Debug, Default)]
struct Acct {
    nonce: u64,
    balance: U256,
    code: Option<Bytes>,
    storage: BTreeMap<B256, U256>,
}

struct Chain {
    spec: Arc<ChainSpec>,
    config: Profile1Config,
    coinbase: Address,
    genesis_header: Profile1Header,
}

fn chain() -> Chain {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    for seed in 1..=4 {
        genesis["alloc"][key(seed).1.to_string()] =
            serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    }
    genesis["alloc"][RECIPIENT.to_string()] = serde_json::json!({ "balance": "0x1" });
    let coinbase = genesis["config"]["hotstuff"]["validators"][0]["address"]
        .as_str()
        .expect("validator")
        .parse()
        .expect("address");
    let (spec, config, genesis_header) =
        profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    assert_eq!(spec.genesis.gas_limit, GAS_LIMIT);
    Chain { spec: Arc::new(spec), config, coinbase, genesis_header }
}

fn genesis_model(spec: &ChainSpec) -> BTreeMap<Address, Acct> {
    spec.genesis
        .alloc
        .iter()
        .map(|(who, account)| {
            (
                *who,
                Acct {
                    nonce: account.nonce.unwrap_or_default(),
                    balance: account.balance,
                    code: account.code.clone(),
                    storage: account
                        .storage
                        .iter()
                        .flatten()
                        .map(|(slot, value)| (*slot, U256::from_be_bytes(value.0)))
                        .collect(),
                },
            )
        })
        .collect()
}

fn apply(model: &mut BTreeMap<Address, Acct>, bundle: &reth_trie_common::bundle_state::BundleState) {
    for (who, account) in &bundle.state {
        let Some(info) = &account.info else {
            model.remove(who);
            continue;
        };
        let entry = model.entry(*who).or_default();
        entry.nonce = info.nonce;
        entry.balance = info.balance;
        if let Some(code) = info.code.clone().or_else(|| bundle.contracts.get(&info.code_hash).cloned())
            && !code.original_bytes().is_empty()
        {
            entry.code = Some(code.original_bytes());
        }
        for (slot, value) in &account.storage {
            entry.storage.insert(B256::from(slot.to_be_bytes::<32>()), value.present_value);
        }
    }
}

fn provider(chain: &Chain, model: &BTreeMap<Address, Acct>, head: &SealedHeader<Header>) -> MockEthProvider<N42Primitives> {
    let provider = MockEthProvider::<N42Primitives>::new().with_chain_spec((*chain.spec).clone());
    for (who, account) in model {
        let mut extended = ExtendedAccount::new(account.nonce, account.balance);
        if let Some(code) = &account.code {
            extended = extended.with_bytecode(code.clone());
        }
        provider.add_account(*who, extended.extend_storage(account.storage.clone()));
    }
    provider.add_block(head.hash(), Block { header: head.header().clone(), body: Default::default() });
    provider
}

fn cache_db(model: &BTreeMap<Address, Acct>) -> CacheDB<EmptyDB> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (who, account) in model {
        let mut info = AccountInfo { balance: account.balance, nonce: account.nonce, ..Default::default() };
        if let Some(code) = &account.code {
            info.code_hash = keccak256(code);
            info.code = Some(Bytecode::new_raw(code.clone()));
        }
        db.insert_account_info(who, info);
        for (slot, value) in &account.storage {
            db.insert_account_storage(who, &U256::from_be_bytes(slot.0), value);
        }
    }
    db
}

fn transfer(spec: &ChainSpec, seed: u8, gas: u64, tip: u128) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce: 0,
            gas_limit: gas,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: tip,
            to: TxKind::Call(RECIPIENT),
            value: U256::from(1),
            access_list: Default::default(),
            input: Bytes::new(),
        }),
    )
    .into()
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

async fn add(pool: &TestPool, tx: &N42TxEnvelope) {
    let recovered = SignedTransaction::try_into_recovered(tx.clone()).expect("recover");
    pool.add_transaction(
        TransactionOrigin::Local,
        N42PooledTransaction::try_from_consensus(recovered).expect("pooled"),
    )
    .await
    .expect("pooled");
}

/// One leader build on `parent` over `model`; returns the block, its
/// execution output and the builder's deferred-includability refusals.
fn build(
    chain: &Chain,
    model: &BTreeMap<Address, Acct>,
    parent: &SealedHeader<Header>,
    pool: &TestPool,
) -> (SealedBlock<Block>, Cached, u64) {
    let provider = provider(chain, model, parent);
    let evm_config =
        N42EvmConfig::with_evm_factory(chain.spec.clone(), N42EvmFactory::with_fast_transfers(false));
    let rewards = [chain.coinbase, chain.config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
        address,
        amount: chain.config.dev_block_reward,
    });
    let attributes = PayloadAttributes {
        timestamp: parent.timestamp + 1,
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
        PayloadConfig::new(Arc::new(parent.clone()), attributes, Default::default()),
        Default::default(),
        None,
    );
    let recorder = DebuggingRecorder::new();
    let payload = metrics::with_local_recorder(&recorder, || {
        default_n42_payload(
            evm_config,
            provider.clone(),
            pool.clone(),
            EthereumBuilderConfig::new().with_gas_limit(GAS_LIMIT).with_skip_state_root(true),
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
    let output = reth_evm::payload_cache::take_payload_execution::<Cached>(&block.hash())
        .expect("the build's execution output");
    (block, output, refused)
}

fn genesis_parent(chain: &Chain) -> SealedHeader<Header> {
    SealedHeader::new(chain.spec.genesis_header().clone(), chain.spec.genesis_hash())
}

/// Block 1 on genesis carrying `txs`, for the stock import.
fn hand_block(chain: &Chain, txs: Vec<N42TxEnvelope>) -> RecoveredBlock<Block> {
    let senders = txs.iter().map(|tx| tx.try_recover().expect("sender")).collect();
    let rewards = [chain.coinbase, chain.config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
        address,
        amount: chain.config.dev_block_reward,
    });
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
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(1),
        ..Default::default()
    };
    RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions: txs,
                ommers: vec![],
                withdrawals: Some(n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("gwei").into()),
            },
        },
        senders,
    )
}

/// The proposal of genesis's child carrying `txs` from another client,
/// its header remembered (admitted) as the follower's proposal path does.
fn proposal(chain: &Chain, txs: &[N42TxEnvelope], salt: u64) -> ExecutionData {
    let genesis_hash = chain.genesis_header.hash();
    let fields = ExecutedFields::carried_by(&chain.genesis_header.header);
    let timestamp = chain.spec.genesis.timestamp + 1 + salt;
    let raw: Vec<Bytes> = txs.iter().map(|tx| tx.encoded_2718().into()).collect();
    // The header commits to the body (`tx_root`) and to this chain's rewards
    // for the block (`rewards_root`), as the binding stage requires.
    let rewards = [chain.coinbase, chain.config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
        address,
        amount: chain.config.dev_block_reward,
    });
    let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("gwei");
    let transactions_root =
        alloy_consensus::proofs::ordered_trie_root_with_encoder(&raw, |tx, buf| buf.extend_from_slice(tx));
    let header = Profile1Header {
        header: Header {
            parent_hash: genesis_hash,
            beneficiary: chain.coinbase,
            transactions_root,
            withdrawals_root: Some(n42_consensus::gov5_native_rewards_root(&rewards)),
            state_root: fields.state_root,
            receipts_root: fields.receipts_root,
            logs_bloom: fields.logs_bloom,
            gas_used: fields.gas_used,
            requests_hash: Some(fields.requests_hash),
            number: 1,
            gas_limit: GAS_LIMIT,
            timestamp,
            base_fee_per_gas: Some(875_000_000),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: Some(1),
            ommers_hash: B256::ZERO,
            extra_data: n42_chainspec::profile1::profile1_extra(1, &[]),
            ..Default::default()
        },
        mobile_registry_root: B256::ZERO,
    };
    let hash = n42_consensus::remember_gov5_native_header(&header.encode());
    engine_payload(hash, &header.header, &raw, Some(withdrawals))
}

/// The Engine payload of the admitted `header` carrying `raw`, as the
/// network layer builds it (`ExecutionData::from_block_unchecked`: a V3
/// payload with the Cancun and Prague sidecar, the versioned hashes of the
/// transactions included). A body that does not decode is put in as is.
fn engine_payload(
    hash: B256,
    header: &Header,
    raw: &[Bytes],
    withdrawals: Option<Vec<alloy_eips::eip4895::Withdrawal>>,
) -> ExecutionData {
    use alloy_eips::Decodable2718 as _;
    let decoded: Result<Vec<N42TxEnvelope>, _> = raw
        .iter()
        .map(|tx| N42TxEnvelope::decode_2718_exact(tx.as_ref()))
        .collect();
    let block = alloy_consensus::Block::<N42TxEnvelope> {
        header: header.clone(),
        body: alloy_consensus::BlockBody {
            transactions: decoded.clone().unwrap_or_default(),
            ommers: Vec::new(),
            withdrawals: withdrawals.map(Into::into),
        },
    };
    let mut data = ExecutionData::from_block_unchecked(hash, &block);
    if decoded.is_err() {
        data.payload.as_v1_mut().transactions = raw.to_vec();
    }
    data
}

/// 1. Leader: three 170M transfers; 2 in block 1, the 3rd in block 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leader_packs_two_170m_transfers_then_the_third() {
    let chain = chain();
    let txs: Vec<_> = (1..=3).map(|seed| transfer(&chain.spec, seed, 170_000_000, 1_000_000_000)).collect();
    let pool = pool();
    for tx in &txs {
        add(&pool, tx).await;
    }
    let mut model = genesis_model(&chain.spec);
    let (first, output, refused) = build(&chain, &model, &genesis_parent(&chain), &pool);
    let in_first: Vec<_> = first.body().transactions.iter().map(|tx| *tx.hash()).collect();
    let third = txs.iter().map(|tx| *tx.hash()).find(|hash| !in_first.contains(hash)).expect("one left");
    println!(
        "block 1: {} txs, gasUsed {}, receipt cumulative {}, refusals {refused}; 3rd {third} in pool: {}",
        in_first.len(),
        first.header().gas_used,
        output.0.result.receipts.last().map(|r| r.cumulative_gas_used).unwrap_or_default(),
        pool.contains(&third)
    );
    assert_eq!(in_first.len(), 2);
    assert!(pool.contains(&third));
    assert_eq!(refused, 1);

    // Pool maintenance (simulated): the included transactions leave.
    pool.remove_transactions(in_first.clone());
    apply(&mut model, &output.0.state);
    let (second, _, refused) = build(&chain, &model, first.sealed_header(), &pool);
    let in_second: Vec<_> = second.body().transactions.iter().map(|tx| *tx.hash()).collect();
    println!(
        "block 2 (parent {}): {:?}, gasUsed {}, refusals {refused}",
        second.header().parent_hash,
        in_second,
        second.header().gas_used
    );
    assert_eq!(second.header().parent_hash, first.hash());
    assert_eq!(in_second, vec![third]);
}

/// 2 and 3. A hand-built 3×170M block: the follower's pre-vote check, and
/// the stock import.
#[test]
fn follower_refuses_three_170m_transfers_but_imports_them() {
    let chain = chain();
    let txs: Vec<_> = (1..=3).map(|seed| transfer(&chain.spec, seed, 170_000_000, 1_000_000_000)).collect();
    let model = genesis_model(&chain.spec);
    let genesis_hash = chain.genesis_header.hash();
    assert_eq!(genesis_hash, chain.spec.genesis_hash());
    n42_consensus::remember_gov5_native_header(&chain.genesis_header.encode());
    let state = provider(&chain, &model, &genesis_parent(&chain));
    let checker = DeferredChecker::new(chain.spec.clone(), move |hash| state.state_by_block_hash(hash).ok());

    // Before this node has filed genesis's result: not decidable (only when
    // this test runs first in the process; the registry is global).
    let payload = proposal(&chain, &txs, 0);
    if n42_consensus::executed_fields(&genesis_hash).is_none() {
        let early = checker.check(&payload);
        println!("check before the parent's result is filed: {early:?}");
        assert!(matches!(early, DeferredCheck::Retry(_)));
    }

    let _ = n42_consensus::remember_executed_fields(
        genesis_hash,
        ExecutedFields::carried_by(&chain.genesis_header.header),
    );
    let verdict = checker.check(&payload);
    println!("check of the 3x170M block: {verdict:?}");
    assert_eq!(
        verdict,
        DeferredCheck::Refused("block_gas: block 1: gas limits sum to 510000000, above 480000000".into())
    );
    assert_eq!(verdict.check_id(), Some(CheckId::BlockGas));
    // Again (a re-delivery): the same verdict.
    assert_eq!(checker.check(&payload), verdict);
    // Two of them pass.
    let two = checker.check(&proposal(&chain, &txs[..2], 1));
    println!("check of 2x170M: {two:?}");
    assert_eq!(two, DeferredCheck::Checked);

    // 3. The stock import of the same three transactions.
    let block = hand_block(&chain, txs);
    let evm_config = N42EvmConfig::new(chain.spec.clone());
    let output = BasicBlockExecutor::new(evm_config, cache_db(&model)).execute(&block);
    match &output {
        Ok(output) => println!(
            "import of 3x170M: ok, gasUsed {}, statuses {:?}",
            output.result.gas_used,
            output.result.receipts.iter().map(|r| r.success).collect::<Vec<_>>()
        ),
        Err(e) => println!("import of 3x170M: {e}"),
    }
    let output = output.expect("the stock executor imports it");
    assert!(output.result.receipts.iter().all(|r| r.success));
}

/// 4. A 480M transfer and two 21,000 transfers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exactly_480m_declared() {
    let chain = chain();
    let big = transfer(&chain.spec, 4, GAS_LIMIT, 1_500_000_000);
    let small: Vec<_> = (1..=2).map(|seed| transfer(&chain.spec, seed, 21_000, 1_000_000_000)).collect();
    let model = genesis_model(&chain.spec);

    // (a) The 480M one pays the higher tip: it goes first.
    let pool_a = pool();
    add(&pool_a, &big).await;
    for tx in &small {
        add(&pool_a, tx).await;
    }
    let (first, output, refused) = build(&chain, &model, &genesis_parent(&chain), &pool_a);
    let hashes: Vec<_> = first.body().transactions.iter().map(|tx| *tx.hash()).collect();
    println!("480M first: block 1 {hashes:?} (refusals {refused}), gasUsed {}", first.header().gas_used);
    assert_eq!(hashes, vec![*big.hash()]);
    pool_a.remove_transactions(hashes);
    let mut next_model = model.clone();
    apply(&mut next_model, &output.0.state);
    let (second, _, _) = build(&chain, &next_model, first.sealed_header(), &pool_a);
    let next: Vec<_> = second.body().transactions.iter().map(|tx| *tx.hash()).collect();
    println!("480M first: block 2 {next:?}");
    assert_eq!(next.len(), 2);

    // (b) The 480M one pays less: the small ones go first and it waits.
    let low = transfer(&chain.spec, 4, GAS_LIMIT, 500_000_000);
    let pool_b = pool();
    add(&pool_b, &low).await;
    for tx in &small {
        add(&pool_b, tx).await;
    }
    let (first_b, _, refused_b) = build(&chain, &model, &genesis_parent(&chain), &pool_b);
    let hashes_b: Vec<_> = first_b.body().transactions.iter().map(|tx| *tx.hash()).collect();
    println!("480M last: block 1 {} txs (refusals {refused_b}), 480M in pool {}", hashes_b.len(), pool_b.contains(low.hash()));
    assert_eq!(hashes_b.len(), 2);
    assert!(!hashes_b.contains(low.hash()));

    // The follower's plan on exactly 480M declared.
    n42_consensus::remember_gov5_native_header(&chain.genesis_header.encode());
    let _ = n42_consensus::remember_executed_fields(
        chain.genesis_header.hash(),
        ExecutedFields::carried_by(&chain.genesis_header.header),
    );
    let state = provider(&chain, &model, &genesis_parent(&chain));
    let checker = DeferredChecker::new(chain.spec.clone(), move |hash| state.state_by_block_hash(hash).ok());
    let alone = checker.check(&proposal(&chain, std::slice::from_ref(&big), 10));
    let with_small = checker.check(&proposal(&chain, &[big.clone(), small[0].clone()], 11));
    println!("plan: 480M alone {alone:?}; 480M + 21000 {with_small:?}");
    assert_eq!(alone, DeferredCheck::Checked);
    assert_eq!(with_small.check_id(), Some(CheckId::BlockGas), "{with_small:?}");
}
