//! Profile 1: the final includability rule (n42-rs
//! `docs/P1_INCLUDABILITY_DRAFT.md`, rule content final 2026-12-01) through
//! the node's real pre-vote check, `n42_node::el::DeferredChecker::check`,
//! and against the stock import (`BasicBlockExecutor` over `N42EvmConfig`).
//!
//! - `vectors_through_the_node_check`: n42-rs's 74 vectors, each as a
//!   proposal whose header commits to its transactions and rewards, with the
//!   vector's parent state; outcome and check id compared.
//! - `gov5_shape_*`: gov5's five must-refuse shapes (ported from
//!   `test/includability-soundness`, devlog-226): each block fails the
//!   import and is now Refused with the draft's id; each control is Checked
//!   and imports.
//! - `gas_boundaries_*`: every gas number of the check at its boundary,
//!   executed by `N42EvmConfig`: the check and the import agree on both
//!   sides.
//! - `verdict_does_not_depend_on_arrival_order`: the same blocks checked
//!   before and after the block's own result is filed.
//! - `binding_*`: `tx_root` and `rewards_root`.
//! - `r5_vectors_through_the_vote_path`: n42-rs's round-5 vectors (171,
//!   stage H included) along the follower's vote path: the wire decode, the
//!   header gate's form and link checks and `DeferredChecker::check`.
//! - `builder_*`: the leader's builder on the shapes; its block passes the
//!   check and imports (builder = check).
//!
//! Simulated: the provider (reth `MockEthProvider` holding the parent
//! state), the pool's validator, skip-state-root.

use alloy_consensus::{BlockBody, EMPTY_ROOT_HASH, Header, TxEip1559, TxEip7702, TxLegacy};
use alloy_eips::eip2718::Encodable2718;
use alloy_eips::eip2930::{AccessList, AccessListItem};
use alloy_eips::eip4895::Withdrawal;
use alloy_eips::eip7702::{Authorization, SignedAuthorization};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use alloy_rpc_types_engine::{ExecutionData, PayloadAttributes};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_chainspec::profile1::{
    PROFILE1_REQUESTS_HASH, Profile1Config, Profile1Header, profile1_chain_spec,
};
use n42_consensus::ExecutedFields;
use n42_consensus_service::deferred_check::{CheckId, DeferredCheck};
use n42_execution::{N42EvmConfig, N42EvmFactory};
use n42_node::el::DeferredChecker;
use n42_node::native_payload::{AuthorityDeferrals, authority_deferrals, default_n42_payload};
use n42_node::native_pool::N42PooledTransaction;
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope, Receipt};
use reth_basic_payload_builder::{BuildArguments, PayloadConfig};
use reth_chainspec::ChainSpec;
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_ethereum_primitives::Transaction;
use reth_evm::execute::{BasicBlockExecutor, BlockExecutionOutput, Executor};
use reth_primitives_traits::{
    RecoveredBlock, SealedBlock, SealedHeader, SignedTransaction, crypto::secp256k1::sign_message,
};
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
use sha2::Digest as _;
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

const GAS_LIMIT: u64 = 480_000_000;
const BASE_FEE: u64 = 875_000_000;
const FEE_CAP: u128 = 2_000_000_000;
const TIP: u128 = 1_000_000_000;
const ETH: u64 = 1_000_000_000_000_000_000;
/// An existing account every spender pays.
const RECIPIENT: Address = Address::repeat_byte(0x77);
/// A contract whose code is `PUSH1 0 PUSH1 0 REVERT`.
const REVERTER: Address = Address::repeat_byte(0x66);
const VECTORS_SHA256: &str = "33f7bec5ecc86989cce3cc5875e66993cb3d815bd3487b5bf12299a5391229ec";

/// Funded at genesis.
const PAYER: u8 = 1;
const SPONSOR: u8 = 2;
const AUTHORITY: u8 = 3;
/// Funded and already delegated (EIP-7702) to `REVERTER` at genesis.
const DELEGATED: u8 = 4;
/// In the genesis alloc with 1 wei.
const PAYEE: u8 = 5;
/// Funded at genesis: a type-4 payer.
const T4_PAYER: u8 = 6;
/// Not in the genesis alloc.
const FRESH: u8 = 10;
const FRESH_2: u8 = 11;
const FRESH_3: u8 = 12;

type TestPool = Pool<
    MockTransactionValidator<N42PooledTransaction>,
    CoinbaseTipOrdering<N42PooledTransaction>,
    InMemoryBlobStore,
>;
type Cached = (BlockExecutionOutput<Receipt>, Vec<Address>);

/// A distinct timestamp offset per proposal: the header registry is per
/// process and the tests run in parallel.
static SALT: AtomicU64 = AtomicU64::new(1);

fn salt() -> u64 {
    SALT.fetch_add(1, Ordering::Relaxed)
}

fn key(seed: u8) -> (Keypair, Address, B256) {
    let secret = keccak256([b"p1-incl-sound-".as_slice(), &[seed]].concat());
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address, secret)
}

fn addr(seed: u8) -> Address {
    key(seed).1
}

fn delegation(to: Address) -> Bytes {
    [&[0xef, 0x01, 0x00][..], to.as_slice()].concat().into()
}

#[derive(Clone, Debug, Default)]
struct Acct {
    nonce: u64,
    balance: U256,
    code: Option<Bytes>,
    storage: BTreeMap<B256, U256>,
}

type Model = BTreeMap<Address, Acct>;

struct Chain {
    spec: Arc<ChainSpec>,
    config: Profile1Config,
    coinbase: Address,
    genesis_header: Profile1Header,
}

fn chain() -> Chain {
    let chain = chain_with(|_| {});
    assert_eq!(chain.config.gas_limit, GAS_LIMIT);
    chain
}

/// [`chain`] with its genesis changed by `edit`.
fn chain_with(edit: impl FnOnce(&mut Value)) -> Chain {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    for seed in [PAYER, SPONSOR, AUTHORITY, T4_PAYER] {
        genesis["alloc"][addr(seed).to_string()] =
            serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    }
    genesis["alloc"][addr(DELEGATED).to_string()] = serde_json::json!({
        "balance": "0x56bc75e2d63100000",
        "code": delegation(REVERTER).to_string(),
    });
    genesis["alloc"][RECIPIENT.to_string()] = serde_json::json!({ "balance": "0x1" });
    genesis["alloc"][addr(PAYEE).to_string()] = serde_json::json!({ "balance": "0x1" });
    genesis["alloc"][REVERTER.to_string()] =
        serde_json::json!({ "balance": "0x0", "code": "0x60006000fd" });
    edit(&mut genesis);
    let coinbase = genesis["config"]["hotstuff"]["validators"][0]["address"]
        .as_str()
        .expect("validator")
        .parse()
        .expect("address");
    let (spec, config, genesis_header) =
        profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    assert_eq!(spec.genesis.gas_limit, config.gas_limit);
    Chain {
        spec: Arc::new(spec),
        config,
        coinbase,
        genesis_header,
    }
}

/// The base fee of block 1: an eighth under the empty genesis block's.
fn base_fee(chain: &Chain) -> u64 {
    let genesis = chain.spec.genesis_header().base_fee_per_gas.unwrap();
    genesis - genesis / 8
}

fn genesis_model(spec: &ChainSpec) -> Model {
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

fn provider(
    chain: &Chain,
    model: &Model,
    head: &SealedHeader<Header>,
) -> MockEthProvider<N42Primitives> {
    let provider = MockEthProvider::<N42Primitives>::new().with_chain_spec((*chain.spec).clone());
    for (who, account) in model {
        let mut extended = ExtendedAccount::new(account.nonce, account.balance);
        if let Some(code) = &account.code {
            extended = extended.with_bytecode(code.clone());
        }
        provider.add_account(*who, extended.extend_storage(account.storage.clone()));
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

fn cache_db(model: &Model) -> CacheDB<EmptyDB> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (who, account) in model {
        let mut info = AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            ..Default::default()
        };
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

#[allow(clippy::too_many_arguments)]
fn tx1559(
    spec: &ChainSpec,
    seed: u8,
    nonce: u64,
    to: TxKind,
    value: U256,
    gas: u64,
    input: Bytes,
    access_list: AccessList,
) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit: gas,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: TIP,
            to,
            value,
            access_list,
            input,
        }),
    )
    .into()
}

fn send(
    spec: &ChainSpec,
    seed: u8,
    nonce: u64,
    to: Address,
    value: U256,
    gas: u64,
) -> N42TxEnvelope {
    tx1559(
        spec,
        seed,
        nonce,
        TxKind::Call(to),
        value,
        gas,
        Bytes::new(),
        Default::default(),
    )
}

fn authorize(spec: &ChainSpec, seed: u8, delegate: Address, nonce: u64) -> SignedAuthorization {
    let auth = Authorization {
        chain_id: U256::from(spec.chain.id()),
        address: delegate,
        nonce,
    };
    let signature = sign_message(key(seed).2, auth.signature_hash()).expect("sign");
    auth.into_signed(signature)
}

/// A type-4 transaction from `seed`.
#[allow(clippy::too_many_arguments)]
fn type4(
    spec: &ChainSpec,
    seed: u8,
    nonce: u64,
    to: Address,
    value: U256,
    gas: u64,
    auths: Vec<SignedAuthorization>,
) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip7702(TxEip7702 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit: gas,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: TIP,
            to,
            value,
            access_list: Default::default(),
            authorization_list: auths,
            input: Bytes::new(),
        }),
    )
    .into()
}

/// `SPONSOR`'s type-4 transaction (nonce 0) carrying `auths`, a zero-value
/// call to `RECIPIENT`.
fn set_code(spec: &ChainSpec, auths: Vec<SignedAuthorization>) -> N42TxEnvelope {
    type4(spec, SPONSOR, 0, RECIPIENT, U256::ZERO, 500_000, auths)
}

/// A zero-value call from `seed` with `len` non-zero calldata bytes.
fn calldata_tx(spec: &ChainSpec, seed: u8, len: usize, gas: u64) -> N42TxEnvelope {
    tx1559(
        spec,
        seed,
        0,
        TxKind::Call(RECIPIENT),
        U256::ZERO,
        gas,
        vec![0xff; len].into(),
        Default::default(),
    )
}

/// The rewards this chain pays at every block (A8): `devBlockReward` to
/// the coinbase and to the faucet.
fn rewards(chain: &Chain) -> Vec<Withdrawal> {
    let rewards = [chain.coinbase, chain.config.dev_faucet_address].map(|address| {
        n42_consensus::Gov5Reward {
            address,
            amount: chain.config.dev_block_reward,
        }
    });
    n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("gwei")
}

/// Block 1 on genesis carrying `txs`, for the stock import.
fn hand_block(chain: &Chain, txs: Vec<N42TxEnvelope>) -> RecoveredBlock<Block> {
    let senders = txs
        .iter()
        .map(|tx| tx.try_recover().expect("sender"))
        .collect();
    let header = Header {
        number: 1,
        timestamp: chain.spec.genesis.timestamp + 1,
        parent_hash: chain.spec.genesis_hash(),
        beneficiary: chain.coinbase,
        gas_limit: chain.config.gas_limit,
        base_fee_per_gas: Some(base_fee(chain)),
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
                withdrawals: Some(rewards(chain).into()),
            },
        },
        senders,
    )
}

/// How a test proposal departs from a well-formed one.
#[derive(Clone, Copy, Default)]
struct Shape {
    /// The header commits to another transaction list.
    other_tx_root: bool,
    /// The header and the payload carry rewards other than this node's.
    other_rewards: bool,
    /// The header commits to this node's rewards, the payload carries none.
    payload_without_rewards: bool,
    base_fee: Option<u64>,
    /// The payload is built from a copy of the admitted header changed by
    /// this (the voted hash stays the admitted header's).
    tamper: Option<fn(&mut Header)>,
    /// The admitted header's `parentBeaconBlockRoot` (zero otherwise).
    parent_beacon_root: Option<B256>,
}

