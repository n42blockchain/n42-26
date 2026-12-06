//! Profile 1 pool admission of a self-sponsored EIP-7702 authorization
//! (n42-rs `docs/P1_INCLUDABILITY_DRAFT.md` section 5.1, round 6; ruling
//! n42-b2 2026-12-06) and the `pending` transaction count.
//!
//! Real: reth's `EthTransactionValidator` configured as the node's pool
//! builder configures it (`n42_node::p1_admission::stateless_validation`,
//! no blob transactions), a reth `Pool` over it, reth's local-transactions
//! backup task, the RPC error conversion (`RpcPoolError` to the JSON-RPC
//! error object) and the trusted ingest's `add_prevalidated`.
//! Simulated: the provider (reth `MockEthProvider` over gov5's standard
//! genesis as a Profile-1 chain).
//!
//! The admission cases are a table of raw transactions with the expected
//! JSON-RPC outcome (`Admission`). n42-rs's admission vectors
//! (`testdata/p1_admission/p1_admission_vectors.json`, schema
//! `n42-p1-admission-vectors-1`, chain 4350, copied from n42-rs
//! `fix/p1-self-sponsored-7702` 6c6d9550f
//! `crates/n42/engine-types/testdata/p1_admission_vectors.json`, sha256 in
//! `SHA256SUMS`) run through the same paths in `rs_admission_vectors`.

use alloy_consensus::{TxEip1559, TxEip7702};
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_eips::eip7702::{Authorization, SignedAuthorization};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use n42_chainspec::profile1::profile1_chain_spec;
use n42_execution::{N42EvmConfig, N42EvmFactory};
use n42_node::ingest::DirectPoolIngest;
use n42_node::native_pool::N42PooledTransaction;
use n42_node::p1_admission::{
    SELF_SPONSORED_AUTHORIZATION, SelfSponsoredAuthorization, pending_transaction_count,
    stateless_validation,
};
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope};
use reth_chainspec::ChainSpec;
use reth_ethereum_primitives::Transaction;
use reth_primitives_traits::{SealedHeader, SignedTransaction, crypto::secp256k1::sign_message};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_rpc_eth_types::error::RpcPoolError;
use reth_testing_utils::generators::sign_tx_with_key_pair;
use reth_transaction_pool::{
    CoinbaseTipOrdering, EthTransactionValidator, Pool, PoolConfig, PoolTransaction,
    TransactionOrigin, TransactionPool, TransactionValidationTaskExecutor,
    blobstore::InMemoryBlobStore,
    error::{PoolError, PoolErrorKind},
    maintain::{LocalTransactionBackupConfig, TxBackup, backup_local_transactions_task},
};
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc, time::Duration};

const FEE_CAP: u128 = 2_000_000_000;
const TIP: u128 = 1_000_000_000;
const RECIPIENT: Address = Address::repeat_byte(0x77);
const DELEGATE: Address = Address::repeat_byte(0x66);

/// Funded at genesis.
const SPONSOR: u8 = 1;
const AUTHORITY: u8 = 2;
const PAYER: u8 = 3;

type Validator = EthTransactionValidator<
    MockEthProvider<N42Primitives, ChainSpec>,
    N42PooledTransaction,
    N42EvmConfig,
>;
type TestPool = Pool<Validator, CoinbaseTipOrdering<N42PooledTransaction>, InMemoryBlobStore>;

fn key(seed: u8) -> (Keypair, Address, B256) {
    let secret = keccak256([b"p1-admission-".as_slice(), &[seed]].concat());
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address, secret)
}

fn addr(seed: u8) -> Address {
    key(seed).1
}

/// gov5's standard genesis as a Profile-1 chain, `SPONSOR`, `AUTHORITY`
/// and `PAYER` funded.
fn spec() -> Arc<ChainSpec> {
    spec_with(None, &[addr(SPONSOR), addr(AUTHORITY), addr(PAYER)])
}

/// gov5's standard genesis as a Profile-1 chain, with `chain_id` if given
/// and `funded` holding 100 ETH each.
fn spec_with(chain_id: Option<u64>, funded: &[Address]) -> Arc<ChainSpec> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    if let Some(chain_id) = chain_id {
        genesis["config"]["chainId"] = chain_id.into();
    }
    for who in funded {
        genesis["alloc"][who.to_string()] = serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    }
    let (spec, _, _) = profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    assert!(n42_chainspec::profile1::genesis_declares_profile(
        &spec.genesis
    ));
    Arc::new(spec)
}

