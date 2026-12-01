//! EIP-8037 state gas on a Profile-1 chain against gov5's
//! `TestProfile1DeploySizeBoundary` (gov5 test/p1-deploy-size-boundary
//! 0e4e0342, `internal/profile1_deploy_size_test.go`).
//!
//! The chain is gov5's standard genesis (`testdata/profile1/gov5/V10/
//! standard_genesis.json`, byte-identical to gov5's
//! `internal/testdata/profile1/standard_genesis.json` at 0e4e0342) plus gov5's
//! V3 test sender (key = keccak256("n42-profile1-vectors-sender")) with 100
//! ether. Each probe executes block 1 on the genesis state through
//! `N42EvmConfig` (the Profile-1 Amsterdam execution raised by
//! `amsterdamTime`), with the pre-execution system calls, one type-2 create
//! (value 0, tip 1 gwei, fee cap 2 gwei, base fee 1 gwei, as gov5's
//! `v3Runner.sign`) and the A8 reward withdrawals. The initcode is
//! `PUSH3 n, PUSH0, RETURN`: n zero bytes of runtime code.
//!
//! Reported per probe: the receipt status and gas used, the transaction's
//! execution and state gas (evm2 `TxResult::execution_gas_spent` /
//! `state_gas_spent`, which the block executor adds to its
//! `block_regular_gas_used` / `block_state_gas_used`, the counters gov5's
//! `GasPool.AmsterdamCounters` reports), and the block's gas used
//! (`BlockExecutionResult::gas_used`, `max(regular, state)`).

use alloy_consensus::{BlockBody, Header, TxEip1559};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, Profile1Config, profile1_chain_spec};
use n42_execution::N42EvmConfig;
use n42_tx_types::{Block, N42TxEnvelope};
use reth_chainspec::ChainSpec;
use reth_ethereum_primitives::Transaction;
use reth_evm::{BlockExecutor, BlockExecutorFactory, CommitChanges, ConfigureEvm};
use reth_primitives_traits::RecoveredBlock;
use reth_testing_utils::generators::sign_tx_with_key_pair;
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

const CAP24: u64 = 1 << 24;
const BIG: u64 = 200_000_000;
/// gov5 `v3BaseFee`, `v3TipCap`, `v3FeeCap`.
const BASE_FEE: u64 = 1_000_000_000;
const TIP_CAP: u128 = 1_000_000_000;
const FEE_CAP: u128 = 2_000_000_000;
/// SHA-256 of gov5's standard genesis (as `profile1_vectors.rs` asserts).
const STANDARD_GENESIS_SHA256: &str =
    "eb23413935174d45d5f7569abffd22c6bc8c57e342d9cccbc4f76dc21ffeed0e";

fn sender_key() -> (Keypair, Address) {
    let secret = keccak256(b"n42-profile1-vectors-sender");
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address)
}

/// The standard genesis plus the funded sender, through the Profile-1 parser.
fn chain() -> (Arc<ChainSpec>, Profile1Config, Value) {
    use sha2::Digest;
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let raw = std::fs::read(&path).expect("standard genesis");
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
        STANDARD_GENESIS_SHA256
    );
    let mut genesis: Value = serde_json::from_slice(&raw).expect("json");
    let (_, sender) = sender_key();
    genesis["alloc"][sender.to_string()] =
        serde_json::json!({ "balance": "0x56bc75e2d63100000" });
    let (spec, config, _) = profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    (Arc::new(spec), config, genesis)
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

/// gov5's `deployProbe` initcode: PUSH3 n, PUSH0, RETURN.
fn initcode(n: u32) -> Bytes {
    Bytes::from(vec![0x62, (n >> 16) as u8, (n >> 8) as u8, n as u8, 0x5f, 0xf3])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Probe {
    ok: bool,
    /// Receipt gas used (`cumulative_gas_used` of the only receipt).
    used: u64,
    /// The transaction's execution gas (evm2 `execution_gas_spent`).
    exec: u64,
    /// The transaction's state gas (evm2 `state_gas_spent`).
    state: u64,
    /// The block executor's counters after the transaction.
    block_regular: u64,
    block_state: u64,
    /// The block's gas used as the executor finishes it.
    block_gas_used: u64,
}

/// Executes block 1 on the standard genesis with one create of `n` zero
/// bytes at `gas`, in a block with `block_gas_limit` (`None` = the parent's).
fn probe_in(n: u32, gas: u64, block_gas_limit: Option<u64>) -> Result<Probe, String> {
    let (spec, config, genesis) = chain();
    let evm_config = N42EvmConfig::new(spec.clone());
    let (key, sender) = sender_key();
    let tx: N42TxEnvelope = sign_tx_with_key_pair(
        key,
        Transaction::Eip1559(TxEip1559 {
            chain_id: spec.chain.id(),
            nonce: 0,
            gas_limit: gas,
            max_fee_per_gas: FEE_CAP,
            max_priority_fee_per_gas: TIP_CAP,
            to: TxKind::Create,
            value: U256::ZERO,
            access_list: Default::default(),
            input: initcode(n),
        }),
    )
    .into();
    let coinbase: Address = genesis["config"]["hotstuff"]["validators"][0]["address"]
        .as_str()
        .expect("validator")
        .parse()
        .expect("address");
    let header = Header {
        number: 1,
        timestamp: spec.genesis.timestamp + 1,
        parent_hash: spec.genesis_hash(),
        beneficiary: coinbase,
        gas_limit: block_gas_limit.unwrap_or(spec.genesis.gas_limit),
        base_fee_per_gas: Some(BASE_FEE),
        parent_beacon_block_root: Some(B256::ZERO),
        mix_hash: B256::ZERO,
        withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(1),
        ..Default::default()
    };
    let rewards = [coinbase, config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
        address,
        amount: config.dev_block_reward,
    });
    let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("whole gwei");
    let block = RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions: vec![tx],
                ommers: Vec::new(),
                withdrawals: Some(withdrawals.into()),
            },
        },
        vec![sender],
    );

    let evm_env = evm_config.evm_env(block.header()).expect("env");
    assert!(evm_env.spec.enables(evm2::SpecId::AMSTERDAM), "P1 runs evm2 Amsterdam");
    let evm = evm_config
        .block_executor_factory()
        .evm_with_database(genesis_state(&spec), evm_env);
    let ctx = evm_config.context_for_block(block.sealed_block()).expect("ctx");
    let mut executor = evm_config.block_executor_factory().create_executor(evm, ctx);
    executor.apply_pre_execution_changes().expect("pre-execution");
    let mut split = None;
    let tx = block.transactions_recovered().next().expect("one transaction");
    executor
        .execute_transaction_with_commit_condition(tx, |result, _| {
            split = Some((result.execution_gas_spent(), result.state_gas_spent()));
            CommitChanges::Yes
        })
        .map_err(|e| e.to_string())?;
    let (exec, state) = split.expect("executed");
    let inner = &executor.inner_mut().inner;
    let (block_regular, block_state) = (inner.block_regular_gas_used, inner.block_state_gas_used);
    let receipt = executor.receipts().last().expect("a receipt").clone();
    let output = executor.finish().map_err(|e| e.to_string())?;
    Ok(Probe {
        ok: receipt.success,
        used: receipt.cumulative_gas_used,
        exec,
        state,
        block_regular,
        block_state,
        block_gas_used: output.result.gas_used,
    })
}