/// The proposal of genesis's child carrying `raw` transactions, its header
/// admitted as the follower's proposal path does. The header commits to the
/// transactions and to this chain's rewards.
fn proposal(chain: &Chain, raw: &[Bytes], shape: Shape) -> ExecutionData {
    let genesis_hash = chain.genesis_header.hash();
    let fields = ExecutedFields::carried_by(&chain.genesis_header.header);
    let timestamp = chain.spec.genesis.timestamp + 1 + salt();
    let base_fee = shape.base_fee.unwrap_or(base_fee(chain));
    let mut transactions_root =
        alloy_consensus::proofs::ordered_trie_root_with_encoder(raw, |tx, buf| {
            buf.extend_from_slice(tx)
        });
    if shape.other_tx_root {
        transactions_root =
            alloy_consensus::proofs::ordered_trie_root_with_encoder(&raw[1..], |tx, buf| {
                buf.extend_from_slice(tx)
            });
    }
    let mut withdrawals = rewards(chain);
    if shape.other_rewards {
        withdrawals[0].amount += 1;
    }
    let withdrawals_root = n42_consensus::gov5_native_rewards_root(
        &n42_consensus::gov5_withdrawals_to_rewards(&withdrawals),
    );
    let header = Profile1Header {
        header: Header {
            parent_hash: genesis_hash,
            beneficiary: chain.coinbase,
            transactions_root,
            withdrawals_root: Some(withdrawals_root),
            state_root: fields.state_root,
            receipts_root: fields.receipts_root,
            logs_bloom: fields.logs_bloom,
            gas_used: fields.gas_used,
            requests_hash: Some(fields.requests_hash),
            number: 1,
            gas_limit: chain.config.gas_limit,
            timestamp,
            base_fee_per_gas: Some(base_fee),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(shape.parent_beacon_root.unwrap_or_default()),
            slot_number: Some(1),
            ommers_hash: B256::ZERO,
            extra_data: n42_chainspec::profile1::profile1_extra(1, &[]),
            ..Default::default()
        },
        mobile_registry_root: B256::ZERO,
    };
    let hash = n42_consensus::remember_gov5_native_header(&header.encode());
    let mut body_header = header.header.clone();
    if let Some(tamper) = shape.tamper {
        tamper(&mut body_header);
    }
    engine_payload(
        hash,
        &body_header,
        raw,
        (!shape.payload_without_rewards).then_some(withdrawals),
    )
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

fn encode(txs: &[N42TxEnvelope]) -> Vec<Bytes> {
    txs.iter().map(|tx| tx.encoded_2718().into()).collect()
}

/// A checker over `model` as the parent post-state.
fn checker(chain: &Chain, model: &Model) -> DeferredChecker {
    n42_consensus::remember_gov5_native_header(&chain.genesis_header.encode());
    let _ = n42_consensus::remember_executed_fields(
        chain.genesis_header.hash(),
        ExecutedFields::carried_by(&chain.genesis_header.header),
    );
    let genesis = SealedHeader::new(
        chain.spec.genesis_header().clone(),
        chain.spec.genesis_hash(),
    );
    let state = provider(chain, model, &genesis);
    DeferredChecker::new(chain.spec.clone(), move |hash| {
        state.state_by_block_hash(hash).ok()
    })
}

/// The follower's pre-vote verdict on genesis's child carrying `txs`.
fn verdict(chain: &Chain, txs: &[N42TxEnvelope]) -> DeferredCheck {
    checker(chain, &genesis_model(&chain.spec)).check(&proposal(
        chain,
        &encode(txs),
        Shape::default(),
    ))
}

fn refused(check: &DeferredCheck) -> Option<CheckId> {
    check.check_id()
}

/// The stock import of block 1 carrying `txs`.
fn import(chain: &Chain, txs: &[N42TxEnvelope]) -> Result<BlockExecutionOutput<Receipt>, String> {
    let evm_config = N42EvmConfig::with_evm_factory(
        chain.spec.clone(),
        N42EvmFactory::with_fast_transfers(false),
    );
    BasicBlockExecutor::new(evm_config, cache_db(&genesis_model(&chain.spec)))
        .execute(&hand_block(chain, txs.to_vec()))
        .map_err(|error| error.to_string())
}

fn report(
    case: &str,
    check: &DeferredCheck,
    import: &Result<BlockExecutionOutput<Receipt>, String>,
) {
    match import {
        Ok(_) => println!("[{case}] check: {check:?}; import: OK"),
        Err(error) => println!("[{case}] check: {check:?}; import: {error}"),
    }
}

/// A shape: the import fails, the check refuses it with `id`.
fn assert_refused(chain: &Chain, name: &str, txs: &[N42TxEnvelope], id: CheckId) {
    let check = verdict(chain, txs);
    let result = import(chain, txs);
    report(name, &check, &result);
    assert!(result.is_err(), "{name}: the import refuses the block");
    assert_eq!(refused(&check), Some(id), "{name}: {check:?}");
}

/// A control: Checked, and the import succeeds.
fn assert_control(chain: &Chain, name: &str, txs: &[N42TxEnvelope]) {
    let check = verdict(chain, txs);
    let result = import(chain, txs);
    report(name, &check, &result);
    assert_eq!(check, DeferredCheck::Checked, "{name}");
    result.unwrap_or_else(|error| panic!("{name}: {error}"));
}

// ---------------------------------------------------------------- vectors

fn vector_file() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-consensus-service/testdata/p1_includability/p1_includability_vectors.json");
    let raw = std::fs::read(path).expect("the vector file");
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
        VECTORS_SHA256
    );
    serde_json::from_slice(&raw).expect("json")
}