fn provider(spec: &Arc<ChainSpec>) -> MockEthProvider<N42Primitives, ChainSpec> {
    let provider = MockEthProvider::<N42Primitives>::new().with_chain_spec((**spec).clone());
    for (who, account) in &spec.genesis.alloc {
        provider.add_account(
            *who,
            ExtendedAccount::new(account.nonce.unwrap_or_default(), account.balance),
        );
    }
    let genesis = SealedHeader::new(spec.genesis_header().clone(), spec.genesis_hash());
    provider.add_block(
        genesis.hash(),
        Block {
            header: genesis.header().clone(),
            body: Default::default(),
        },
    );
    provider
}

/// The pool validator as `N42PoolBuilder` configures it on a chain that is
/// (`profile1`) or is not Profile 1.
fn validator(spec: &Arc<ChainSpec>, profile1: bool) -> Validator {
    validator_with_input_limit(spec, profile1, None)
}

/// [`validator`] with `--txpool.max-tx-input-bytes` set (reth's default
/// otherwise, 128 KiB).
fn validator_with_input_limit(
    spec: &Arc<ChainSpec>,
    profile1: bool,
    max_tx_input_bytes: Option<usize>,
) -> Validator {
    let evm_config =
        N42EvmConfig::with_evm_factory(spec.clone(), N42EvmFactory::with_fast_transfers(false));
    let mut builder =
        TransactionValidationTaskExecutor::eth_builder(provider(spec), evm_config).no_eip4844();
    if let Some(limit) = max_tx_input_bytes {
        builder = builder.with_max_tx_input_bytes(limit);
    }
    let mut validator = builder.build::<N42PooledTransaction, _>(InMemoryBlobStore::default());
    validator.set_additional_stateless_validation(stateless_validation(profile1));
    validator
}

fn pool(spec: &Arc<ChainSpec>, profile1: bool) -> TestPool {
    Pool::new(
        validator(spec, profile1),
        CoinbaseTipOrdering::default(),
        InMemoryBlobStore::default(),
        PoolConfig::default(),
    )
}

fn authorize(spec: &ChainSpec, seed: u8, nonce: u64) -> SignedAuthorization {
    let auth = Authorization {
        chain_id: U256::from(spec.chain.id()),
        address: DELEGATE,
        nonce,
    };
    let signature = sign_message(key(seed).2, auth.signature_hash()).expect("sign");
    auth.into_signed(signature)
}

/// The same tuple with its signature's high-s twin (`s' = n - s`, parity
/// flipped): plain ECDSA recovers the same authority, EIP-7702's bounds
/// (`s <= n/2`) do not, so execution and the rule ignore the tuple.
fn high_s(auth: &SignedAuthorization) -> SignedAuthorization {
    const N: U256 = alloy_primitives::uint!(
        0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256
    );
    SignedAuthorization::new_unchecked(
        auth.inner().clone(),
        auth.y_parity() ^ 1,
        auth.r(),
        N - auth.s(),
    )
}

fn type4(spec: &ChainSpec, seed: u8, nonce: u64, auths: Vec<SignedAuthorization>) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip7702(TxEip7702 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit: 500_000,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: TIP,
            to: RECIPIENT,
            value: U256::ZERO,
            access_list: Default::default(),
            authorization_list: auths,
            input: Bytes::new(),
        }),
    )
    .into()
}

fn transfer(spec: &ChainSpec, seed: u8, nonce: u64) -> N42TxEnvelope {
    sign_tx_with_key_pair(
        key(seed).0,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: TIP,
            to: TxKind::Call(RECIPIENT),
            value: U256::from(1),
            access_list: Default::default(),
            input: Bytes::new(),
        }),
    )
    .into()
}

fn pooled(tx: &N42TxEnvelope) -> N42PooledTransaction {
    N42PooledTransaction::try_from_consensus(
        SignedTransaction::try_into_recovered(tx.clone()).expect("recover"),
    )
    .expect("pooled")
}