fn probe(n: u32, gas: u64) -> Probe {
    probe_in(n, gas, None).unwrap_or_else(|e| panic!("N={n} gas={gas}: {e}"))
}

#[test]
fn profile1_deploy_size_boundary_equals_gov5() {
    // The new-account charge and the per-byte deposit (gov5's first checks).
    let s1 = probe(1, BIG).state;
    let s2 = probe(2, BIG).state;
    println!("N=1 state {s1}, N=2 state {s2}");
    assert_eq!(s2 - s1, 1530, "code deposit state gas per byte");
    assert_eq!(s1 - 1530, 183_600, "new-account state gas");

    // gov5's table: (n, gas, ok, receipt gasUsed, state gas, execution gas).
    let cases: [(u32, u64, bool, u64, u64, u64); 6] = [
        (10_827, CAP24, true, 16_776_276, 16_748_910, 27_366),
        (10_828, CAP24, false, CAP24, 0, CAP24),
        (16_384, BIG, true, 25_280_319, 25_251_120, 29_199),
        (24_576, BIG, true, 37_817_023, 37_784_880, 32_143),
        (65_536, BIG, true, 100_504_383, 100_453_680, 50_703),
        (65_537, BIG, false, CAP24, 0, CAP24),
    ];
    let mut differences = Vec::new();
    for (n, gas, ok, used, state, exec) in cases {
        let p = probe(n, gas);
        println!(
            "N={n} gas={gas} ok={} gasUsed={} exec={} state={} blockRegular={} blockState={} blockGasUsed={}",
            p.ok, p.used, p.exec, p.state, p.block_regular, p.block_state, p.block_gas_used
        );
        // The executor's counters are this transaction's split, and the
        // block's gas is the larger one (EIP-8037).
        assert_eq!((p.block_regular, p.block_state), (p.exec, p.state), "N={n}");
        assert_eq!(p.block_gas_used, p.exec.max(p.state), "N={n}");
        let ours = (p.ok, p.used, p.state, p.exec);
        let theirs = (ok, used, state, exec);
        if ours != theirs {
            differences.push(format!("N={n} gas={gas}: ours {ours:?} gov5 {theirs:?}"));
        }
    }
    assert!(differences.is_empty(), "differs from gov5:\n{}", differences.join("\n"));
}

/// The smallest gas limit at which 65,536 bytes deploy, and the 2^32-1 total
/// gas cap (in a block whose gas limit does not bind first).
#[test]
fn profile1_deploy_gas_thresholds() {
    // Binary search the smallest gasLimit at which N=65536 succeeds.
    let (mut lo, mut hi) = (CAP24, BIG);
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if probe(65_536, mid).ok { hi = mid } else { lo = mid }
    }
    let p = probe(65_536, hi);
    println!("N=65536 smallest gasLimit {hi}: {p:?}");

    // Largest N at gasLimit 2^24.
    let (mut lo, mut hi) = (1u32, 20_000u32);
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if probe(mid, CAP24).ok { lo = mid } else { hi = mid }
    }
    println!("gasLimit 2^24: largest N {lo}");

    // EIP-8037 total cap 2^32-1, in a block with gas limit 2^33.
    let at_cap = probe_in(1, (1 << 32) - 1, Some(1 << 33));
    let over_cap = probe_in(1, 1 << 32, Some(1 << 33));
    println!("gas 2^32-1: {at_cap:?}");
    println!("gas 2^32: {over_cap:?}");
    assert!(at_cap.is_ok_and(|p| p.ok));
    assert!(over_cap.is_err());
    // A transaction above the standard block's gas limit (480M) is refused.
    let over_block = probe_in(1, 480_000_001, None);
    println!("gas 480000001 in the 480M block: {over_block:?}");
    assert!(over_block.is_err());
}