/// n42-rs's 74 vectors through `DeferredChecker::check`: each vector's
/// parent state is the provider's, its transactions the payload's, its base
/// fee the header's.
#[test]
fn vectors_through_the_node_check() {
    let chain = chain();
    let file = vector_file();
    assert_eq!(
        file["chain"]["chainId"].as_u64(),
        Some(chain.spec.chain.id())
    );
    let vectors = file["vectors"].as_array().expect("vectors");
    let (mut passed, mut mismatches) = (0, Vec::new());
    for vector in vectors {
        let name = vector["name"].as_str().expect("name");
        let model: Model = vector["parentState"]
            .as_object()
            .expect("state")
            .iter()
            .map(|(address, account)| {
                let u = |field: &str| -> U256 {
                    account[field].as_str().expect("hex").parse().expect("u256")
                };
                let code: Bytes = account["code"]
                    .as_str()
                    .unwrap_or("0x")
                    .parse()
                    .expect("code");
                (
                    address.parse().expect("address"),
                    Acct {
                        nonce: u("nonce").to(),
                        balance: u("balance"),
                        code: (!code.is_empty()).then_some(code),
                        storage: Default::default(),
                    },
                )
            })
            .collect();
        let raw: Vec<Bytes> = vector["transactions"]
            .as_array()
            .expect("txs")
            .iter()
            .map(|tx| tx.as_str().expect("hex").parse().expect("bytes"))
            .collect();
        assert_eq!(vector["header"]["gasLimit"].as_u64(), Some(GAS_LIMIT));
        let shape = Shape {
            base_fee: vector["header"]["baseFeePerGas"].as_u64(),
            ..Default::default()
        };
        let check = checker(&chain, &model).check(&proposal(&chain, &raw, shape));
        let want = match vector["expected"]["result"].as_str() {
            Some("accept") => None,
            _ => Some(
                vector["expected"]["check"]
                    .as_str()
                    .expect("check")
                    .to_string(),
            ),
        };
        let got = match &check {
            DeferredCheck::Checked => None,
            DeferredCheck::Refused(_) => Some(
                check
                    .check_id()
                    .map_or("(no id)", CheckId::as_str)
                    .to_string(),
            ),
            other => Some(format!("{other:?}")),
        };
        if got == want {
            passed += 1;
        } else {
            mismatches.push(format!(
                "{name}: vector {want:?}, DeferredChecker {got:?} ({check:?})"
            ));
        }
    }
    println!(
        "DeferredChecker: {passed} of {} vectors agree",
        vectors.len()
    );
    for mismatch in &mismatches {
        println!("MISMATCH {mismatch}");
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

// ------------------------------------------------------- gov5's five shapes

/// Shape 1: a credit to a fresh account at 21,000 gas (EIP-8037 state gas
/// halts it; the value never arrives), the fresh account spends it; and the
/// cascade through a second fresh account.
#[test]
fn gov5_shape1_credit_to_fresh_account() {
    let chain = chain();
    let value = U256::from(ETH);
    for payer_gas in [21_000u64, 100_000] {
        let txs = [
            send(&chain.spec, PAYER, 0, addr(FRESH), value, payer_gas),
            send(
                &chain.spec,
                FRESH,
                0,
                RECIPIENT,
                value / U256::from(2),
                21_000,
            ),
        ];
        assert_refused(
            &chain,
            &format!("shape 1 payer gas {payer_gas}"),
            &txs,
            CheckId::Balance,
        );
    }
    let cascade = [
        send(&chain.spec, PAYER, 0, addr(FRESH), value, 21_000),
        send(
            &chain.spec,
            FRESH,
            0,
            addr(FRESH_2),
            value / U256::from(2),
            300_000,
        ),
        send(
            &chain.spec,
            FRESH_2,
            0,
            RECIPIENT,
            value / U256::from(4),
            21_000,
        ),
    ];
    assert_refused(&chain, "shape 1 cascade", &cascade, CheckId::Balance);
    // Control: the spender is funded at the parent; the payment to it does
    // not count either way.
    let control = [
        send(&chain.spec, PAYER, 0, addr(AUTHORITY), value, 21_000),
        send(
            &chain.spec,
            AUTHORITY,
            0,
            RECIPIENT,
            value / U256::from(2),
            21_000,
        ),
    ];
    assert_control(&chain, "shape 1 control", &control);
    // Paying a fresh account that does not spend stays includable.
    assert_control(
        &chain,
        "shape 1 payment alone",
        &[send(&chain.spec, PAYER, 0, addr(FRESH), value, 300_000)],
    );
}

/// Shape 2: a credit from a type-4 payer whose gas covers the intrinsic
/// gas but not the authorization's runtime charge (an out-of-gas halt).
#[test]
fn gov5_shape2_credit_from_underfunded_type4() {
    let chain = chain();
    let value = U256::from(ETH);
    let intrinsic = 12_000 + 3_000 + 6_000 + 7_816;
    for authority in [AUTHORITY, FRESH_3] {
        let txs = [
            type4(
                &chain.spec,
                T4_PAYER,
                0,
                addr(PAYEE),
                value,
                intrinsic,
                vec![authorize(&chain.spec, authority, REVERTER, 0)],
            ),
            send(
                &chain.spec,
                PAYEE,
                0,
                RECIPIENT,
                value / U256::from(2),
                21_000,
            ),
        ];
        assert_refused(&chain, "shape 2", &txs, CheckId::Balance);
    }
    // Control: the type-4 payer budgets the authorization; nobody spends
    // the payment.
    let control = [type4(
        &chain.spec,
        T4_PAYER,
        0,
        addr(PAYEE),
        value,
        500_000,
        vec![authorize(&chain.spec, AUTHORITY, REVERTER, 0)],
    )];
    assert_control(&chain, "shape 2 control", &control);
}

/// Shape 3: the payee is delegated to reverting code in the block, the
/// payment reverts, the payee spends.
#[test]
fn gov5_shape3_credit_to_payee_delegated_in_block() {
    let chain = chain();
    let value = U256::from(ETH);
    for nonce in [0, 1] {
        let txs = [
            set_code(
                &chain.spec,
                vec![authorize(&chain.spec, FRESH_2, REVERTER, 0)],
            ),
            send(&chain.spec, PAYER, 0, addr(FRESH_2), value, 100_000),
            send(
                &chain.spec,
                FRESH_2,
                nonce,
                RECIPIENT,
                value / U256::from(2),
                21_000,
            ),
        ];
        assert_refused(
            &chain,
            &format!("shape 3 payee nonce {nonce}"),
            &txs,
            CheckId::AuthorityIsSender,
        );
    }
    // A payee delegated at the parent cannot send at all.
    let txs = [
        send(&chain.spec, PAYER, 0, addr(DELEGATED), value, 100_000),
        send(
            &chain.spec,
            DELEGATED,
            0,
            RECIPIENT,
            value / U256::from(2),
            21_000,
        ),
    ];
    let check = verdict(&chain, &txs);
    assert_eq!(refused(&check), Some(CheckId::SenderCode), "{check:?}");
    // Control: the delegation and the payment, without the payee spending.
    let control = [
        set_code(
            &chain.spec,
            vec![authorize(&chain.spec, FRESH_2, REVERTER, 0)],
        ),
        send(&chain.spec, PAYER, 0, addr(FRESH_2), value, 100_000),
    ];
    assert_control(&chain, "shape 3 control", &control);
}

/// Shape 4: an authority that also sends, in either order, and the
/// self-sponsored authorization.
#[test]
fn gov5_shape4_authority_is_sender() {
    let chain = chain();
    let auth = |nonce| authorize(&chain.spec, AUTHORITY, REVERTER, nonce);
    let own = |nonce| {
        send(
            &chain.spec,
            AUTHORITY,
            nonce,
            RECIPIENT,
            U256::from(1),
            21_000,
        )
    };
    // Authorization first, the authority's own transaction at its parent
    // nonce: the import fails (the nonce was bumped).
    assert_refused(
        &chain,
        "shape 4 auth then sender",
        &[set_code(&chain.spec, vec![auth(0)]), own(0)],
        CheckId::AuthorityIsSender,
    );
    // The orders execution survives are refused all the same.
    for (name, txs) in [
        (
            "shape 4 sender then auth",
            vec![own(0), set_code(&chain.spec, vec![auth(0)])],
        ),
        (
            "shape 4 auth then sender nonce 1",
            vec![set_code(&chain.spec, vec![auth(0)]), own(1)],
        ),
        (
            "shape 4 sender then auth nonce 1",
            vec![own(0), set_code(&chain.spec, vec![auth(1)])],
        ),
    ] {
        let check = verdict(&chain, &txs);
        report(name, &check, &import(&chain, &txs));
        assert_eq!(refused(&check), Some(CheckId::AuthorityIsSender), "{name}");
    }
    // Self-sponsored: the sender authorizes itself (nonce + 1), then sends.
    let self_auth = authorize(&chain.spec, SPONSOR, REVERTER, 1);
    let txs = [
        set_code(&chain.spec, vec![self_auth.clone()]),
        send(&chain.spec, SPONSOR, 1, RECIPIENT, U256::from(1), 21_000),
    ];
    assert_refused(
        &chain,
        "shape 4 self-sponsored",
        &txs,
        CheckId::AuthorityIsSender,
    );
    let check = verdict(&chain, &txs[..1]);
    assert_eq!(
        refused(&check),
        Some(CheckId::AuthorityIsSender),
        "self-sponsored alone: {check:?}"
    );
    // Control: a relayed authorization of an authority that sends nothing.
    assert_control(
        &chain,
        "shape 4 control",
        &[set_code(&chain.spec, vec![auth(0)])],
    );
}

/// Shape 5: the calldata floor (EIP-7623 / EIP-7976) and the 2^24 cap on
/// it (EIP-8037).
#[test]
fn gov5_shape5_calldata_floor() {
    let chain = chain();
    let len = 10_000;
    let intrinsic = 12_000 + 3_000 + 16 * len as u64;
    assert_refused(
        &chain,
        "shape 5 gas between intrinsic and floor",
        &[calldata_tx(&chain.spec, PAYER, len, intrinsic)],
        CheckId::FloorGas,
    );
    for gas in [40_000_000, 1u64 << 24] {
        let check_id = if gas > 1 << 24 {
            CheckId::ExecutionGasCap
        } else {
            CheckId::FloorGas
        };
        assert_refused(
            &chain,
            &format!("shape 5 floor over 2^24, gas {gas}"),
            &[calldata_tx(&chain.spec, PAYER, 450_000, gas)],
            check_id,
        );
    }
    assert_control(
        &chain,
        "shape 5 control",
        &[calldata_tx(&chain.spec, PAYER, len, 2_000_000)],
    );
}

/// A sender delegated at the parent: EIP-3607 lets it send and the import
/// succeeds, but the rule refuses it (code runs mid-block when called).
#[test]
fn delegated_sender_is_refused_though_it_executes() {
    let chain = chain();
    let txs = [send(
        &chain.spec,
        DELEGATED,
        0,
        RECIPIENT,
        U256::from(1),
        21_000,
    )];
    let check = verdict(&chain, &txs);
    report("delegated sender", &check, &import(&chain, &txs));
    assert_eq!(refused(&check), Some(CheckId::SenderCode));
    assert!(import(&chain, &txs).is_ok());
}

// --------------------------------------------------------- gas boundaries

/// One boundary: `make(gas)` at `needed` is Checked and imports; at
/// `needed - 1` the import fails and the check refuses with `id`.
fn boundary(
    chain: &Chain,
    name: &str,
    needed: u64,
    id: CheckId,
    make: impl Fn(u64) -> N42TxEnvelope,
) {
    let at = [make(needed)];
    let check = verdict(chain, &at);
    let result = import(chain, &at);
    report(&format!("{name} at {needed}"), &check, &result);
    assert_eq!(check, DeferredCheck::Checked, "{name} at {needed}");
    result.unwrap_or_else(|error| panic!("{name} at {needed}: {error}"));
    let below = [make(needed - 1)];
    let check = verdict(chain, &below);
    let result = import(chain, &below);
    report(&format!("{name} at {}", needed - 1), &check, &result);
    assert_eq!(refused(&check), Some(id), "{name} at {}", needed - 1);
    assert!(
        result.is_err(),
        "{name} at {}: the import refuses it",
        needed - 1
    );
}

/// Intrinsic gas: EIP-2780 base 12,000, +3,000 to another account, +6,000
/// with value; access list 2,900 + 20 x 64 per address and 2,000 + 32 x 64
/// per key (EIP-8038, EIP-7981); 7,816 per authorization; creation 12,000
/// + 2 per initcode word (EIP-8038, EIP-3860); calldata 4 / 16 per byte.
#[test]
fn gas_boundaries_intrinsic() {
    let chain = chain();
    let s = &chain.spec;
    let value = U256::from(1);
    boundary(&chain, "transfer", 21_000, CheckId::IntrinsicGas, |gas| {
        send(s, PAYER, 0, RECIPIENT, value, gas)
    });
    boundary(
        &chain,
        "call without value",
        15_000,
        CheckId::IntrinsicGas,
        |gas| send(s, PAYER, 0, RECIPIENT, U256::ZERO, gas),
    );
    boundary(
        &chain,
        "self-transfer",
        12_000,
        CheckId::IntrinsicGas,
        |gas| send(s, PAYER, 0, addr(PAYER), value, gas),
    );
    let list = AccessList(vec![AccessListItem {
        address: RECIPIENT,
        storage_keys: vec![B256::ZERO],
    }]);
    boundary(
        &chain,
        "access list",
        21_000 + 2_900 + 20 * 64 + 2_000 + 32 * 64,
        CheckId::IntrinsicGas,
        |gas| {
            tx1559(
                s,
                PAYER,
                0,
                TxKind::Call(RECIPIENT),
                value,
                gas,
                Bytes::new(),
                list.clone(),
            )
        },
    );
    boundary(
        &chain,
        "one authorization",
        15_000 + 7_816,
        CheckId::IntrinsicGas,
        |gas| {
            type4(
                s,
                SPONSOR,
                0,
                RECIPIENT,
                U256::ZERO,
                gas,
                vec![authorize(s, AUTHORITY, REVERTER, 0)],
            )
        },
    );
    // Zero-byte calldata: intrinsic 4 per byte, floor 64 per byte; with an
    // access list of 10 keys the intrinsic binds.
    let keys = AccessList(vec![AccessListItem {
        address: RECIPIENT,
        storage_keys: vec![B256::ZERO; 10],
    }]);
    boundary(
        &chain,
        "zero calldata, ten keys",
        15_000 + 4 * 8 + 4_180 + 10 * 4_048,
        CheckId::IntrinsicGas,
        |gas| {
            tx1559(
                s,
                PAYER,
                0,
                TxKind::Call(RECIPIENT),
                U256::ZERO,
                gas,
                vec![0; 8].into(),
                keys.clone(),
            )
        },
    );
    // A creation whose intrinsic binds over its floor: 32 zero bytes of
    // initcode (4 x 32 + one 2-gas word) and an access list of ten keys.
    // Without an access list the floor (64 per byte) always exceeds the
    // initcode's intrinsic (at most 16 + 2/32 per byte) on Profile 1.
    boundary(
        &chain,
        "creation, one initcode word",
        24_000 + 4 * 32 + 2 + 4_180 + 10 * 4_048,
        CheckId::IntrinsicGas,
        |gas| {
            tx1559(
                s,
                PAYER,
                0,
                TxKind::Create,
                U256::ZERO,
                gas,
                vec![0; 32].into(),
                keys.clone(),
            )
        },
    );
    // A creation whose intrinsic binds: empty initcode, 24,000.
    boundary(&chain, "creation", 24_000, CheckId::IntrinsicGas, |gas| {
        tx1559(
            s,
            PAYER,
            0,
            TxKind::Create,
            U256::ZERO,
            gas,
            Bytes::new(),
            Default::default(),
        )
    });
}

/// The floor: base + 64 per calldata byte (zero or not) and per
/// access-list byte; a creation's floor has the creation base and no
/// initcode words.
#[test]
fn gas_boundaries_floor() {
    let chain = chain();
    let s = &chain.spec;
    boundary(
        &chain,
        "256 non-zero bytes",
        15_000 + 64 * 256,
        CheckId::FloorGas,
        |gas| calldata_tx(s, PAYER, 256, gas),
    );
    boundary(
        &chain,
        "256 zero bytes",
        15_000 + 64 * 256,
        CheckId::FloorGas,
        |gas| {
            tx1559(
                s,
                PAYER,
                0,
                TxKind::Call(RECIPIENT),
                U256::ZERO,
                gas,
                vec![0; 256].into(),
                Default::default(),
            )
        },
    );
    // STOP-only initcode (zero bytes): its floor binds over its intrinsic.
    boundary(
        &chain,
        "creation, 64 zero bytes",
        24_000 + 64 * 64,
        CheckId::FloorGas,
        |gas| {
            tx1559(
                s,
                PAYER,
                0,
                TxKind::Create,
                U256::ZERO,
                gas,
                vec![0; 64].into(),
                Default::default(),
            )
        },
    );
    let list = AccessList(vec![AccessListItem {
        address: RECIPIENT,
        storage_keys: vec![],
    }]);
    boundary(
        &chain,
        "256 bytes and an address",
        15_000 + 64 * (256 + 20),
        CheckId::FloorGas,
        |gas| {
            tx1559(
                s,
                PAYER,
                0,
                TxKind::Call(RECIPIENT),
                U256::ZERO,
                gas,
                vec![0xff; 256].into(),
                list.clone(),
            )
        },
    );
}

/// The initcode cap (131,072, EIP-7954) and the 2^24 cap on
/// `max(intrinsic, floor)` (EIP-8037).
#[test]
fn gas_boundaries_caps() {
    let chain = chain();
    let s = &chain.spec;
    let create = |len: usize| {
        tx1559(
            s,
            PAYER,
            0,
            TxKind::Create,
            U256::ZERO,
            10_000_000,
            vec![0; len].into(),
            Default::default(),
        )
    };
    assert_control(&chain, "initcode at the cap", &[create(131_072)]);
    assert_refused(
        &chain,
        "initcode over the cap",
        &[create(131_073)],
        CheckId::InitcodeSize,
    );
    // Floor 15,000 + 64 x 261,909 = 16,777,176 <= 2^24 < 16,777,240.
    let call = |len: usize| calldata_tx(s, PAYER, len, 17_000_000);
    assert_control(&chain, "floor under 2^24", &[call(261_909)]);
    assert_refused(
        &chain,
        "floor over 2^24",
        &[call(261_910)],
        CheckId::ExecutionGasCap,
    );
}

// --------------------------------------------------------- arrival order

/// The rule runs whatever the arrival order: a block checked before its
/// own result is filed and after it gets the same verdict and id. The two
/// blocks execute (the import is Ok) but break the rule.
#[test]
fn verdict_does_not_depend_on_arrival_order() {
    let chain = chain();
    let s = &chain.spec;
    let model = genesis_model(s);
    let fat = |seed, nonce| send(s, seed, nonce, RECIPIENT, U256::ZERO, 170_000_000);
    let cases = [
        (
            "three 170M transfers",
            vec![fat(PAYER, 0), fat(PAYER, 1), fat(PAYER, 2)],
            CheckId::BlockGas,
        ),
        (
            "sender then authority",
            vec![
                send(s, AUTHORITY, 0, RECIPIENT, U256::from(1), 21_000),
                set_code(s, vec![authorize(s, AUTHORITY, REVERTER, 0)]),
            ],
            CheckId::AuthorityIsSender,
        ),
    ];
    for (name, txs, id) in cases {
        import(&chain, &txs).unwrap_or_else(|error| panic!("{name} executes: {error}"));
        let checker = checker(&chain, &model);
        let payload = proposal(&chain, &encode(&txs), Shape::default());
        let before = checker.check(&payload);
        // The block's own result filed, as its import does.
        n42_consensus::remember_executed_fields(
            payload.block_hash(),
            ExecutedFields::carried_by(&chain.genesis_header.header),
        )
        .expect("filed");
        assert!(n42_consensus::executed_fields(&payload.block_hash()).is_some());
        let after = checker.check(&payload);
        println!("[{name}] before: {before:?}; after: {after:?}");
        assert_eq!(refused(&before), Some(id), "{name} before");
        assert_eq!(
            after, before,
            "{name}: the same verdict after the block's own result is filed"
        );
    }
}

// ---------------------------------------------------------------- binding

/// `tx_root`: the header commits to another body; `rewards_root`: the
/// header and payload carry other rewards, or the payload drops them.
/// `payload_header`: the voted header is honest, the payload is built
/// from a copy with one field class changed. Import's own conversion does
/// not rebuild the voted block from it, and the check refuses it before the
/// vote; the unchanged payload is Checked.
#[test]
fn binding_payload_header_every_field_class() {
    let chain = chain();
    let s = &chain.spec;
    let model = genesis_model(s);
    let raw = encode(&[send(s, PAYER, 0, RECIPIENT, U256::from(1), 21_000)]);
    let check = |shape| checker(&chain, &model).check(&proposal(&chain, &raw, shape));
    assert_eq!(check(Shape::default()), DeferredCheck::Checked);
    type Tamper = fn(&mut Header);
    let cases: [(&str, Tamper); 12] = [
        ("timestamp", |h| h.timestamp += 1),
        ("gas limit", |h| h.gas_limit -= 1),
        ("fee recipient", |h| {
            h.beneficiary = Address::repeat_byte(0x99)
        }),
        ("extra data", |h| {
            h.extra_data = n42_chainspec::profile1::profile1_extra(2, &[])
        }),
        ("prevRandao", |h| h.mix_hash = B256::repeat_byte(0x01)),
        ("parent beacon root", |h| {
            h.parent_beacon_block_root = Some(B256::repeat_byte(0x02))
        }),
        ("blob gas used", |h| h.blob_gas_used = Some(131_072)),
        ("excess blob gas", |h| h.excess_blob_gas = Some(131_072)),
        ("base fee", |h| {
            h.base_fee_per_gas = h.base_fee_per_gas.map(|fee| fee + 1)
        }),
        ("state root", |h| h.state_root = B256::repeat_byte(0x03)),
        ("gas used", |h| h.gas_used += 1),
        ("requests hash", |h| {
            h.requests_hash = Some(B256::repeat_byte(0x04))
        }),
    ];
    for (field, tamper) in cases {
        let verdict = check(Shape {
            tamper: Some(tamper),
            ..Default::default()
        });
        println!("{field}: {verdict:?}");
        assert_eq!(
            refused(&verdict),
            Some(CheckId::PayloadHeader),
            "{field}: {verdict:?}"
        );
    }
}

/// No vote for a block before `osakaTime`; one at that time is judged.
#[test]
fn a_block_before_osaka_time_is_refused() {
    let mut chain = chain();
    let transfer = [send(
        &chain.spec,
        PAYER,
        0,
        RECIPIENT,
        U256::from(1),
        21_000,
    )];
    let proposal = proposal(&chain, &encode(&transfer), Shape::default());
    let time = proposal.payload.timestamp();
    let model = genesis_model(&chain.spec);
    for (osaka_time, id) in [(time, None), (time + 1, Some(CheckId::HeaderForm))] {
        Arc::make_mut(&mut chain.spec).genesis.config.osaka_time = Some(osaka_time);
        assert_eq!(refused(&checker(&chain, &model).check(&proposal)), id);
    }
}

/// `committee_evidence`: genesis's child must carry a zero
/// `parentBeaconBlockRoot` (no evidence over genesis); any other root fails
/// import's committee-evidence link, and the check refuses it with the
/// same pool and function before the vote.
#[test]
fn binding_committee_evidence() {
    let chain = chain();
    let s = &chain.spec;
    let model = genesis_model(s);
    let raw = encode(&[send(s, PAYER, 0, RECIPIENT, U256::from(1), 21_000)]);
    let check = |shape| checker(&chain, &model).check(&proposal(&chain, &raw, shape));
    assert_eq!(check(Shape::default()), DeferredCheck::Checked);
    let verdict = check(Shape {
        parent_beacon_root: Some(B256::repeat_byte(0x05)),
        ..Default::default()
    });
    assert_eq!(
        refused(&verdict),
        Some(CheckId::CommitteeEvidence),
        "{verdict:?}"
    );
    // Import refuses the same header: the consensus's own link check.
    let pool = n42_consensus::shared_committee_pool(
        &n42_consensus::CommitteePoolConfig::from_genesis(&s.genesis)
            .expect("pool config")
            .expect("Profile 1 has a committee pool"),
    )
    .expect("pool");
    assert!(
        pool.verify_parent_link(
            1,
            Some(B256::repeat_byte(0x05)),
            0,
            &s.genesis_hash(),
            &chain.genesis_header.header.receipts_root,
        )
        .is_err()
    );
}

#[test]
fn binding_tx_root_and_rewards_root() {
    let chain = chain();
    let s = &chain.spec;
    let model = genesis_model(s);
    let txs = [
        send(s, PAYER, 0, RECIPIENT, U256::from(1), 21_000),
        send(s, SPONSOR, 0, RECIPIENT, U256::from(1), 21_000),
    ];
    let raw = encode(&txs);
    // The root over the raw envelopes is the root import computes.
    assert_eq!(
        alloy_consensus::proofs::ordered_trie_root_with_encoder(&raw, |tx, buf| buf
            .extend_from_slice(tx)),
        alloy_consensus::proofs::calculate_transaction_root(&txs)
    );
    let check = |shape| checker(&chain, &model).check(&proposal(&chain, &raw, shape));
    assert_eq!(check(Shape::default()), DeferredCheck::Checked);
    let other_body = check(Shape {
        other_tx_root: true,
        ..Default::default()
    });
    assert_eq!(
        refused(&other_body),
        Some(CheckId::TxRoot),
        "{other_body:?}"
    );
    let other_rewards = check(Shape {
        other_rewards: true,
        ..Default::default()
    });
    assert_eq!(
        refused(&other_rewards),
        Some(CheckId::RewardsRoot),
        "{other_rewards:?}"
    );
    let no_rewards = check(Shape {
        payload_without_rewards: true,
        ..Default::default()
    });
    // The header commits to the paid rewards, the body pays none: the body
    // is the side that is wrong (`rewards_body`).
    assert_eq!(
        refused(&no_rewards),
        Some(CheckId::RewardsBody),
        "{no_rewards:?}"
    );
    // The binding comes before the per-transaction rule.
    let bad = [send(s, FRESH, 0, RECIPIENT, U256::from(1), 21_000)];
    let both = checker(&chain, &model).check(&proposal(
        &chain,
        &encode(&bad),
        Shape {
            other_rewards: true,
            ..Default::default()
        },
    ));
    assert_eq!(refused(&both), Some(CheckId::RewardsRoot));
    // block_size, vote and import: the gov5 wire block's length, never
    // reth's `Block::rlp_length`; a legacy transaction is a string too.
    let legacy: N42TxEnvelope = sign_tx_with_key_pair(
        key(PAYER).0,
        Transaction::Legacy(TxLegacy {
            chain_id: Some(s.chain.id()),
            nonce: 0,
            gas_price: FEE_CAP,
            gas_limit: 21_000,
            to: TxKind::Call(RECIPIENT),
            value: U256::from(1),
            input: Bytes::new(),
        }),
    )
    .into();
    let paid = n42_consensus::gov5_withdrawals_to_rewards(&rewards(&chain));
    for body in [txs.to_vec(), vec![legacy, txs[1].clone()]] {
        let block = hand_block(&chain, body.clone());
        let native = Profile1Header {
            header: block.header().clone(),
            mobile_registry_root: B256::ZERO,
        };
        let wire = n42_network::encode_profile1_block_rlp(&native, &body, &paid);
        let sealed = block.clone_sealed_block();
        assert_eq!(
            n42_consensus::profile1_sealed_block_wire_length(&sealed),
            wire.len()
        );
        assert_eq!(
            n42_consensus::profile1_block_wire_length(native.encode().len(), &encode(&body), &paid),
            wire.len()
        );
        assert_ne!(
            wire.len(),
            <Block as reth_primitives_traits::Block>::rlp_length(block.header(), block.body()),
            "the wire block is not reth's block"
        );
    }
}

// ---------------------------------------------------------------- builder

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

fn build(chain: &Chain, pool: &TestPool) -> SealedBlock<Block> {
    let parent = SealedHeader::new(
        chain.spec.genesis_header().clone(),
        chain.spec.genesis_hash(),
    );
    build_on(
        chain,
        pool,
        &genesis_model(&chain.spec),
        &parent,
        &AuthorityDeferrals::default(),
    )
}

/// The builder's block on `parent`, whose post-state is `model`, with the
/// builder's cross-transaction deferrals `deferrals`.
fn build_on(
    chain: &Chain,
    pool: &TestPool,
    model: &Model,
    parent: &SealedHeader<Header>,
    deferrals: &AuthorityDeferrals,
) -> SealedBlock<Block> {
    let provider = provider(chain, model, parent);
    let evm_config = N42EvmConfig::with_evm_factory(
        chain.spec.clone(),
        N42EvmFactory::with_fast_transfers(false),
    );
    let attributes = PayloadAttributes {
        timestamp: parent.timestamp + 1,
        prev_randao: B256::ZERO,
        suggested_fee_recipient: chain.coinbase,
        parent_beacon_block_root: Some(B256::ZERO),
        withdrawals: Some(rewards(chain)),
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
    let payload = default_n42_payload(
        evm_config,
        provider.clone(),
        pool.clone(),
        EthereumBuilderConfig::new()
            .with_gas_limit(chain.config.gas_limit)
            .with_skip_state_root(true),
        args,
        |attributes| Box::new(pool.best_transactions_with_attributes(attributes)),
        deferrals,
    )
    .expect("the build")
    .into_payload()
    .expect("a payload");
    let block = payload.block().clone();
    let _ = reth_evm::payload_cache::take_payload_execution::<Cached>(&block.hash());
    block
}

/// The builder on the shapes and their controls: whatever it includes, the
/// block passes the check and imports (builder = check), and it leaves out
/// what the rule refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_blocks_pass_the_check() {
    let chain = chain();
    let s = &chain.spec;
    let value = U256::from(ETH);
    let cases: Vec<(&str, Vec<N42TxEnvelope>, Vec<bool>)> = vec![
        (
            "shape 1",
            vec![
                send(s, PAYER, 0, addr(FRESH), value, 21_000),
                send(s, FRESH, 0, RECIPIENT, value / U256::from(2), 21_000),
            ],
            vec![true, false],
        ),
        (
            "shape 4",
            vec![
                set_code(s, vec![authorize(s, AUTHORITY, REVERTER, 0)]),
                send(s, AUTHORITY, 0, RECIPIENT, U256::from(1), 21_000),
            ],
            vec![true, false],
        ),
        (
            "shape 4 self-sponsored",
            vec![
                set_code(s, vec![authorize(s, SPONSOR, REVERTER, 1)]),
                send(s, PAYER, 0, RECIPIENT, U256::from(1), 21_000),
            ],
            vec![false, true],
        ),
        (
            "shape 5",
            vec![calldata_tx(s, PAYER, 10_000, 12_000 + 3_000 + 160_000)],
            vec![false],
        ),
        (
            "delegated sender",
            vec![send(s, DELEGATED, 0, RECIPIENT, U256::from(1), 21_000)],
            vec![false],
        ),
        (
            "controls",
            vec![
                send(s, PAYER, 0, addr(AUTHORITY), value, 21_000),
                send(s, T4_PAYER, 0, RECIPIENT, U256::from(1), 21_000),
                calldata_tx(s, SPONSOR, 1_000, 200_000),
            ],
            vec![true, true, true],
        ),
    ];
    for (name, txs, expected) in cases {
        let pool = pool();
        for tx in &txs {
            let recovered = SignedTransaction::try_into_recovered(tx.clone()).expect("recover");
            pool.add_transaction(
                TransactionOrigin::Local,
                N42PooledTransaction::try_from_consensus(recovered).expect("pooled"),
            )
            .await
            .expect("pooled");
        }
        let block = build(&chain, &pool);
        let included: Vec<N42TxEnvelope> = block.body().transactions.clone();
        let got: Vec<bool> = txs
            .iter()
            .map(|tx| included.iter().any(|other| other.hash() == tx.hash()))
            .collect();
        println!("[builder {name}] included {got:?}");
        if name == "shape 4" {
            // Equal tips: whichever comes first is included, never both.
            assert_eq!(
                got.iter().filter(|included| **included).count(),
                1,
                "{name}"
            );
        } else {
            assert_eq!(got, expected, "{name}");
        }
        let check = verdict(&chain, &included);
        assert_eq!(
            check,
            DeferredCheck::Checked,
            "{name}: the built block passes the check"
        );
        import(&chain, &included)
            .unwrap_or_else(|error| panic!("{name}: the built block imports: {error}"));
    }
}

/// rs finding F8: a real 0x50 (Ed25519 AltSig) transaction in a Profile-1
/// block is refused as `tx_type` by the pre-vote check (first in the block,
/// or after a valid one), the builder's filter refuses it with the same id,
/// and the builder leaves it out of the block it builds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn altsig_0x50_is_tx_type_in_the_check_and_the_builder() {
    let chain = chain();
    let s = &chain.spec;
    let model = genesis_model(s);
    let signing = ed25519_dalek::SigningKey::from_bytes(&[0x50; 32]);
    let altsig: N42TxEnvelope = N42TxEnvelope::AltSig(
        n42_tx_types::TxAltSig {
            chain_id: s.chain.id(),
            nonce: 0,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: FEE_CAP,
            gas_limit: 21_000,
            to: RECIPIENT,
            value: U256::from(1),
            input: Bytes::new(),
            access_list: Default::default(),
            alg_type: n42_tx_types::ALG_ED25519,
            pubkey: Bytes::copy_from_slice(signing.verifying_key().as_bytes()),
        }
        .sign_ed25519(&signing),
    );
    assert_eq!(alloy_eips::Typed2718::ty(&altsig), 0x50);
    let control = send(s, PAYER, 0, RECIPIENT, U256::from(1), 21_000);

    // The pre-vote check.
    let check = |txs: &[N42TxEnvelope]| {
        checker(&chain, &model).check(&proposal(&chain, &encode(txs), Shape::default()))
    };
    assert_eq!(
        check(std::slice::from_ref(&control)),
        DeferredCheck::Checked
    );
    for txs in [vec![altsig.clone()], vec![control.clone(), altsig.clone()]] {
        let verdict = check(&txs);
        assert_eq!(refused(&verdict), Some(CheckId::TxType), "{verdict:?}");
    }

    // The builder's filter, directly.
    let filter = n42_consensus_service::deferred_check::IncludabilityFilter::new(
        n42_consensus_service::deferred_check::PlanHeader {
            number: 1,
            gas_limit: GAS_LIMIT,
            base_fee: Some(BASE_FEE),
            chain_id: s.chain.id(),
            pq_limit: 0,
            amsterdam: true,
        },
    );
    let sender = alloy_consensus::transaction::SignerRecoverable::recover_signer(&altsig)
        .expect("the 0x50 signature verifies");
    let refusal = filter
        .admit(
            &n42_consensus_service::deferred_check::plan_tx(&altsig, Ok(sender)),
            |_| Ok::<_, ()>(None),
        )
        .expect_err("refused")
        .expect_err("by the rule");
    assert_eq!(refusal.id, CheckId::TxType, "{refusal}");

    // The builder over a pool holding both.
    let pool = pool();
    for tx in [&altsig, &control] {
        let recovered = SignedTransaction::try_into_recovered(tx.clone()).expect("recover");
        pool.add_transaction(
            TransactionOrigin::Local,
            N42PooledTransaction::try_from_consensus(recovered).expect("pooled"),
        )
        .await
        .expect("pooled");
    }
    let block = build(&chain, &pool);
    let hashes: Vec<_> = block
        .body()
        .transactions
        .iter()
        .map(|tx| *tx.hash())
        .collect();
    assert_eq!(hashes, vec![*control.hash()]);
}

/// Type 0x05: refused before the height the genesis names; from it on the
/// leader takes as many as a block may hold (one for every 80,000 gas), fills
/// the rest with other types and leaves the remainder in the pool. The block
/// passes the pre-vote check and imports; one more 0x05 is refused, and so is
/// a changed signature.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn falcon_0x05_from_its_height_up_to_the_number() {
    const WAITING: u64 = 1_500;
    let limit = 375; // floor(30,000,000 / 80,000)
    let (public, secret) = pqcrypto_falcon::falconpadded512::keypair();
    let public = pqcrypto_traits::sign::PublicKey::as_bytes(&public).to_vec();
    let sender = Address::from_slice(&keccak256(&public)[12..]);
    let chain_from = |first: u64| {
        chain_with(|genesis| {
            genesis["alloc"][sender.to_string()] =
                serde_json::json!({ "balance": "0x56bc75e2d63100000" });
            genesis["config"]["pqTxBlock"] = first.into();
            genesis["config"]["hotstuff"]["gasLimit"] = 30_000_000.into();
            genesis["gasLimit"] = "0x1c9c380".into();
        })
    };
    let chain = chain_from(1);
    let s = &chain.spec;
    let falcon = |nonce: u64| {
        N42TxEnvelope::Falcon(
            n42_tx_types::TxFalcon {
                chain_id: s.chain.id(),
                nonce,
                max_priority_fee_per_gas: TIP,
                max_fee_per_gas: FEE_CAP,
                gas_limit: 21_000,
                to: RECIPIENT,
                value: U256::from(1),
                pubkey: public.clone().into(),
                ..Default::default()
            }
            .sign_falcon(&secret),
        )
    };
    let waiting: Vec<_> = (0..WAITING).map(falcon).collect();
    // The same tip and the last to arrive, so the number is reached first.
    let other = send(s, PAYER, 0, RECIPIENT, U256::from(1), 21_000);

    let pool = pool();
    for tx in waiting.iter().chain([&other]) {
        let recovered = SignedTransaction::try_into_recovered(tx.clone()).expect("recover");
        pool.add_transaction(
            TransactionOrigin::Local,
            N42PooledTransaction::try_from_consensus(recovered).expect("pooled"),
        )
        .await
        .expect("pooled");
    }
    let block = build(&chain, &pool);
    let mut included = block.body().transactions.clone();
    assert_eq!(included.len(), limit + 1);
    assert_eq!(included[..limit], waiting[..limit]);
    assert_eq!(included[limit], other);
    assert_eq!(
        pool.pool_size().total,
        waiting.len() + 1,
        "the rest stays in the pool"
    );

    assert_eq!(verdict(&chain, &included), DeferredCheck::Checked);
    import(&chain, &included).expect("the import");
    // Not valid yet.
    let early = chain_from(2);
    assert_eq!(
        refused(&verdict(&early, &included[..1])),
        Some(CheckId::TxType)
    );
    assert!(
        build(&early, &pool)
            .body()
            .transactions
            .iter()
            .all(|tx| *tx == other)
    );
    assert_eq!(pool.pool_size().total, waiting.len() + 1, "all stay");
    // One more than the number.
    included.push(waiting[limit].clone());
    assert_eq!(refused(&verdict(&chain, &included)), Some(CheckId::TxType));
    // A changed signature.
    let N42TxEnvelope::Falcon(signed) = &waiting[0] else {
        unreachable!()
    };
    let mut signature = signed.signature().to_vec();
    signature[100] ^= 1;
    let bad = n42_tx_types::FalconTx::new(signed.tx().clone(), signature.into()).into();
    assert_eq!(refused(&verdict(&chain, &[bad])), Some(CheckId::Signature));
}