/// The JSON-RPC outcome of a submission: admitted, or the error object's
/// code and message (as `eth_sendRawTransaction` returns them).
#[derive(Debug, PartialEq, Eq)]
enum Admission {
    Admitted,
    Refused(i32, String),
}

fn self_sponsored_refusal() -> Admission {
    Admission::Refused(-32000, SELF_SPONSORED_AUTHORIZATION.to_string())
}

fn rpc_outcome(result: Result<B256, PoolError>) -> Admission {
    match result {
        Ok(_) => Admission::Admitted,
        Err(error) => {
            let object: jsonrpsee::types::ErrorObject<'static> = RpcPoolError::from(error).into();
            Admission::Refused(object.code(), object.message().to_string())
        }
    }
}

/// A raw transaction submitted locally (the path of `eth_sendRawTransaction`).
async fn submit_raw(pool: &TestPool, raw: &[u8]) -> Admission {
    let tx = N42TxEnvelope::decode_2718(&mut &raw[..]).expect("decodes");
    rpc_outcome(
        pool.add_transaction(TransactionOrigin::Local, pooled(&tx))
            .await
            .map(|outcome| outcome.hash),
    )
}

/// The admission table: each row a raw transaction and its outcome on a
/// Profile-1 pool and on a native pool (the rule applies to Profile 1 only).
fn cases(spec: &ChainSpec) -> Vec<(&'static str, Bytes, Admission, Admission)> {
    let row = |name, tx: N42TxEnvelope, p1| {
        (
            name,
            Bytes::from(tx.encoded_2718()),
            p1,
            Admission::Admitted,
        )
    };
    vec![
        row(
            "refuse_self_sponsored_authorization",
            type4(spec, SPONSOR, 0, vec![authorize(spec, SPONSOR, 1)]),
            self_sponsored_refusal(),
        ),
        row(
            "accept_sponsored_authorization",
            type4(spec, SPONSOR, 0, vec![authorize(spec, AUTHORITY, 0)]),
            Admission::Admitted,
        ),
        row(
            // Any tuple: the sender's own tuple after another authority's.
            "refuse_self_sponsored_second_tuple",
            type4(
                spec,
                SPONSOR,
                0,
                vec![authorize(spec, AUTHORITY, 0), authorize(spec, SPONSOR, 1)],
            ),
            self_sponsored_refusal(),
        ),
        row(
            // Whatever the tuple's nonce (recovery is all the rule reads).
            "refuse_self_sponsored_any_tuple_nonce",
            type4(spec, SPONSOR, 0, vec![authorize(spec, SPONSOR, 7)]),
            self_sponsored_refusal(),
        ),
        row(
            // A tuple outside EIP-7702's bounds does not recover: ignored.
            "accept_self_sponsored_high_s_tuple",
            type4(spec, SPONSOR, 0, vec![high_s(&authorize(spec, SPONSOR, 1))]),
            Admission::Admitted,
        ),
        row(
            "accept_plain_transfer",
            transfer(spec, PAYER, 0),
            Admission::Admitted,
        ),
    ]
}

/// Local submission (RPC): the agreed code and message on Profile 1; the
/// native pool admits every row.
#[tokio::test]
async fn local_submission_by_the_table() {
    let spec = spec();
    for (name, raw, on_profile1, on_native) in cases(&spec) {
        assert_eq!(
            submit_raw(&pool(&spec, true), &raw).await,
            on_profile1,
            "{name} (Profile 1)"
        );
        assert_eq!(
            submit_raw(&pool(&spec, false), &raw).await,
            on_native,
            "{name} (native)"
        );
    }
}

/// Network import, transaction forward and reorg re-injection all enter
/// through `add_external_transactions`: refused there too, and not a bad
/// transaction (no peer penalty).
#[tokio::test]
async fn external_paths_refuse_without_penalty() {
    let spec = spec();
    let pool = pool(&spec, true);
    let own = type4(&spec, SPONSOR, 0, vec![authorize(&spec, SPONSOR, 1)]);
    let sponsored = type4(&spec, PAYER, 0, vec![authorize(&spec, AUTHORITY, 0)]);
    let results = pool
        .add_external_transactions(vec![pooled(&own), pooled(&sponsored)])
        .await;
    let error = results[0].as_ref().expect_err("refused");
    let PoolErrorKind::InvalidTransaction(invalid) = &error.kind else {
        panic!("{error:?}");
    };
    assert!(SelfSponsoredAuthorization::is(invalid), "{invalid:?}");
    assert!(!error.is_bad_transaction(), "no peer penalty");
    assert!(results[1].is_ok());
    assert!(!pool.contains(own.hash()));
    assert!(pool.contains(sponsored.hash()));
}