/// The shared vector of amendment 8: one 0x05 transaction a block, each
/// refused for the reason in its name.
#[test]
fn falcon_0x05_single_faults_get_the_shared_verdict() {
    use alloy_eips::eip2718::Decodable2718 as _;
    let vector: Value =
        serde_json::from_str(include_str!("../testdata/profile1/falcon512_gaps.json")).unwrap();
    let chain = chain_with(|genesis| {
        genesis["config"]["chainId"] = 1.into();
        genesis["config"]["pqTxBlock"] = 1.into();
        genesis["baseFeePerGas"] = "0x8".into(); // block 1: 7
        for who in [
            "0x7926ef8762a509d12e13a271d40781a08d0ea47e",
            "0xc94e7ef1d61d8267f0a5c854f7e0447c008084c0",
        ] {
            genesis["alloc"][who] = serde_json::json!({ "balance": "0xde0b6b3a7640000" });
        }
    });
    let wanted = [
        None,
        Some(CheckId::TxDecode),
        Some(CheckId::TxDecode),
        None,
        Some(CheckId::Signature),
        Some(CheckId::Signature),
        Some(CheckId::IntrinsicGas),
        Some(CheckId::FeeCapBelowBaseFee),
    ];
    let cases = vector["cases"].as_array().unwrap();
    assert_eq!(cases.len(), wanted.len());
    for (case, wanted) in cases.iter().zip(wanted) {
        let name = case["name"].as_str().unwrap();
        assert_eq!(case["valid"], wanted.is_none(), "{name}");
        let raw: Vec<_> = case["transactions"]
            .as_array()
            .unwrap()
            .iter()
            .map(hex_bytes)
            .collect();
        let check = checker(&chain, &genesis_model(&chain.spec)).check(&proposal(
            &chain,
            &raw,
            Shape::default(),
        ));
        assert_eq!(refused(&check), wanted, "{name}: {check:?}");
        // What decodes and has a sender goes through the stock import too.
        match N42TxEnvelope::decode_2718_exact(&raw[0]) {
            Ok(tx) if tx.try_recover().is_ok() => {
                assert_eq!(import(&chain, &[tx]).is_ok(), wanted.is_none(), "{name}");
            }
            _ => assert!(wanted.is_some(), "{name}"),
        }
    }
}

// --------------------------------------------------- vectors, r3 to r5

/// Round 5 (schema 5): round 3.1's 169 vectors unchanged, each with its
/// IMPORT outcome, plus the two balance-saturation vectors (accept).
const VECTORS_R5_SHA256: &str = "1579105f5eb766b2b1b048e33cbddaeb7be6e25570d10b793df165824440fdcc";

fn vector_file_r5() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "../n42-consensus-service/testdata/p1_includability/p1_includability_vectors_r5.json",
    );
    let raw = std::fs::read(path).expect("the r5 vector file");
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
        VECTORS_R5_SHA256
    );
    serde_json::from_slice(&raw).expect("json")
}

fn hex_bytes(value: &Value) -> Bytes {
    value.as_str().expect("hex").parse().expect("bytes")
}

fn hex_b256(value: &Value) -> B256 {
    value.as_str().expect("hex").parse().expect("b256")
}

/// The body's transactions: the raw list, or the expansion of its
/// `transactionTemplate` (transaction `i` is the EIP-1559 transaction of the
/// template's fields with nonce `nonceStart + i`, signed by `keys[from]`
/// with RFC 6979 ECDSA), checked against the template's `first` and `last`.
fn r3_transactions(file: &Value, vector: &Value) -> Vec<Bytes> {
    let body = &vector["body"];
    if let Some(raw) = body["transactions"].as_array() {
        return raw.iter().map(hex_bytes).collect();
    }
    let template = &body["transactionTemplate"];
    assert_eq!(template["type"], "0x2", "an EIP-1559 template");
    assert_eq!(template["accessList"], Value::Array(Vec::new()));
    let secret = hex_b256(&file["keys"][template["from"].as_str().expect("from")]["secret"]);
    let quantity = |field: &str| -> U256 {
        match template[field].as_u64() {
            Some(number) => U256::from(number),
            None => template[field]
                .as_str()
                .expect("hex")
                .parse()
                .expect("u256"),
        }
    };
    let count: usize = quantity("count").to();
    let nonce_start: u64 = quantity("nonceStart").to();
    let transactions: Vec<Bytes> = (0..count)
        .map(|i| {
            let tx = TxEip1559 {
                chain_id: quantity("chainId").to(),
                nonce: nonce_start + i as u64,
                gas_limit: quantity("gas").to(),
                max_fee_per_gas: quantity("maxFeePerGas").to(),
                max_priority_fee_per_gas: quantity("maxPriorityFeePerGas").to(),
                to: TxKind::Call(template["to"].as_str().expect("to").parse().expect("to")),
                value: quantity("value"),
                access_list: Default::default(),
                input: hex_bytes(&template["input"]),
            };
            use alloy_consensus::SignableTransaction as _;
            let signature = sign_message(secret, tx.signature_hash()).expect("sign");
            alloy_consensus::TxEnvelope::from(tx.into_signed(signature))
                .encoded_2718()
                .into()
        })
        .collect();
    assert_eq!(transactions.first(), Some(&hex_bytes(&template["first"])));
    assert_eq!(transactions.last(), Some(&hex_bytes(&template["last"])));
    transactions
}