/// The trusted ingest skips the validator and applies the rule itself
/// when the process enforces it.
#[tokio::test]
async fn trusted_ingest_refuses_when_enforced() {
    let spec = spec();
    let pool = pool(&spec, true);
    let own = type4(&spec, SPONSOR, 0, vec![authorize(&spec, SPONSOR, 1)]);
    let sponsored = type4(&spec, PAYER, 0, vec![authorize(&spec, AUTHORITY, 0)]);
    n42_node::p1_admission::set_enforced(true);
    let results = pool.add_prevalidated(vec![pooled(&own), pooled(&sponsored)]);
    assert!(results[0].is_err(), "{:?}", results[0]);
    assert!(results[1].is_ok(), "{:?}", results[1]);
}

/// Start-up eviction. The pool lives in memory; reth's local-transactions
/// backup (`<datadir>/txpool-transactions-backup.rlp`, written at shutdown,
/// reloaded at start-up through `add_transaction`) is the only state it
/// carries across a restart. A backup written by an older binary holding a
/// self-sponsored authorization: the reload refuses it, keeps the others,
/// and the next backup no longer holds it.
#[tokio::test(flavor = "multi_thread")]
async fn backup_reload_evicts_self_sponsored() {
    let spec = spec();
    let own = type4(&spec, SPONSOR, 0, vec![authorize(&spec, SPONSOR, 1)]);
    let sponsored = type4(&spec, PAYER, 0, vec![authorize(&spec, AUTHORITY, 0)]);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("txpool-transactions-backup.rlp");
    let backup: Vec<TxBackup> = [&own, &sponsored]
        .iter()
        .map(|tx| TxBackup {
            rlp: tx.encoded_2718().into(),
            origin: TransactionOrigin::Local,
        })
        .collect();
    std::fs::write(&path, serde_json::to_vec(&backup).expect("json")).expect("write");

    let pool = pool(&spec, true);
    let runtime = reth_tasks::Runtime::test();
    let config = LocalTransactionBackupConfig::with_local_txs_backup(path.clone());
    let task_pool = pool.clone();
    runtime.spawn_critical_with_graceful_shutdown_signal("backup", |shutdown| {
        backup_local_transactions_task(shutdown, task_pool, config)
    });
    let mut waited = Duration::ZERO;
    while !pool.contains(sponsored.hash()) {
        assert!(waited < Duration::from_secs(10), "the backup was reloaded");
        tokio::time::sleep(Duration::from_millis(20)).await;
        waited += Duration::from_millis(20);
    }
    assert!(!pool.contains(own.hash()), "evicted at start-up");
    runtime.graceful_shutdown();
    let saved: Vec<TxBackup> =
        serde_json::from_slice(&std::fs::read(&path).expect("saved")).expect("json");
    let saved: Vec<B256> = saved
        .iter()
        .map(|entry| {
            *N42TxEnvelope::decode_2718(&mut &entry.rlp[..])
                .expect("tx")
                .hash()
        })
        .collect();
    assert_eq!(saved, vec![*sponsored.hash()]);
}