/// The wire block of an r3 vector: `[header, transactions, verifiers,
/// rewards]` with the verifiers as the raw RLP items they are, and
/// `zkproof` as a fifth element when it is not null (`"0x"` is the
/// explicit empty encoding).
fn r3_wire_block(vector: &Value, transactions: &[Bytes]) -> Vec<u8> {
    use alloy_rlp::{Encodable as _, Header as RlpHeader};
    let list = |items: &[Vec<u8>]| {
        let payload: Vec<u8> = items.concat();
        let mut out = Vec::new();
        RlpHeader {
            list: true,
            payload_length: payload.len(),
        }
        .encode(&mut out);
        out.extend_from_slice(&payload);
        out
    };
    let string = |bytes: &Bytes| {
        let mut out = Vec::new();
        bytes.encode(&mut out);
        out
    };
    let body = &vector["body"];
    let transactions: Vec<Vec<u8>> = transactions.iter().map(string).collect();
    let verifiers: Vec<Vec<u8>> = body["verifiers"]
        .as_array()
        .expect("verifiers")
        .iter()
        .map(|item| hex_bytes(item).to_vec())
        .collect();
    let rewards: Vec<Vec<u8>> = body["rewards"]
        .as_array()
        .expect("rewards")
        .iter()
        .map(|reward| {
            let address: Address = reward["address"]
                .as_str()
                .expect("address")
                .parse()
                .expect("address");
            let amount: U256 = reward["amount"]
                .as_str()
                .expect("amount")
                .parse()
                .expect("amount");
            let mut a = Vec::new();
            address.encode(&mut a);
            let mut b = Vec::new();
            amount.encode(&mut b);
            list(&[a, b])
        })
        .collect();
    let mut items = vec![
        hex_bytes(&vector["header"]["rlp"]).to_vec(),
        list(&transactions),
        list(&verifiers),
        list(&rewards),
    ];
    if !body["zkproof"].is_null() {
        items.push(string(&hex_bytes(&body["zkproof"])));
    }
    list(&items)
}

/// The ids an r3 / r5 vector accepts: `None` for accept, the violated set
/// otherwise.
fn r3_expected(vector: &Value) -> Option<Vec<String>> {
    match vector["expected"]["result"].as_str() {
        Some("accept") => None,
        _ => Some(match &vector["expected"]["check"] {
            Value::String(id) => vec![id.clone()],
            Value::Array(ids) => ids
                .iter()
                .map(|id| id.as_str().expect("id").to_string())
                .collect(),
            other => panic!("check {other}"),
        }),
    }
}

/// One r3 vector along the follower's vote path: the wire decode of the
/// gossiped block (`decode_profile1_block_rlp`: the header layout, the body
/// shape, the transactions, the transactions and rewards roots), the
/// proposal's hash against the block's, the header gate's form and link
/// checks (`check_profile1_header_link`, `check_profile1_header_form`,
/// `check_profile1_gas_used`: the pieces `validate_profile1_header` runs
/// before the vote), the Engine payload the orchestrator builds
/// (`build_gov5_gossip_execution_data`) and `DeferredChecker::check`. The
/// seal, the proposer and the QC are not checked (the vectors' seal is zero;
/// the draft argues them outside the rule). Returns the refusal's id, or
/// `Err` for an outcome that is neither Checked nor an identified refusal.
fn r3_vote_path(chain: &Chain, file: &Value, vector: &Value) -> Result<Option<String>, String> {
    use n42_consensus_service::profile1_header::{
        Profile1ParentLink, Profile1SlotGrid, check_profile1_gas_used, check_profile1_header_form,
        check_profile1_header_link,
    };
    let wire = r3_wire_block(vector, &r3_transactions(file, vector));
    let block = match n42_network::decode_profile1_block_rlp(&wire) {
        Ok(block) => block,
        Err(error) => {
            return error
                .check_id()
                .map(|id| Some(id.to_string()))
                .ok_or_else(|| format!("wire decode: {error}"));
        }
    };
    let voted = hex_b256(&vector["votedBlockHash"]);
    if voted != block.block_hash {
        return Ok(Some(CheckId::PayloadHeader.as_str().to_string()));
    }
    let header = Profile1Header {
        header: block.header.clone(),
        mobile_registry_root: block.mobile_registry_root.expect("a Profile-1 header"),
    };
    let parent = &vector["parent"];
    let link = Profile1ParentLink {
        hash: hex_b256(&parent["hash"]),
        number: parent["number"].as_u64().expect("number"),
        timestamp: parent["timestamp"].as_u64().expect("timestamp"),
        gas_limit: parent["gasLimit"].as_u64().expect("gasLimit"),
        gas_used: parent["gasUsed"].as_u64().expect("gasUsed"),
        base_fee: parent["baseFeePerGas"].as_u64(),
    };
    let grid = Profile1SlotGrid::new(
        file["chain"]["genesisTimestamp"].as_u64().expect("G"),
        file["chain"]["blockIntervalMs"].as_u64().expect("I"),
    );
    let gate = check_profile1_header_link(&header, &link, grid)
        .and_then(|()| check_profile1_header_form(&header, GAS_LIMIT))
        .and_then(|()| check_profile1_gas_used(&header, &link));
    if let Err(error) = gate {
        return error
            .check_id()
            .map(|id| Some(id.as_str().to_string()))
            .ok_or_else(|| format!("header gate: {error}"));
    }
    let payload =
        match n42_consensus_service::replay_import::build_gov5_gossip_execution_data(&block) {
            Ok(payload) => payload,
            Err(n42_consensus_service::ReplayImportPlanError::RewardsRoot(..)) => {
                return Ok(Some(CheckId::RewardsRoot.as_str().to_string()));
            }
            Err(error) => return Err(format!("payload: {error}")),
        };

    // The parent this node executed, and its post-state.
    let executed = &parent["executed"];
    let _ = n42_consensus::remember_executed_fields(
        link.hash,
        ExecutedFields {
            state_root: hex_b256(&executed["stateRoot"]),
            receipts_root: hex_b256(&executed["receiptsRoot"]),
            logs_bloom: executed["logsBloom"]
                .as_str()
                .expect("bloom")
                .parse()
                .expect("bloom"),
            gas_used: executed["gasUsed"].as_u64().expect("gasUsed"),
            requests_hash: hex_b256(&executed["requestsHash"]),
        },
    );
    let model: Model = vector["parentState"]
        .as_object()
        .expect("state")
        .iter()
        .map(|(address, account)| {
            let u = |field: &str| -> U256 {
                account[field].as_str().expect("hex").parse().expect("u256")
            };
            let code = hex_bytes(&account["code"]);
            (
                address.parse().expect("address"),
                Acct {
                    nonce: u("nonce").to(),
                    balance: u("balance"),
                    code: (!code.is_empty()).then_some(code),
                    storage: Default::default(),
                },
            )
        })
        .collect();
    let parent_header = SealedHeader::new(
        Header {
            number: link.number,
            timestamp: link.timestamp,
            gas_limit: link.gas_limit,
            ..Default::default()
        },
        link.hash,
    );
    let state = provider(chain, &model, &parent_header);
    let committee_link = hex_b256(&parent["committeeLink"]);
    let parent_hash = link.hash;
    let checker = DeferredChecker::new(chain.spec.clone(), move |hash| {
        state.state_by_block_hash(hash).ok()
    })
    .with_committee_link(move |_, parent| {
        if parent == parent_hash {
            Ok(Some(committee_link))
        } else {
            Err(format!("no committee link for parent {parent}"))
        }
    })
    .with_max_block_bytes(vector["maxBlockBytes"].as_u64().expect("maxBlockBytes"));
    assert_eq!(
        n42_consensus::remember_gov5_native_header(&hex_bytes(&vector["header"]["rlp"])),
        block.block_hash
    );
    let check = checker.check(&payload);
    match &check {
        DeferredCheck::Checked => Ok(None),
        DeferredCheck::Refused(_) => check
            .check_id()
            .map(|id| Some(id.as_str().to_string()))
            .ok_or_else(|| format!("{check:?}")),
        other => Err(format!("{other:?}")),
    }
}

/// n42-rs's round-5 vectors (171, stage H included) along the vote path:
/// the outcome binds, and a refusal's id must be in the vector's set.
#[test]
fn r5_vectors_through_the_vote_path() {
    let chain = chain();
    let file = vector_file_r5();
    assert_eq!(file["schema"], "n42-p1-includability-vectors-5");
    assert_eq!(
        file["chain"]["chainId"].as_u64(),
        Some(chain.spec.chain.id())
    );
    assert_eq!(file["chain"]["gasLimit"].as_u64(), Some(GAS_LIMIT));
    assert_eq!(
        file["chain"]["devBlockReward"].as_str().map(str::to_string),
        Some(chain.config.dev_block_reward.to_string())
    );
    let vectors = file["vectors"].as_array().expect("vectors");
    assert_eq!(vectors.len(), 171);
    let (mut passed, mut mismatches) = (0, Vec::new());
    for vector in vectors {
        let name = vector["name"].as_str().expect("name");
        let want = r3_expected(vector);
        let got = r3_vote_path(&chain, &file, vector);
        let agrees = match (&want, &got) {
            (None, Ok(None)) => true,
            (Some(set), Ok(Some(id))) => set.contains(id),
            _ => false,
        };
        if agrees {
            passed += 1;
        } else {
            mismatches.push(name);
            println!("MISMATCH {name}: vector {want:?}, vote path {got:?}");
        }
    }
    println!("r5 vote path: {passed} of {} vectors agree", vectors.len());
    // Known, asserted exactly: a body whose rewards differ from the paid
    // ones under a header that commits to the paid ones. The outcome agrees
    // (refused), but the wire decode refuses it first, comparing the body's
    // rewards root with the header's without the paid list, and names it
    // `rewards_root`; the draft's id is `rewards_body`. The
    // `DeferredChecker`'s own `check_rewards` names the side (n42-rs's import
    // has the same limitation, its draft section 16). Ruled: for these three
    // vectors the id set {rewards_body, rewards_root} is accepted, so they
    // are a ruled difference, not a disagreement.
    assert_eq!(
        mismatches,
        [
            "refuse_rewards_body_amount",
            "refuse_rewards_body_dropped",
            "refuse_rewards_body_added",
        ]
    );
}

// ------------------------------------- cross-transaction deferral (5.1.4)

/// An EIP-1559 transfer of `value` wei from `seed` to `RECIPIENT` at `tip`.
fn send_at_tip(spec: &ChainSpec, seed: u8, nonce: u64, value: u64, tip: u128) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: tip,
            to: TxKind::Call(RECIPIENT),
            value: U256::from(value),
            access_list: Default::default(),
            input: Bytes::new(),
        }),
    )
    .into()
}

/// A type-4 transaction from `seed` carrying `auths` at `tip`.
fn type4_at_tip(
    spec: &ChainSpec,
    seed: u8,
    nonce: u64,
    tip: u128,
    auths: Vec<SignedAuthorization>,
) -> N42TxEnvelope {
    type4_with_gas(spec, seed, nonce, tip, 500_000, auths)
}

/// A type-4 transaction from `seed` carrying `auths` at `tip`, declaring
/// `gas_limit`.
fn type4_with_gas(
    spec: &ChainSpec,
    seed: u8,
    nonce: u64,
    tip: u128,
    gas_limit: u64,
    auths: Vec<SignedAuthorization>,
) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip7702(TxEip7702 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: tip,
            to: RECIPIENT,
            value: U256::ZERO,
            access_list: Default::default(),
            authorization_list: auths,
            input: Bytes::new(),
        }),
    )
    .into()
}

/// A chain of builder blocks over one pool: each block is checked against
/// the rule (the builder's filter over the parent post-state), executed, and
/// its post-state becomes the next parent's.
struct Lane<'a> {
    chain: &'a Chain,
    pool: TestPool,
    model: Model,
    parent: SealedHeader<Header>,
    /// The builder's own deferrals (one builder per lane).
    deferrals: AuthorityDeferrals,
}

impl<'a> Lane<'a> {
    fn new(chain: &'a Chain) -> Self {
        Self {
            chain,
            pool: pool(),
            model: genesis_model(&chain.spec),
            parent: SealedHeader::new(
                chain.spec.genesis_header().clone(),
                chain.spec.genesis_hash(),
            ),
            deferrals: AuthorityDeferrals::default(),
        }
    }

    /// Funds `seed` in the parent post-state.
    fn fund(&mut self, seed: u8) {
        self.model.entry(addr(seed)).or_default().balance = U256::from(ETH) * U256::from(100);
    }

    /// Pools `tx`, pending: the mock validator reports a state nonce of 0,
    /// so the sender's state is set back to its parent post-state.
    async fn submit(&self, tx: &N42TxEnvelope) {
        let recovered = SignedTransaction::try_into_recovered(tx.clone()).expect("recover");
        let sender = recovered.signer();
        self.pool
            .add_transaction(
                TransactionOrigin::External,
                N42PooledTransaction::try_from_consensus(recovered).expect("pooled"),
            )
            .await
            .expect("pooled");
        let account = self.model.get(&sender).cloned().unwrap_or_default();
        self.pool
            .update_accounts(vec![reth_execution_types::ChangedAccount {
                address: sender,
                nonce: account.nonce,
                balance: account.balance,
            }]);
        assert!(
            self.pool
                .pending_transactions()
                .iter()
                .any(|pending| pending.hash() == tx.hash()),
            "pending"
        );
    }

    /// Builds, checks and executes the next block; returns its transactions.
    fn next_block(&mut self, name: &str) -> Vec<B256> {
        use n42_consensus_service::deferred_check::{IncludabilityFilter, PlanHeader, plan_tx};
        let block = build_on(
            self.chain,
            &self.pool,
            &self.model,
            &self.parent,
            &self.deferrals,
        );
        let txs = block.body().transactions.clone();
        // The rule over the parent post-state: every transaction admitted.
        let mut filter = IncludabilityFilter::new(PlanHeader {
            number: block.number,
            gas_limit: block.gas_limit,
            base_fee: block.base_fee_per_gas,
            chain_id: self.chain.spec.chain.id(),
            pq_limit: 0,
            amsterdam: true,
        });
        for tx in &txs {
            let sender = tx.try_recover().expect("sender");
            let admitted = filter
                .admit(&plan_tx(tx, Ok(sender)), |who| {
                    Ok::<_, ()>(self.model.get(who).map(|account| {
                        n42_consensus_service::deferred_check::SenderState {
                            nonce: account.nonce,
                            balance: account.balance,
                            code_hash: account.code.as_ref().map(keccak256),
                        }
                    }))
                })
                .unwrap_or_else(|error| {
                    panic!("{name}: block {} refused: {error:?}", block.number)
                });
            filter.commit(admitted);
        }
        // Executed on the parent post-state.
        let evm_config = N42EvmConfig::with_evm_factory(
            self.chain.spec.clone(),
            N42EvmFactory::with_fast_transfers(false),
        );
        let recovered = block.clone().try_recover().expect("senders");
        let output = BasicBlockExecutor::new(evm_config, cache_db(&self.model))
            .execute(&recovered)
            .unwrap_or_else(|error| panic!("{name}: block {} executes: {error}", block.number));
        let mut changed = Vec::new();
        for (who, account) in &output.state.state {
            match &account.info {
                Some(info) => {
                    let entry = self.model.entry(*who).or_default();
                    entry.nonce = info.nonce;
                    entry.balance = info.balance;
                    entry.code = info
                        .code
                        .as_ref()
                        .or_else(|| output.state.contracts.get(&info.code_hash))
                        .map(|code| code.original_bytes())
                        .filter(|code| !code.is_empty())
                        .or_else(|| {
                            entry
                                .code
                                .clone()
                                .filter(|_| info.code_hash != alloy_primitives::KECCAK256_EMPTY)
                        });
                    for (slot, value) in &account.storage {
                        entry.storage.insert(B256::from(*slot), value.present_value);
                    }
                    changed.push(reth_execution_types::ChangedAccount {
                        address: *who,
                        nonce: info.nonce,
                        balance: info.balance,
                    });
                }
                None => {
                    self.model.remove(who);
                }
            }
        }
        let hashes: Vec<B256> = txs.iter().map(|tx| *tx.hash()).collect();
        // The pool follows the chain: mined transactions leave it, senders
        // move to their new nonces.
        self.pool.remove_transactions(hashes.clone());
        self.pool.update_accounts(changed);
        let mut info = self.pool.block_info();
        info.last_seen_block_hash = block.hash();
        info.last_seen_block_number = block.number;
        self.pool.set_block_info(info);
        self.parent = block.sealed_header().clone();
        println!("[{name}] block {}: {} txs", block.number, hashes.len());
        hashes
    }
}

/// P1_INCLUDABILITY section 5.1 item 4: an authority that is the sender of
/// another transaction. Both are admitted by the pool; the builder includes
/// one and defers the other, and the deferred one is included in a following
/// block while the other sender keeps sending at a higher tip (no
/// starvation). Two lanes, one per order:
///
/// - the authority's own transactions come first (higher tip); the type-4
///   carrying its authorization is deferred, then included in the next
///   block although the authority sent again;
/// - the type-4 senders come first (higher tip, a new carrier of a stale
///   authorization for the authority every block); the authority's own
///   transaction is deferred, then included in the next block.
///
/// A block carrying both is refused by validation: vector
/// `refuse_sender_then_authority` (and `refuse_authority_then_sender`) of
/// `testdata/p1_includability/p1_includability_vectors.json`, through the
/// node's check in `vectors_through_the_node_check`, and
/// `gov5_shape4_authority_is_sender` here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_defers_the_cross_transaction_authority_without_starvation() {
    let chain = chain();
    let s = &chain.spec;
    // Above `TIP` and within `FEE_CAP`: a higher effective tip at any base
    // fee up to `BASE_FEE`.
    let high = TIP + TIP / 2;

    // Lane 1: the authority keeps sending at a higher tip.
    let mut lane = Lane::new(&chain);
    let a0 = send_at_tip(s, AUTHORITY, 0, 1_001, high);
    // Its authorization at nonce 1: valid once a0 is mined.
    let carrier = type4_at_tip(
        s,
        SPONSOR,
        0,
        TIP,
        vec![authorize(s, AUTHORITY, REVERTER, 1)],
    );
    lane.submit(&a0).await;
    lane.submit(&carrier).await;
    let block1 = lane.next_block("lane 1");
    assert_eq!(block1, vec![*a0.hash()], "the higher tip goes first");
    assert!(
        lane.deferrals.contains(carrier.hash()),
        "the carrier is remembered as deferred"
    );
    // The authority sends again, still at the higher tip.
    let a1 = send_at_tip(s, AUTHORITY, 1, 1_001, high);
    lane.submit(&a1).await;
    let block2 = lane.next_block("lane 1");
    assert!(
        block2.contains(carrier.hash()),
        "the deferred carrier is included in the following block: {block2:?}"
    );
    assert!(!block2.contains(a1.hash()), "never both in one block");
    // The authorization applied: the authority is delegated (nonce 2), so
    // its pooled a1 is stale and `sender_code` keeps it out from now on.
    let authority = &lane.model[&addr(AUTHORITY)];
    assert_eq!(authority.nonce, 2);
    assert_eq!(authority.code, Some(delegation(REVERTER)));
    assert!(lane.next_block("lane 1").is_empty());

    // Lane 2: type-4 carriers of an authorization for the authority keep
    // coming at a higher tip; the authority's own transaction is deferred.
    let mut lane = Lane::new(&chain);
    let own = send_at_tip(s, AUTHORITY, 0, 2_002, TIP);
    // A tuple nonce the authority never reaches: recovered (so the rule
    // applies) but skipped by execution, so the authority stays an EOA.
    let stale = || vec![authorize(s, AUTHORITY, REVERTER, 1_000)];
    let c0 = type4_at_tip(s, SPONSOR, 0, high, stale());
    lane.submit(&own).await;
    lane.submit(&c0).await;
    let block1 = lane.next_block("lane 2");
    assert_eq!(block1, vec![*c0.hash()], "the higher tip goes first");
    assert!(lane.deferrals.contains(own.hash()));
    let c1 = type4_at_tip(s, SPONSOR, 1, high, stale());
    lane.submit(&c1).await;
    let block2 = lane.next_block("lane 2");
    assert!(
        block2.contains(own.hash()),
        "the deferred transaction is included in the following block: {block2:?}"
    );
    assert!(!block2.contains(c1.hash()), "never both in one block");
    // And the carrier deferred in turn follows.
    let block3 = lane.next_block("lane 2");
    assert_eq!(block3, vec![*c1.hash()]);
    assert_eq!(lane.model[&addr(AUTHORITY)].nonce, 1);
    assert_eq!(lane.model[&addr(AUTHORITY)].code, None);
}