/// Section 5.1 item 5: `pending` counts only the sender's own pooled
/// transactions. A sponsored authorization for `AUTHORITY` pending in
/// `SPONSOR`'s transaction leaves `AUTHORITY`'s pending count at its state
/// nonce; `SPONSOR`'s moves by its own transactions; a self-sponsored
/// authorization cannot enter the pool, so it moves nothing.
#[tokio::test]
async fn pending_count_is_own_pool_transactions_only() {
    let spec = spec();
    let pool = pool(&spec, true);
    let sponsored = type4(&spec, SPONSOR, 0, vec![authorize(&spec, AUTHORITY, 0)]);
    pool.add_transaction(TransactionOrigin::Local, pooled(&sponsored))
        .await
        .expect("admitted");
    pool.add_transaction(
        TransactionOrigin::Local,
        pooled(&transfer(&spec, SPONSOR, 1)),
    )
    .await
    .expect("admitted");
    assert_eq!(
        pending_transaction_count(&pool, addr(AUTHORITY), 0),
        Some(0)
    );
    assert_eq!(pending_transaction_count(&pool, addr(SPONSOR), 0), Some(2));
    // A gap: only the consecutive run counts.
    pool.add_transaction(TransactionOrigin::Local, pooled(&transfer(&spec, PAYER, 1)))
        .await
        .expect("queued");
    assert_eq!(pending_transaction_count(&pool, addr(PAYER), 0), Some(0));

    let own = type4(&spec, PAYER, 0, vec![authorize(&spec, PAYER, 1)]);
    assert_eq!(
        rpc_outcome(
            pool.add_transaction(TransactionOrigin::Local, pooled(&own))
                .await
                .map(|outcome| outcome.hash)
        ),
        self_sponsored_refusal()
    );
    assert_eq!(pending_transaction_count(&pool, addr(PAYER), 0), Some(0));
}

/// A transaction from `PAYER` (nonce 0 unless set) for the static table.
#[derive(Clone)]
struct Shape {
    legacy_without_chain_id: bool,
    nonce: u64,
    gas: u64,
    fee_cap: u128,
    tip: u128,
    to: Option<Address>,
    value: u64,
    input: Vec<u8>,
    access_list: alloy_eips::eip2930::AccessList,
    type4: Option<Vec<SignedAuthorization>>,
}

impl Shape {
    fn transfer(gas: u64) -> Self {
        Self {
            legacy_without_chain_id: false,
            nonce: 0,
            gas,
            fee_cap: FEE_CAP,
            tip: TIP,
            to: Some(RECIPIENT),
            value: 1,
            input: Vec::new(),
            access_list: Default::default(),
            type4: None,
        }
    }

    fn sign(&self, spec: &ChainSpec) -> N42TxEnvelope {
        let to = self.to.map_or(TxKind::Create, TxKind::Call);
        let tx = if self.legacy_without_chain_id {
            Transaction::Legacy(alloy_consensus::TxLegacy {
                chain_id: None,
                nonce: self.nonce,
                gas_price: self.fee_cap,
                gas_limit: self.gas,
                to,
                value: U256::from(self.value),
                input: self.input.clone().into(),
            })
        } else if let Some(auths) = &self.type4 {
            Transaction::Eip7702(TxEip7702 {
                chain_id: spec.chain.id(),
                nonce: self.nonce,
                gas_limit: self.gas,
                max_fee_per_gas: self.fee_cap,
                max_priority_fee_per_gas: self.tip,
                to: self.to.expect("a call"),
                value: U256::from(self.value),
                access_list: self.access_list.clone(),
                authorization_list: auths.clone(),
                input: self.input.clone().into(),
            })
        } else {
            Transaction::Eip1559(TxEip1559 {
                chain_id: spec.chain.id(),
                nonce: self.nonce,
                gas_limit: self.gas,
                max_fee_per_gas: self.fee_cap,
                max_priority_fee_per_gas: self.tip,
                to,
                value: U256::from(self.value),
                access_list: self.access_list.clone(),
                input: self.input.clone().into(),
            })
        };
        sign_tx_with_key_pair(key(PAYER).0, tx).into()
    }
}

/// The rule's verdict on `tx` alone at the first block (stages 0 to 3, the
/// sender's state read as funded and code-free): the check id, if refused.
fn rule_refusal(spec: &ChainSpec, tx: &N42TxEnvelope) -> Option<String> {
    use alloy_consensus::Transaction as _;
    use n42_consensus_service::deferred_check::{
        IncludabilityFilter, PlanHeader, SenderState, plan_tx,
    };
    let header = spec.genesis_header();
    let base_fee = header.base_fee_per_gas.expect("a base fee");
    let filter = IncludabilityFilter::new(PlanHeader {
        number: 1,
        gas_limit: header.gas_limit,
        base_fee: Some(base_fee),
        chain_id: spec.chain.id(),
    });
    let sender = tx.try_recover().map_err(|error| error.to_string());
    match filter.admit(&plan_tx(tx, sender), |_| {
        Ok::<_, ()>(Some(SenderState {
            nonce: tx.nonce(),
            balance: U256::MAX >> 8,
            code_hash: None,
        }))
    }) {
        Ok(_) => None,
        Err(Err(refusal)) => Some(refusal.id.to_string()),
        Err(Ok(())) => unreachable!(),
    }
}