/// An attacker who controls many authorities floods the builder with
/// `authority_is_sender` deferrals: each authority sends at a middle tip, and
/// a carrier of a stale authorization for it is sent at a low tip, so every
/// carrier is deferred. The next build tries at most
/// `authority_deferrals::MAX_FIRST` of them first; the rest compete by fee,
/// and higher-tip transactions come right after the capped prefix. Every
/// carrier is still included within `ceil(FLOOD / MAX_FIRST)` blocks after
/// its deferral while the authorities keep sending (no starvation while the
/// queue is not flushed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_deferral_flood_is_capped_and_higher_tips_keep_their_place() {
    const FLOOD: u8 = 40;
    const AUTHORITIES: u8 = 100;
    const CARRIERS: u8 = AUTHORITIES + FLOOD;
    const HONEST: u8 = CARRIERS + FLOOD;
    const HONEST_COUNT: u8 = 4;
    let cap = authority_deferrals::MAX_FIRST;
    assert!(usize::from(FLOOD) > 2 * cap);
    let chain = chain();
    let s = &chain.spec;
    let high = TIP + TIP / 2;
    let low = TIP / 2;

    let mut lane = Lane::new(&chain);
    for seed in AUTHORITIES..HONEST + HONEST_COUNT {
        lane.fund(seed);
    }
    let mut sent = vec![0u64; usize::from(FLOOD)];
    let mut carriers = HashSet::new();
    for i in 0..FLOOD {
        lane.submit(&send_at_tip(s, AUTHORITIES + i, 0, 1_000, TIP))
            .await;
        sent[usize::from(i)] = 1;
        let carrier = type4_at_tip(
            s,
            CARRIERS + i,
            0,
            low,
            vec![authorize(s, AUTHORITIES + i, REVERTER, 1_000)],
        );
        carriers.insert(*carrier.hash());
        lane.submit(&carrier).await;
    }
    let block1 = lane.next_block("flood");
    assert_eq!(block1.len(), usize::from(FLOOD), "the authorities' sends");
    assert!(block1.iter().all(|hash| !carriers.contains(hash)));
    assert_eq!(
        lane.deferrals.len(),
        usize::from(FLOOD),
        "every carrier deferred"
    );

    // Higher-tip transactions from other senders arrive.
    let mut honest = HashSet::new();
    for j in 0..HONEST_COUNT {
        let tx = send_at_tip(s, HONEST + j, 0, 1_000, high);
        honest.insert(*tx.hash());
        lane.submit(&tx).await;
    }
    let mut included = HashSet::new();
    let mut per_block = Vec::new();
    for round in 0..3 {
        // The authorities keep sending: the next nonce once the last is mined.
        for i in 0..FLOOD {
            let next = sent[usize::from(i)];
            if lane.model[&addr(AUTHORITIES + i)].nonce == next {
                lane.submit(&send_at_tip(s, AUTHORITIES + i, next, 1_000, TIP))
                    .await;
                sent[usize::from(i)] += 1;
            }
        }
        let block = lane.next_block("flood");
        let in_block: Vec<_> = block
            .iter()
            .filter(|hash| carriers.contains(*hash))
            .collect();
        assert!(
            in_block.len() <= cap,
            "at most the cap goes first: {}",
            in_block.len()
        );
        // Carriers only ever come in through the capped first lane: a
        // carrier outside it loses to its authority's send in the fee order.
        assert!(
            block
                .iter()
                .take(in_block.len())
                .all(|hash| carriers.contains(hash)),
            "the carriers are the block's prefix"
        );
        if round == 0 {
            assert_eq!(in_block.len(), cap, "the first lane is full");
            let after: HashSet<_> = block[cap..cap + usize::from(HONEST_COUNT)]
                .iter()
                .copied()
                .collect();
            assert_eq!(after, honest, "the higher tips come right after the cap");
        }
        per_block.push(in_block.len());
        included.extend(in_block.into_iter().copied());
    }
    assert_eq!(per_block, vec![cap, cap, usize::from(FLOOD) - 2 * cap]);
    assert_eq!(included, carriers, "every deferred carrier is included");
}

/// The first lane also stops at `gas_limit / FIRST_GAS_DIVISOR` of declared
/// gas (the oldest always goes): carriers declaring 12M gas each fit two to a
/// 30M share of the 480M block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_deferral_first_lane_is_capped_by_gas_share() {
    const AUTHORITIES: u8 = 200;
    const CARRIERS: u8 = 204;
    const GAS: u64 = 12_000_000;
    let share = GAS_LIMIT / authority_deferrals::FIRST_GAS_DIVISOR;
    let fit = usize::try_from(share / GAS).expect("small");
    assert_eq!(fit, 2);
    let chain = chain();
    let s = &chain.spec;
    let mut lane = Lane::new(&chain);
    for seed in AUTHORITIES..CARRIERS + 4 {
        lane.fund(seed);
    }
    let mut carriers = HashSet::new();
    for i in 0..4 {
        lane.submit(&send_at_tip(s, AUTHORITIES + i, 0, 1_000, TIP))
            .await;
        let carrier = type4_with_gas(
            s,
            CARRIERS + i,
            0,
            TIP / 2,
            GAS,
            vec![authorize(s, AUTHORITIES + i, REVERTER, 1_000)],
        );
        carriers.insert(*carrier.hash());
        lane.submit(&carrier).await;
    }
    let block1 = lane.next_block("gas share");
    assert_eq!(block1.len(), 4);
    assert_eq!(lane.deferrals.len(), 4);
    let mut included = HashSet::new();
    for nonce in 1..3 {
        for i in 0..4 {
            if lane.model[&addr(AUTHORITIES + i)].nonce == nonce {
                lane.submit(&send_at_tip(s, AUTHORITIES + i, nonce, 1_000, TIP))
                    .await;
            }
        }
        let block = lane.next_block("gas share");
        let first: Vec<_> = block
            .iter()
            .take_while(|hash| carriers.contains(*hash))
            .collect();
        assert_eq!(first.len(), fit, "the gas share takes {fit}: {block:?}");
        assert_eq!(
            block.iter().filter(|hash| carriers.contains(*hash)).count(),
            fit
        );
        included.extend(first.into_iter().copied());
    }
    assert_eq!(included, carriers);
}

/// The builder takes a deferred transaction first and then skips it in the
/// pool's order with `find`, which drives the iterator's `next()`: reth
/// unlocks the sender's next nonce when it yields a transaction
/// (`BestTransactions::next_tx_and_priority`), and skipping does not mark
/// the sender invalid. So the sender's nonce n+1 is included in the same
/// block, after the deferred nonce n.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_deferral_taken_first_unlocks_the_senders_next_nonce() {
    let chain = chain();
    let s = &chain.spec;
    let high = TIP + TIP / 2;
    let stale = || vec![authorize(s, AUTHORITY, REVERTER, 1_000)];
    let mut lane = Lane::new(&chain);
    let own = send_at_tip(s, AUTHORITY, 0, 3_003, TIP);
    let c0 = type4_at_tip(s, SPONSOR, 0, high, stale());
    lane.submit(&own).await;
    lane.submit(&c0).await;
    let block1 = lane.next_block("unlock");
    assert_eq!(block1, vec![*c0.hash()]);
    assert!(lane.deferrals.contains(own.hash()));
    let own_next = send_at_tip(s, AUTHORITY, 1, 3_004, TIP);
    let c1 = type4_at_tip(s, SPONSOR, 1, high, stale());
    lane.submit(&own_next).await;
    lane.submit(&c1).await;
    let block2 = lane.next_block("unlock");
    assert_eq!(
        block2,
        vec![*own.hash(), *own_next.hash()],
        "nonce n first through the deferral path (ahead of the higher-tip carrier), then nonce n+1"
    );
    assert_eq!(lane.model[&addr(AUTHORITY)].nonce, 2);
}

/// An entry that stays pooled but not ready (its nonce is not its sender's
/// next in the parent state) is dropped after
/// `authority_deferrals::MAX_NOT_READY_PARENTS` different parents; rebuilds
/// on one parent count once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_deferral_not_ready_is_dropped_after_eight_parents() {
    let chain = chain();
    let s = &chain.spec;
    let high = TIP + TIP / 2;
    let mut lane = Lane::new(&chain);
    let own = send_at_tip(s, AUTHORITY, 0, 1_001, high);
    let carrier = type4_at_tip(
        s,
        SPONSOR,
        0,
        TIP,
        vec![authorize(s, AUTHORITY, REVERTER, 1_000)],
    );
    lane.submit(&own).await;
    lane.submit(&carrier).await;
    assert_eq!(lane.next_block("not ready"), vec![*own.hash()]);
    assert!(lane.deferrals.contains(carrier.hash()));
    // The sponsor's nonce moves on outside the pool's view: the carrier
    // stays pooled but is never ready again.
    lane.model.get_mut(&addr(SPONSOR)).expect("funded").nonce = 5;
    for _ in 0..10 {
        build_on(
            &chain,
            &lane.pool,
            &lane.model,
            &lane.parent,
            &lane.deferrals,
        );
    }
    assert!(
        lane.deferrals.contains(carrier.hash()),
        "rebuilds on one parent count once"
    );
    let parents = authority_deferrals::MAX_NOT_READY_PARENTS;
    assert_eq!(parents, 8);
    // The parent above counted 1; the next block builds on it again.
    for _ in 1..parents {
        assert!(lane.next_block("not ready").is_empty());
        assert!(lane.deferrals.contains(carrier.hash()));
    }
    assert!(lane.next_block("not ready").is_empty());
    assert!(
        !lane.deferrals.contains(carrier.hash()),
        "dropped on the eighth parent"
    );
    assert!(
        lane.pool.get(carrier.hash()).is_some(),
        "still pooled: only its place is lost"
    );
}