/// Item 5 of section 5.1: every refusal decidable from the transaction
/// alone (stages 0 to 3), at its boundary, against the Profile-1 pool. Each
/// row is a transaction the rule refuses; the pool must refuse it too, or it
/// is a "hash returned, never included" gap. The rows the pool still admits
/// are listed in `KNOWN_GAPS` (devlog-249, section "Static refusals").
#[tokio::test]
async fn static_refusals_pool_against_the_rule() {
    use alloy_consensus::Transaction as _;
    const KNOWN_GAPS: &[&str] = &["chain_id: legacy without chain id (pre-EIP-155)"];
    let spec = spec();
    let block_gas = spec.genesis_header().gas_limit;
    let floor_len = 10_000usize;
    let rows: Vec<(&str, Shape)> = vec![
        (
            "chain_id: legacy without chain id (pre-EIP-155)",
            Shape {
                legacy_without_chain_id: true,
                ..Shape::transfer(100_000)
            },
        ),
        (
            "priority_fee_above_fee_cap",
            Shape {
                tip: FEE_CAP + 1,
                ..Shape::transfer(100_000)
            },
        ),
        (
            "empty_authorization_list",
            Shape {
                type4: Some(Vec::new()),
                ..Shape::transfer(100_000)
            },
        ),
        (
            "initcode_size: 131,073 bytes",
            Shape {
                to: None,
                value: 0,
                input: vec![0; 131_073],
                ..Shape::transfer(16_000_000)
            },
        ),
        (
            "nonce_max",
            Shape {
                nonce: u64::MAX,
                ..Shape::transfer(100_000)
            },
        ),
        ("intrinsic_gas: transfer", Shape::transfer(0)),
        (
            "intrinsic_gas: self-transfer",
            Shape {
                to: Some(addr(PAYER)),
                ..Shape::transfer(0)
            },
        ),
        (
            "intrinsic_gas: zero-value call",
            Shape {
                value: 0,
                ..Shape::transfer(0)
            },
        ),
        (
            "floor_gas: create (the floor binds first)",
            Shape {
                to: None,
                value: 0,
                input: vec![0x60, 0x00],
                ..Shape::transfer(0)
            },
        ),
        (
            "intrinsic_gas: access list",
            Shape {
                access_list: alloy_eips::eip2930::AccessList(vec![
                    alloy_eips::eip2930::AccessListItem {
                        address: RECIPIENT,
                        storage_keys: vec![B256::ZERO; 3],
                    },
                ]),
                ..Shape::transfer(0)
            },
        ),
        (
            "intrinsic_gas: type-4 tuple",
            Shape {
                type4: Some(vec![authorize(&spec, AUTHORITY, 0)]),
                ..Shape::transfer(0)
            },
        ),
        (
            "floor_gas: 10,000 calldata bytes",
            Shape {
                value: 0,
                input: vec![0xff; floor_len],
                ..Shape::transfer(0)
            },
        ),
        (
            "execution_gas_cap: floor above 2^24",
            Shape {
                value: 0,
                input: vec![0; 270_000],
                ..Shape::transfer(1 << 25)
            },
        ),
        (
            "block_gas: gas limit above the block's",
            Shape::transfer(block_gas + 1),
        ),
    ];
    let mut gaps = Vec::new();
    for (name, mut shape) in rows {
        // The gas rows sit at the rule's boundary: one below the least gas
        // limit the rule admits (and the pool must admit that one).
        if name.starts_with("intrinsic_gas") || name.starts_with("floor_gas") {
            let (mut low, mut high) = (0u64, 1 << 24);
            while low + 1 < high {
                let mid = (low + high) / 2;
                shape.gas = mid;
                if rule_refusal(&spec, &shape.sign(&spec)).is_some() {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            shape.gas = high;
            let at = shape.sign(&spec);
            assert_eq!(
                submit_raw(&pool(&spec, true), &at.encoded_2718()).await,
                Admission::Admitted,
                "{name}: the pool admits the rule's least gas limit {high}"
            );
            shape.gas = low;
        }
        let tx = shape.sign(&spec);
        let rule = rule_refusal(&spec, &tx);
        let admission = submit_raw(&pool(&spec, true), &tx.encoded_2718()).await;
        // The same with the size cap out of the way: what the pool's own
        // checks decide.
        let wide = Pool::new(
            validator_with_input_limit(&spec, true, Some(1 << 20)),
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            PoolConfig::default(),
        );
        let without_size_cap = submit_raw(&wide, &tx.encoded_2718()).await;
        println!(
            "[static] {name}: rule {rule:?}; pool {admission:?}; with a 1 MiB input cap {without_size_cap:?} (gas {})",
            tx.gas_limit()
        );
        assert!(rule.is_some(), "{name}: the row is refused by the rule");
        if admission == Admission::Admitted || without_size_cap == Admission::Admitted {
            gaps.push(name);
        }
    }
    assert_eq!(
        gaps, KNOWN_GAPS,
        "the static refusals the pool still admits"
    );
    // The self-sponsored row (stage 3) is refused: `local_submission_by_the_table`.
}

/// The admission vector file, checked against `SHA256SUMS`.
fn rs_vector_file() -> Value {
    use sha2::Digest as _;
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/p1_admission");
    let raw = std::fs::read(dir.join("p1_admission_vectors.json")).expect("the vector file");
    let sums = std::fs::read_to_string(dir.join("SHA256SUMS")).expect("SHA256SUMS");
    let expected = sums
        .lines()
        .find_map(|line| line.strip_suffix("  p1_admission_vectors.json"))
        .expect("a SHA256SUMS line");
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
        expected
    );
    assert_eq!(
        expected,
        "8d6a357bc23629f6f537269028c73e2a37b2f17b750ab85673c8c970d9187c89"
    );
    let file: Value = serde_json::from_slice(&raw).expect("json");
    assert_eq!(file["schema"], "n42-p1-admission-vectors-1");
    file
}

/// n42-rs's admission vectors (`refuse_self_sponsored_authorization`,
/// `accept_sponsored_authorization`) on a chain-4350 Profile-1 pool with
/// both senders funded: local submission (code and message byte-exact),
/// the external paths (network, forward, re-injection), and a native pool
/// (admits both).
#[tokio::test]
async fn rs_admission_vectors() {
    let file = rs_vector_file();
    let chain_id = file["chain_id"].as_u64().expect("chain id");
    let cases = file["cases"].as_array().expect("cases");
    let names: Vec<&str> = cases
        .iter()
        .map(|case| case["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "refuse_self_sponsored_authorization",
            "accept_sponsored_authorization"
        ]
    );
    let senders: Vec<Address> = cases
        .iter()
        .map(|case| case["sender"].as_str().unwrap().parse().expect("sender"))
        .collect();
    let spec = spec_with(Some(chain_id), &senders);
    assert_eq!(spec.chain.id(), chain_id);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let raw = alloy_primitives::hex::decode(case["raw"].as_str().unwrap()).expect("hex");
        let tx = N42TxEnvelope::decode_2718(&mut &raw[..]).expect("decodes");
        assert_eq!(
            tx.hash().to_string(),
            case["hash"].as_str().unwrap().to_lowercase()
        );
        let sender = SignedTransaction::try_recover(&tx).expect("sender");
        assert_eq!(
            sender.to_string(),
            case["sender"].as_str().unwrap(),
            "{name}"
        );
        let expected = &case["expected"];
        let want = if expected["admitted"].as_bool().expect("admitted") {
            Admission::Admitted
        } else {
            Admission::Refused(
                i32::try_from(expected["code"].as_i64().expect("code")).expect("i32"),
                expected["message"].as_str().expect("message").to_string(),
            )
        };
        assert_eq!(
            submit_raw(&pool(&spec, true), &raw).await,
            want,
            "{name}: local"
        );
        let external = pool(&spec, true)
            .add_external_transactions(vec![pooled(&tx)])
            .await
            .remove(0);
        assert_eq!(
            external.is_ok(),
            want == Admission::Admitted,
            "{name}: external {external:?}"
        );
        if let Err(error) = &external {
            assert!(!error.is_bad_transaction(), "{name}: no peer penalty");
        }
        assert_eq!(
            submit_raw(&pool(&spec, false), &raw).await,
            Admission::Admitted,
            "{name}: native"
        );
    }
}
