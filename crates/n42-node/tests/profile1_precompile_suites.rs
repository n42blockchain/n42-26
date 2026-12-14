//! Precompile conformance through this node's own Profile-1 executor.
//!
//! Every case runs on `n42_execution::N42EvmConfig`, built from a Profile-1
//! chain spec (the Amsterdam execution raised by `amsterdamTime`, AM1).
//! Library unit tests of the precompiles are not used. Each case is checked
//! three ways:
//!
//! (a) A direct call: the block's EVM calls the precompile from the test
//!     sender (evm2's system-call entry: no transaction envelope, no
//!     intrinsic gas, no cap) with exactly the expected precompile gas `G`
//!     (success, the expected output, `G` spent) and with `G - 1` (failure).
//!     A failure case gets 1,000,000 gas and must fail using all of it.
//! (b) The registry: the precompile is in the precompile set of the EVM the
//!     configuration builds for the block.
//! (c) Signed type-2 transactions in a Profile-1 block (block 1 on the
//!     genesis state: pre-execution system calls, the transactions, the block
//!     finished, as block import does):
//!     - a call to the precompile with the case input as calldata: success or
//!       failure, the output, and the receipt gas, `max(intrinsic + G,
//!       floor)` (intrinsic and EIP-7623 floor from the environment's own
//!       validation gas rules) on success and the whole gas limit on failure;
//!     - a call to a proxy contract that STATICCALLs the precompile with
//!       exactly `G` (success with the output) and `G - 1` (failure), which
//!       pins `G` even where the calldata floor hides it in the receipt; a
//!       failure case forwards 1,000,000 (the inner call fails, no return
//!       data).
//!
//! Cases whose transaction cannot exist on Profile 1 are classed, not
//! skipped: `max(intrinsic, floor)` above the EIP-7825 per-transaction cap
//! (2^24) must be refused by the executor (such a case is checked by (a)
//! and (b) only); `intrinsic + G` above that cap must fail (the precompile
//! cannot get `G` regular gas under EIP-8037).
//!
//! Sources. The edge cases below (P256VERIFY input-length boundaries, MODEXP
//! EIP-7823 bounds and EIP-7883 gas, ecrecover, bn254, blake2f and point
//! evaluation shapes) are written here and always run; the one P256
//! signature they use is Wycheproof `ecdsa_secp256r1_sha256_p1363_test.json`
//! #199 (Apache-2.0), as carried by EIP-7951's `assets/eip-7951/
//! test-vectors.json` (CC0). The public vector files are not committed
//! (go-ethereum's are LGPL-3.0, and the BLS MSM files are several MB); each
//! directory has a `MANIFEST.tsv` (`path`, `url`, `sha256`) checked here, and
//! the test is skipped when its variable is unset:
//!
//! - `N42_PRECOMPILE_VECTORS`: the 60 files every Profile-1 client runs,
//!   go-ethereum 91bc0a94 `core/vm/testdata/precompiles` (29, `geth/`) and
//!   execution-spec-tests 10eaa63d vector files (31, `eest/`): 2843 vectors.
//! - `N42_PRECOMPILE_VECTORS_EXTRA`: appendix, the EIP-2537 and EIP-7951
//!   assets of ethereum/EIPs 23492327 and c-kzg-4844 a751e2d9
//!   `tests/verify_kzg_proof`.
//!
//! The partner clients' shared vectors (gov5's P256VERIFY length vectors v2
//! and derived precompile vectors v1) are committed under
//! `testdata/profile1/shared-vectors` and always run.
//!
//! The chain spec comes from `N42_P1_GENESIS` when set (any Profile-1
//! genesis), else from gov5's standard genesis in `testdata/profile1/gov5/V10`.

use alloy_consensus::{BlockBody, Header, TxEip1559, transaction::Recovered};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, address, hex, keccak256};
use evm2::{
    SpecId,
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB, precompile::PrecompileProvider},
};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, profile1_chain_spec};
use n42_execution::N42EvmConfig;
use n42_tx_types::{Block, N42TxEnvelope};
use reth_chainspec::{ChainSpec, EthChainSpec, EthereumHardfork, EthereumHardforks};
use reth_ethereum_primitives::Transaction;
use reth_evm::{
    BlockExecutor, BlockExecutorFactory, CommitChanges, ConfigureEvm, EvmEnv as _,
    EvmTransactionValidationGasRules,
};
use reth_evm_ethereum::EvmFactory as _;
use reth_primitives_traits::RecoveredBlock;
use reth_testing_utils::generators::sign_tx_with_key_pair;
use secp256k1::{Keypair, SecretKey};
use serde_json::Value;
use sha2::Digest;
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Directory of the downloaded vector suites (see the module docs).
const VECTORS_ENV: &str = "N42_PRECOMPILE_VECTORS";
/// Optional path of the Profile-1 genesis to run on.
const GENESIS_ENV: &str = "N42_P1_GENESIS";
/// SHA-256 of gov5's standard genesis (as `profile1_vectors.rs` asserts).
const STANDARD_GENESIS_SHA256: &str =
    "eb23413935174d45d5f7569abffd22c6bc8c57e342d9cccbc4f76dc21ffeed0e";

const BASE_FEE: u64 = 1_000_000_000;
const TIP_CAP: u128 = 1_000_000_000;
const FEE_CAP: u128 = 2_000_000_000;
/// The harness contract's address in the test pre-state.
const HARNESS: Address = address!("0x00000000000000000000000000000000000c0de1");
/// Gas the harness forwards to a precompile in a failure case.
const FAILURE_FORWARD: u64 = 1_000_000;

/// Harness runtime code. Calldata: `gas (32) || address (32) || input`.
/// STATICCALLs `address` with exactly `gas` and the input, then returns
/// `success (32) || returndata`.
const HARNESS_CODE: &[u8] = &[
    0x60, 0x40, 0x36, 0x03, // size = CALLDATASIZE - 0x40
    0x80, 0x60, 0x40, 0x60, 0x00, 0x37, // CALLDATACOPY(0, 0x40, size)
    0x60, 0x00, 0x60, 0x00, 0x82, 0x60,
    0x00, // retSize 0, retOffset 0, argsSize, argsOffset 0
    0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0xfa, // STATICCALL(gas, address, ...)
    0x3d, 0x60, 0x00, 0x60, 0x20, 0x3e, // RETURNDATACOPY(0x20, 0, RETURNDATASIZE)
    0x60, 0x00, 0x52, // MSTORE(0, success)
    0x3d, 0x60, 0x20, 0x01, 0x60, 0x00, 0xf3, // RETURN(0, 0x20 + RETURNDATASIZE)
];

// Standard precompile addresses.
const ECRECOVER: Address = precompile(0x01);
const MODEXP: Address = precompile(0x05);
const BN254_ADD: Address = precompile(0x06);
const BN254_MUL: Address = precompile(0x07);
const BN254_PAIRING: Address = precompile(0x08);
const BLAKE2F: Address = precompile(0x09);
const POINT_EVALUATION: Address = precompile(0x0a);
const BLS12_G1ADD: Address = precompile(0x0b);
const BLS12_G1MSM: Address = precompile(0x0c);
const BLS12_G2ADD: Address = precompile(0x0d);
const BLS12_G2MSM: Address = precompile(0x0e);
const BLS12_PAIRING: Address = precompile(0x0f);
const BLS12_MAP_FP_TO_G1: Address = precompile(0x10);
const BLS12_MAP_FP2_TO_G2: Address = precompile(0x11);
const P256VERIFY: Address = address!("0x0000000000000000000000000000000000000100");
/// The Osaka set, which evm2's Amsterdam version keeps unchanged.
const STANDARD_SET: [Address; 18] = [
    precompile(0x01),
    precompile(0x02),
    precompile(0x03),
    precompile(0x04),
    MODEXP,
    BN254_ADD,
    BN254_MUL,
    BN254_PAIRING,
    BLAKE2F,
    POINT_EVALUATION,
    BLS12_G1ADD,
    BLS12_G1MSM,
    BLS12_G2ADD,
    BLS12_G2MSM,
    BLS12_PAIRING,
    BLS12_MAP_FP_TO_G1,
    BLS12_MAP_FP2_TO_G2,
    P256VERIFY,
];

const fn precompile(byte: u8) -> Address {
    let mut raw = [0u8; 20];
    raw[19] = byte;
    Address::new(raw)
}

/// EIP-7951's gas (Osaka).
const P256_GAS: u64 = 6900;
/// Wycheproof `ecdsa_secp256r1_sha256_p1363_test.json` #199 ("y-coordinate
/// of the public key has many trailing 0's"), a valid signature: it ends in
/// `80 00 00 00`, so an input cut by up to three bytes and zero-padded still
/// verifies.
const P256_VALID: &str = "2f77668a9dfbf8d5848b9eeb4a7145ca94c6ed9236e4a773f6dcafa5132b2f91\
664eb7ee6db84a34df3c86ea31389a5405badd5ca99231ff556d3e75a233e73a\
59f3c752e52eca46137642490a51560ce0badc678754b8f72e51a2901426a1bd\
3cf03d614d8939cfd499a07873fac281618f06b8ff87e8015c3f49726500493\
584fa174d791c72bf2ce3880a8960dd2a7c7a1338a82f85a9e59cdbde80000000";

// ---------------------------------------------------------------------------
// The Profile-1 executor.

fn sender_key() -> (Keypair, Address) {
    let secret = keccak256(b"n42-profile1-precompile-suites-sender");
    let key = Keypair::from_secret_key(&SecretKey::from_secret_bytes(secret.0).expect("key"));
    let address = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
    (key, address)
}

/// The Profile-1 genesis: `N42_P1_GENESIS`, else gov5's standard genesis.
fn genesis() -> (Value, String) {
    if let Some(path) = std::env::var_os(GENESIS_ENV) {
        let raw = std::fs::read(&path).expect("N42_P1_GENESIS");
        let sha = hex::encode(sha2::Sha256::digest(&raw));
        let label = format!("{} (sha256 {sha})", Path::new(&path).display());
        return (serde_json::from_slice(&raw).expect("genesis json"), label);
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/gov5/V10/standard_genesis.json");
    let raw = std::fs::read(&path).expect("standard genesis");
    assert_eq!(
        hex::encode(sha2::Sha256::digest(&raw)),
        STANDARD_GENESIS_SHA256
    );
    (
        serde_json::from_slice(&raw).expect("json"),
        "testdata/profile1/gov5/V10/standard_genesis.json".to_owned(),
    )
}

/// What one transaction did.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Out {
    ok: bool,
    gas_used: u64,
    output: Bytes,
}

/// One transaction to run: the target, the calldata and the gas limit.
struct Call {
    to: Address,
    input: Bytes,
    gas_limit: u64,
}

struct P1 {
    spec: Arc<ChainSpec>,
    evm_config: N42EvmConfig,
    state: CacheDB<EmptyDB>,
    key: Keypair,
    sender: Address,
    header: Header,
    rules: EvmTransactionValidationGasRules,
    /// EIP-7825: the regular gas a transaction can use.
    cap: u64,
    genesis: String,
    /// The precompiles of the EVM this configuration builds for the block
    /// (address, evm2 id).
    registry: BTreeMap<Address, String>,
}

impl P1 {
    fn new() -> Self {
        let (raw, genesis) = genesis();
        let (spec, _, _) = profile1_chain_spec(&raw).expect("a Profile-1 genesis");
        let spec = Arc::new(spec);
        let evm_config = N42EvmConfig::new(spec.clone());
        let (key, sender) = sender_key();
        let mut state = CacheDB::new(EmptyDB::default());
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
            state.insert_account_info(who, info);
            for (slot, value) in account.storage.iter().flatten() {
                state.insert_account_storage(
                    who,
                    &U256::from_be_bytes(slot.0),
                    &U256::from_be_bytes(value.0),
                );
            }
        }
        assert!(
            !spec.genesis.alloc.contains_key(&sender),
            "test sender is fresh"
        );
        assert!(
            !spec.genesis.alloc.contains_key(&HARNESS),
            "harness address is fresh"
        );
        state.insert_account_info(
            &sender,
            AccountInfo {
                balance: U256::MAX >> 2,
                ..Default::default()
            },
        );
        let code = Bytes::from_static(HARNESS_CODE);
        state.insert_account_info(
            &HARNESS,
            AccountInfo {
                code_hash: keccak256(&code),
                code: Some(Bytecode::new_raw(code)),
                ..Default::default()
            },
        );
        let header = Header {
            number: 1,
            timestamp: spec.genesis.timestamp + 8,
            parent_hash: spec.genesis_hash(),
            beneficiary: Address::repeat_byte(0xbe),
            gas_limit: spec.genesis.gas_limit,
            base_fee_per_gas: Some(BASE_FEE),
            parent_beacon_block_root: Some(B256::ZERO),
            mix_hash: B256::repeat_byte(0x42),
            withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            requests_hash: Some(PROFILE1_REQUESTS_HASH),
            slot_number: Some(1),
            ..Default::default()
        };
        let env = evm_config.evm_env(&header).expect("env");
        let rules = env.transaction_validation_gas_rules();
        let cap = rules.version.tx_gas_limit_cap;
        let registry = reth_evm::Evm::precompile_ids(&evm_config.evm_with_env(state.clone(), env))
            .into_iter()
            .map(|(address, id)| (address, format!("{id:?}")))
            .collect();
        Self {
            spec,
            evm_config,
            state,
            key,
            sender,
            header,
            rules,
            cap,
            genesis,
            registry,
        }
    }

    /// Calls `to` directly on the block's EVM (evm2's system-call entry: no
    /// transaction envelope, no intrinsic gas, no cap) from the test sender
    /// with exactly `gas`, one call per entry, state discarded.
    fn direct(&self, calls: &[(Address, Bytes, u64)]) -> Vec<Out> {
        let env = self.evm_config.evm_env(&self.header).expect("env");
        let mut evm = self.evm_config.evm_with_env(self.state.clone(), env);
        calls
            .iter()
            .map(|(to, input, gas)| {
                let tx = evm2::evm::SystemTx::new(*to, input.clone())
                    .with_caller(self.sender)
                    .with_gas_limit(*gas);
                let executed = evm.system_call(tx).expect("a direct call executes");
                let result = executed.result();
                Out {
                    ok: result.status,
                    gas_used: result.total_gas_spent - result.state_gas_spent,
                    output: result.output.clone(),
                }
            })
            .collect()
    }

    /// (intrinsic, floor) of a value-0 call from the test sender.
    fn intrinsic(&self, to: Address, input: &Bytes) -> (u64, u64) {
        let gas = self
            .rules
            .calculate(self.sender, TxKind::Call(to), U256::ZERO, input, 0, 0, 0);
        (gas.intrinsic_gas, gas.floor_gas)
    }

    /// Runs `calls` in order in one Profile-1 block (block 1 on the genesis
    /// state): pre-execution system calls, the transactions, then the block
    /// finished. A transaction the executor refuses gives `Err` and uses no
    /// nonce.
    fn run(&self, calls: &[Call]) -> Vec<Result<Out, String>> {
        let block = RecoveredBlock::new_unhashed(
            Block {
                header: self.header.clone(),
                body: BlockBody {
                    transactions: Vec::new(),
                    ommers: Vec::new(),
                    withdrawals: Some(Vec::new().into()),
                },
            },
            Vec::new(),
        );
        let env = self.evm_config.evm_env(block.header()).expect("env");
        let evm = self
            .evm_config
            .block_executor_factory()
            .evm_with_database(self.state.clone(), env);
        let ctx = self
            .evm_config
            .context_for_block(block.sealed_block())
            .expect("ctx");
        let mut executor = self
            .evm_config
            .block_executor_factory()
            .create_executor(evm, ctx);
        executor
            .apply_pre_execution_changes()
            .expect("pre-execution changes");
        let mut nonce = 0;
        let mut outs = Vec::with_capacity(calls.len());
        for call in calls {
            let tx: N42TxEnvelope = sign_tx_with_key_pair(
                self.key,
                Transaction::Eip1559(TxEip1559 {
                    chain_id: self.spec.chain().id(),
                    nonce,
                    gas_limit: call.gas_limit,
                    max_fee_per_gas: FEE_CAP,
                    max_priority_fee_per_gas: TIP_CAP,
                    to: TxKind::Call(call.to),
                    value: U256::ZERO,
                    access_list: Default::default(),
                    input: call.input.clone(),
                }),
            )
            .into();
            let mut seen = None;
            let result = executor.execute_transaction_with_commit_condition(
                Recovered::new_unchecked(&tx, self.sender),
                |result, _| {
                    seen = Some(Out {
                        ok: result.status,
                        gas_used: result.tx_gas_used(),
                        output: result.output.clone(),
                    });
                    CommitChanges::Yes
                },
            );
            match result {
                Ok(_) => {
                    nonce += 1;
                    let mut out = seen.expect("executed");
                    let receipt = executor.receipts().last().expect("a receipt");
                    assert_eq!(receipt.success, out.ok, "receipt status");
                    let before = executor
                        .receipts()
                        .iter()
                        .rev()
                        .nth(1)
                        .map_or(0, |r| r.cumulative_gas_used);
                    let receipt_gas = receipt.cumulative_gas_used - before;
                    assert_eq!(receipt_gas, out.gas_used, "receipt gas");
                    out.gas_used = receipt_gas;
                    outs.push(Ok(out));
                }
                Err(error) => outs.push(Err(error.to_string())),
            }
        }
        executor.finish().expect("the block finishes");
        outs
    }
}

// ---------------------------------------------------------------------------
// Cases and their checks.

#[derive(Debug, Clone)]
enum Expect {
    /// Success with this output and this precompile gas.
    Ok { output: Bytes, gas: u64 },
    /// The precompile fails (all gas given to it is consumed).
    Fail,
}

#[derive(Debug, Clone)]
struct Case {
    name: String,
    to: Address,
    input: Bytes,
    expect: Expect,
}

/// How a case relates to the Profile-1 transaction caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Normal,
    /// `max(intrinsic, floor)` exceeds the cap: the transaction is refused.
    NotIncludable,
    /// `intrinsic + G` exceeds the cap: the precompile runs out of gas.
    CapBound,
}

#[derive(Debug, Default)]
struct Tally {
    cases: usize,
    passes: usize,
    not_includable: usize,
    cap_bound: usize,
    /// Normal cases whose harness calls do not fit the cap (direct tx only).
    harness_skipped: usize,
    /// Cases classed `NotIncludable` or `CapBound`, with their gas.
    classed: Vec<String>,
    failures: Vec<String>,
    /// Per-case lines for the report (edge cases only).
    lines: Vec<String>,
}

fn words(len: usize) -> u64 {
    len.div_ceil(32) as u64
}

/// Memory expansion cost of `len` bytes.
fn memory_gas(len: usize) -> u64 {
    let w = words(len);
    3 * w + w * w / 512
}

fn calldata_for_harness(gas: u64, to: Address, input: &Bytes) -> Bytes {
    let mut data = Vec::with_capacity(64 + input.len());
    data.extend_from_slice(&U256::from(gas).to_be_bytes::<32>());
    data.extend_from_slice(B256::left_padding_from(to.as_slice()).as_slice());
    data.extend_from_slice(input);
    data.into()
}

fn short(bytes: &[u8]) -> String {
    let text = hex::encode(bytes);
    if text.len() > 200 {
        format!("{}..({} bytes)", &text[..200], bytes.len())
    } else {
        format!("0x{text}")
    }
}

fn describe(out: &Result<Out, String>) -> String {
    match out {
        Ok(out) => format!(
            "ok={} gasUsed={} output={}",
            out.ok,
            out.gas_used,
            short(&out.output)
        ),
        Err(e) => format!("refused: {e}"),
    }
}

/// Runs and checks `cases`, `chunk` at a time per block.
fn check(p1: &P1, cases: &[Case], keep_lines: bool) -> Tally {
    let mut tally = Tally::default();
    for chunk in cases.chunks(16) {
        let mut calls = Vec::new();
        // Per case: (class, index of its first call, its call count, direct gas limit,
        // intrinsic, floor).
        let mut plans = Vec::new();
        for case in chunk {
            let (intrinsic, floor) = p1.intrinsic(case.to, &case.input);
            let first = calls.len();
            let base = intrinsic.max(floor);
            let (class, limit) = if base > p1.cap {
                // Still sent (at the total cap) to see the refusal.
                (Class::NotIncludable, base)
            } else {
                match &case.expect {
                    Expect::Ok { gas, .. } if intrinsic + gas > p1.cap => {
                        (Class::CapBound, (intrinsic + gas).max(floor) + 100_000)
                    }
                    Expect::Ok { gas, .. } => (
                        Class::Normal,
                        ((intrinsic + gas).max(floor) + 100_000).min(p1.cap),
                    ),
                    Expect::Fail => (Class::Normal, (base + 1_000_000).min(p1.cap)),
                }
            };
            calls.push(Call {
                to: case.to,
                input: case.input.clone(),
                gas_limit: limit,
            });
            if class == Class::Normal {
                let forwards: Vec<u64> = match &case.expect {
                    Expect::Ok { gas, .. } if *gas > 0 => vec![*gas, gas - 1],
                    Expect::Ok { gas, .. } => vec![*gas],
                    Expect::Fail => vec![FAILURE_FORWARD],
                };
                for forward in forwards {
                    let data = calldata_for_harness(forward, case.to, &case.input);
                    let (hi, hf) = p1.intrinsic(HARNESS, &data);
                    let need =
                        hi + memory_gas(data.len() + 64) * 2 + forward + forward / 63 + 50_000;
                    if need.max(hf) <= p1.cap {
                        calls.push(Call {
                            to: HARNESS,
                            input: data,
                            gas_limit: need.max(hf),
                        });
                    }
                }
            }
            if class == Class::Normal && calls.len() - first == 1 {
                tally.harness_skipped += 1;
            }
            plans.push((class, first, calls.len() - first, limit, intrinsic, floor));
        }
        let outs = p1.run(&calls);
        // (a) The direct EVM call with exactly G, then G - 1 (a failure case:
        // FAILURE_FORWARD), per case in order.
        let direct_calls: Vec<(Address, Bytes, u64)> = chunk
            .iter()
            .flat_map(|case| {
                let gases = match &case.expect {
                    Expect::Ok { gas, .. } if *gas > 0 => vec![*gas, gas - 1],
                    Expect::Ok { gas, .. } => vec![*gas],
                    Expect::Fail => vec![FAILURE_FORWARD],
                };
                gases
                    .into_iter()
                    .map(|gas| (case.to, case.input.clone(), gas))
            })
            .collect();
        let mut direct = p1.direct(&direct_calls).into_iter();
        for (case, (class, first, count, limit, intrinsic, floor)) in chunk.iter().zip(plans) {
            tally.cases += 1;
            let outs = &outs[first..first + count];
            let mut problems = Vec::new();
            // (b) The registry of the block's EVM.
            if !p1.registry.contains_key(&case.to) {
                problems.push(format!(
                    "{} is not a precompile of the block's EVM",
                    case.to
                ));
            }
            // (a)
            let calls: Vec<Out> = match &case.expect {
                Expect::Ok { gas, .. } if *gas > 0 => direct.by_ref().take(2).collect(),
                _ => direct.by_ref().take(1).collect(),
            };
            match &case.expect {
                Expect::Ok { output, gas } => {
                    let exact = &calls[0];
                    if !exact.ok || exact.output != *output || exact.gas_used != *gas {
                        problems.push(format!(
                            "call with exactly G={gas}: expected ok output={}; got ok={} \
                             gasUsed={} output={}",
                            short(output),
                            exact.ok,
                            exact.gas_used,
                            short(&exact.output)
                        ));
                    }
                    if let Some(less) = calls.get(1)
                        && less.ok
                    {
                        problems.push(format!("call with G-1={}: succeeded", gas - 1));
                    }
                }
                Expect::Fail => {
                    if calls[0].ok || calls[0].gas_used != FAILURE_FORWARD {
                        problems.push(format!(
                            "call with {FAILURE_FORWARD}: expected failure using all of it; got \
                             ok={} gasUsed={}",
                            calls[0].ok, calls[0].gas_used
                        ));
                    }
                }
            }
            let call_line = calls
                .iter()
                .map(|c| format!("ok={} gas={}", c.ok, c.gas_used))
                .collect::<Vec<_>>()
                .join(", ");
            if class != Class::Normal {
                tally.classed.push(format!(
                    "{} ({class:?}: input {} bytes, intrinsic {intrinsic}, floor {floor}, {}; \
                     executor: {})",
                    case.name,
                    case.input.len(),
                    match &case.expect {
                        Expect::Ok { gas, .. } => format!("G {gas}"),
                        Expect::Fail => "failure case".to_owned(),
                    },
                    describe(&outs[0])
                ));
            }
            match class {
                Class::NotIncludable => {
                    tally.not_includable += 1;
                    if outs[0].is_ok() {
                        problems.push(format!(
                            "max(intrinsic {intrinsic}, floor {floor}) > cap {} but the tx was \
                             accepted: {}",
                            p1.cap,
                            describe(&outs[0])
                        ));
                    }
                }
                Class::CapBound => {
                    tally.cap_bound += 1;
                    if !matches!(&outs[0], Ok(out) if !out.ok) {
                        problems.push(format!(
                            "intrinsic {intrinsic} + G > cap {}: expected an out-of-gas \
                             failure, got {}",
                            p1.cap,
                            describe(&outs[0])
                        ));
                    }
                }
                Class::Normal => check_normal(case, outs, limit, intrinsic, floor, &mut problems),
            }
            if keep_lines {
                let direct = describe(&outs[0]);
                let harness: Vec<String> = outs[1..]
                    .iter()
                    .map(|o| match o {
                        Ok(o) => format!("flag={}", o.output.get(31).copied().unwrap_or(0xff)),
                        Err(e) => format!("refused: {e}"),
                    })
                    .collect();
                tally.lines.push(format!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} |",
                    case.name,
                    case.input.len(),
                    match &case.expect {
                        Expect::Ok { output, gas } => format!("ok, G={gas}, out={}", short(output)),
                        Expect::Fail => "fail".to_owned(),
                    },
                    call_line,
                    intrinsic,
                    direct,
                    harness.join(", "),
                    if problems.is_empty() { "PASS" } else { "FAIL" }
                ));
            }
            if problems.is_empty() {
                tally.passes += 1;
            } else {
                tally.failures.push(format!(
                    "{} ({:?}) input=0x{}\n    {}",
                    case.name,
                    class,
                    hex::encode(&case.input),
                    problems.join("\n    ")
                ));
            }
        }
    }
    tally
}

fn check_normal(
    case: &Case,
    outs: &[Result<Out, String>],
    limit: u64,
    intrinsic: u64,
    floor: u64,
    problems: &mut Vec<String>,
) {
    let direct = match &outs[0] {
        Ok(out) => out,
        Err(e) => {
            problems.push(format!("tx to precompile refused: {e}"));
            return;
        }
    };
    let harness = |i: usize| -> Option<(bool, Bytes)> {
        let out = outs.get(i)?.as_ref().ok()?;
        if !out.ok || out.output.len() < 32 {
            return Some((false, Bytes::from_static(b"harness failed")));
        }
        Some((out.output[31] == 1, out.output.slice(32..)))
    };
    match &case.expect {
        Expect::Ok { output, gas } => {
            let want_gas = (intrinsic + gas).max(floor);
            if !direct.ok || direct.output != *output || direct.gas_used != want_gas {
                problems.push(format!(
                    "tx to precompile: expected ok=true gasUsed={want_gas} (intrinsic {intrinsic} + G {gas}, \
                     floor {floor}) output={}; got {}",
                    short(output),
                    describe(&outs[0])
                ));
            }
            if let Some((flag, ret)) = harness(1)
                && (!flag || ret != *output)
            {
                problems.push(format!(
                    "proxy tx with exactly G={gas}: expected success with the output; got \
                     flag={flag} return={}",
                    short(&ret)
                ));
            }
            if *gas > 0
                && let Some((true, _)) = harness(2)
            {
                problems.push(format!(
                    "proxy tx with G-1={}: expected failure, got success (precompile gas below \
                     {gas})",
                    gas - 1
                ));
            }
        }
        Expect::Fail => {
            if direct.ok || direct.gas_used != limit {
                problems.push(format!(
                    "tx to precompile: expected failure using all {limit} gas; got {}",
                    describe(&outs[0])
                ));
            }
            if let Some((flag, ret)) = harness(1)
                && (flag || !ret.is_empty())
            {
                problems.push(format!(
                    "proxy tx: expected the inner call to fail with no return data; got \
                     flag={flag} return={}",
                    short(&ret)
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// MODEXP: EIP-7823 bounds and EIP-7883 gas, computed here.

/// `input[offset..offset + len]`, zero-padded past the input's end.
fn padded(input: &[u8], offset: usize, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            offset
                .checked_add(i)
                .and_then(|at| input.get(at))
                .copied()
                .unwrap_or(0)
        })
        .collect()
}

/// The three MODEXP length words (saturated to `u64`).
fn modexp_lengths(input: &[u8]) -> (u64, u64, u64) {
    let word = |i: usize| {
        let value = U256::from_be_slice(&padded(input, 32 * i, 32));
        u64::try_from(value).unwrap_or(u64::MAX)
    };
    (word(0), word(1), word(2))
}

/// Whether EIP-7823 (each length at most 1024 bytes) refuses the input.
fn modexp_over_bound(input: &[u8]) -> bool {
    let (b, e, m) = modexp_lengths(input);
    b > 1024 || e > 1024 || m > 1024
}

/// EIP-7883 gas of a MODEXP input within the EIP-7823 bounds.
fn modexp_gas(input: &[u8]) -> u64 {
    let (base_len, exp_len, mod_len) = modexp_lengths(input);
    let max_len = base_len.max(mod_len);
    let words = max_len.div_ceil(8);
    let complexity = if max_len > 32 { 2 * words * words } else { 16 };
    let head = U256::from_be_slice(&padded(
        input,
        96 + base_len as usize,
        exp_len.min(32) as usize,
    ));
    let head_bits = head.bit_len() as u64;
    let iterations = if exp_len <= 32 {
        head_bits.saturating_sub(1)
    } else {
        16 * (exp_len - 32) + head_bits.saturating_sub(1)
    };
    (complexity * iterations.max(1)).max(500)
}

fn modexp_input(base: &[u8], exp: &[u8], modulus: &[u8]) -> Bytes {
    let mut data = Vec::new();
    for len in [base.len(), exp.len(), modulus.len()] {
        data.extend_from_slice(&U256::from(len).to_be_bytes::<32>());
    }
    data.extend_from_slice(base);
    data.extend_from_slice(exp);
    data.extend_from_slice(modulus);
    data.into()
}

/// `n` bytes: zeros ending in `last`.
fn ending(n: usize, last: u8) -> Vec<u8> {
    let mut v = vec![0u8; n];
    if n > 0 {
        v[n - 1] = last;
    }
    v
}

// ---------------------------------------------------------------------------
// Always-run tests.

/// The evm2 spec of a Profile-1 block and the precompiles active in it.
#[test]
fn profile1_executor_runs_amsterdam_with_the_osaka_precompile_set() {
    let p1 = P1::new();
    let env = p1.evm_config.evm_env(&p1.header).expect("env");
    // AM1: evm2's Amsterdam through `amsterdamTime`, while reth's Amsterdam
    // hardfork is off in the chain spec.
    assert_eq!(env.spec_id(), SpecId::AMSTERDAM);
    assert_eq!(p1.spec.genesis.config.amsterdam_time, Some(0));
    assert!(
        !p1.spec
            .is_amsterdam_active_at_timestamp(p1.header.timestamp)
    );
    assert!(p1.spec.is_osaka_active_at_timestamp(p1.header.timestamp));
    assert!(p1.spec.hardforks.get(EthereumHardfork::Amsterdam).is_none());
    assert_eq!(p1.cap, 1 << 24, "EIP-7825 regular gas cap");

    // The registry of the EVM the configuration builds for the block, and
    // the factory's map for the same spec: the same set.
    let active: Vec<(Address, String)> =
        p1.registry.iter().map(|(a, id)| (*a, id.clone())).collect();
    let precompiles = p1.evm_config.evm_factory().precompiles(env.spec_id());
    let mut from_factory: Vec<(Address, String)> = PrecompileProvider::precompile_ids(&precompiles)
        .into_iter()
        .map(|(address, id)| (address, format!("{id:?}")))
        .collect();
    from_factory.sort();
    assert_eq!(active, from_factory);
    println!("genesis: {}", p1.genesis);
    println!(
        "spec: {:?}; active precompiles ({}):",
        env.spec_id(),
        active.len()
    );
    for (address, id) in &active {
        println!("  {address} {id}");
    }
    let addresses: Vec<Address> = active.iter().map(|(a, _)| *a).collect();
    for want in STANDARD_SET {
        assert!(addresses.contains(&want), "{want} is not active");
    }
    // The exact set (whether N42's own addresses are active on Profile 1) is
    // asserted by the tests that own it; here only the Osaka set must be
    // active, and anything beyond it is reported.
    let extra: Vec<&Address> = addresses
        .iter()
        .filter(|a| !STANDARD_SET.contains(a))
        .collect();
    println!("beyond the Osaka set: {extra:?}");
}

fn edge_cases() -> Vec<Case> {
    let ok = |name: &str, to, input: Vec<u8>, output: Vec<u8>, gas| Case {
        name: name.to_owned(),
        to,
        input: input.into(),
        expect: Expect::Ok {
            output: output.into(),
            gas,
        },
    };
    let fail = |name: &str, to, input: Vec<u8>| Case {
        name: name.to_owned(),
        to,
        input: input.into(),
        expect: Expect::Fail,
    };
    let one = ending(32, 1);
    let valid = hex::decode(P256_VALID).expect("hex");
    assert_eq!(valid.len(), 160);
    let mut invalid = valid.clone();
    invalid[63] ^= 1; // r
    let with = |extra: &[u8]| [valid.as_slice(), extra].concat();

    let mut cases = vec![
        // P256VERIFY (EIP-7951): any input length other than 160 returns
        // empty output and still costs 6900.
        ok("p256/len0", P256VERIFY, vec![], vec![], P256_GAS),
        ok("p256/len1", P256VERIFY, vec![0x01], vec![], P256_GAS),
        ok(
            "p256/len157 (valid minus its 3 zero bytes)",
            P256VERIFY,
            valid[..157].to_vec(),
            vec![],
            P256_GAS,
        ),
        ok(
            "p256/len159 (valid minus its last zero byte)",
            P256VERIFY,
            valid[..159].to_vec(),
            vec![],
            P256_GAS,
        ),
        ok(
            "p256/len160 valid",
            P256VERIFY,
            valid.clone(),
            one.clone(),
            P256_GAS,
        ),
        ok(
            "p256/len160 invalid (r bit flipped)",
            P256VERIFY,
            invalid,
            vec![],
            P256_GAS,
        ),
        ok(
            "p256/len161 (valid + 0x00)",
            P256VERIFY,
            with(&[0x00]),
            vec![],
            P256_GAS,
        ),
        ok(
            "p256/len161 (valid + 0x01)",
            P256VERIFY,
            with(&[0x01]),
            vec![],
            P256_GAS,
        ),
        ok(
            "p256/len192 (valid + 32 zero bytes)",
            P256VERIFY,
            with(&[0u8; 32]),
            vec![],
            P256_GAS,
        ),
        // ecrecover: bad inputs return empty output for 3000.
        ok("ecrecover/empty", ECRECOVER, vec![], vec![], 3000),
        ok(
            "ecrecover/128 zero bytes",
            ECRECOVER,
            vec![0; 128],
            vec![],
            3000,
        ),
        ok(
            "ecrecover/v=29",
            ECRECOVER,
            [ending(32, 1), ending(32, 29), ending(32, 1), ending(32, 1)].concat(),
            vec![],
            3000,
        ),
        // bn254 (EIP-196/197, EIP-1108 gas).
        ok("bn254add/empty", BN254_ADD, vec![], vec![0; 64], 150),
        ok(
            "bn254add/G+0",
            BN254_ADD,
            [ending(32, 1), ending(32, 2)].concat(),
            [ending(32, 1), ending(32, 2)].concat(),
            150,
        ),
        fail(
            "bn254add/(1,3) not on curve",
            BN254_ADD,
            [ending(32, 1), ending(32, 3)].concat(),
        ),
        ok(
            "bn254mul/G*0",
            BN254_MUL,
            [ending(32, 1), ending(32, 2)].concat(),
            vec![0; 64],
            6000,
        ),
        fail(
            "bn254mul/(1,3) not on curve",
            BN254_MUL,
            [ending(32, 1), ending(32, 3), ending(32, 1)].concat(),
        ),
        ok(
            "bn254pairing/empty",
            BN254_PAIRING,
            vec![],
            one.clone(),
            45_000,
        ),
        ok(
            "bn254pairing/one zero pair",
            BN254_PAIRING,
            vec![0; 192],
            one.clone(),
            79_000,
        ),
        fail("bn254pairing/191 bytes", BN254_PAIRING, vec![0; 191]),
        // blake2f (EIP-152): exactly 213 bytes, final flag 0 or 1.
        fail("blake2f/212 bytes", BLAKE2F, vec![0; 212]),
        fail("blake2f/214 bytes", BLAKE2F, vec![0; 214]),
        fail("blake2f/final flag 2", BLAKE2F, ending(213, 2)),
        // Point evaluation: exactly 192 bytes, versioned hash of the commitment.
        fail("kzg/191 bytes", POINT_EVALUATION, vec![0; 191]),
        fail(
            "kzg/192 zero bytes (version byte 0)",
            POINT_EVALUATION,
            vec![0; 192],
        ),
    ];
    // MODEXP: EIP-7823 bounds (1024 bytes per length), EIP-7883 gas.
    let modexp = |name: &str, input: Bytes, output: Vec<u8>| {
        if modexp_over_bound(&input) {
            Case {
                name: name.to_owned(),
                to: MODEXP,
                input,
                expect: Expect::Fail,
            }
        } else {
            let gas = modexp_gas(&input);
            Case {
                name: name.to_owned(),
                to: MODEXP,
                input,
                expect: Expect::Ok {
                    output: output.into(),
                    gas,
                },
            }
        }
    };
    cases.extend([
        modexp(
            "modexp/3^1 mod 5 (gas floor 500)",
            modexp_input(&[3], &[1], &[5]),
            vec![3],
        ),
        modexp(
            "modexp/base_len 1024",
            modexp_input(&ending(1024, 2), &[3], &[7]),
            vec![1],
        ),
        modexp(
            "modexp/base_len 1025",
            modexp_input(&ending(1025, 2), &[3], &[7]),
            vec![],
        ),
        modexp(
            "modexp/exp_len 1024",
            modexp_input(&[2], &ending(1024, 3), &[7]),
            vec![1],
        ),
        modexp(
            "modexp/exp_len 1025",
            modexp_input(&[2], &ending(1025, 3), &[7]),
            vec![],
        ),
        modexp(
            "modexp/mod_len 1024",
            modexp_input(&[2], &[3], &ending(1024, 7)),
            ending(1024, 1),
        ),
        modexp(
            "modexp/mod_len 1025",
            modexp_input(&[2], &[3], &ending(1025, 7)),
            vec![],
        ),
        modexp(
            "modexp/declared base_len 1025, no data, mod_len 0",
            [U256::from(1025).to_be_bytes::<32>(), [0; 32], [0; 32]]
                .concat()
                .into(),
            vec![],
        ),
        modexp(
            "modexp/declared base_len 2^255",
            [
                [vec![0x80], vec![0; 31]].concat(),
                vec![0; 32],
                ending(32, 1),
            ]
            .concat()
            .into(),
            vec![],
        ),
    ]);
    cases
}

/// Length boundaries and edge shapes of the precompiles, through the
/// Profile-1 executor.
#[test]
fn profile1_precompile_edge_cases() {
    let p1 = P1::new();
    let cases = edge_cases();
    let tally = check(&p1, &cases, true);
    println!(
        "| case | input bytes | expected | (a) call (G, G-1) | intrinsic | tx to precompile | (c) \
         proxy tx (G, G-1) | result |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    for line in &tally.lines {
        println!("{line}");
    }
    assert_eq!(tally.cases, cases.len());
    assert!(
        tally.failures.is_empty(),
        "{} of {} edge cases differ:\n{}",
        tally.failures.len(),
        tally.cases,
        tally.failures.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Cross-client ecrecover probes (coordinator 12-14): 15 inputs whose outputs
// two independent implementations and gov5 agree on (high-s, r/s bounds,
// v-word high bytes, short and long input). Every one returns success for
// 3000 gas; the output is the recovered address word or empty.

/// (probe, input hex, expected output hex).
const ECRECOVER_PROBES: &[(&str, &str, &str)] = &[
    (
        "high_s (s'=N-s, v flipped)",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001bec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f9d9c70d7a4944886a26d664ead0eb34b4d04ff001c589cc2c228ecba1bb45c237",
        "000000000000000000000000fd5de5cf1b54d7c844f7ece006b067c680f69e2c",
    ),
    (
        "flip_last_byte_of_s",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f92638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0b",
        "000000000000000000000000aedb8849fbf54e5a20f87c866d1a58f05741e91e",
    ),
    (
        "flip_last_byte_of_r",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f82638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0a",
        "000000000000000000000000e0ac534387114d07e87aa58076ecc94a74d5bf53",
    ),
    (
        "flip_first_byte_of_hash",
        "04051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f92638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0a",
        "000000000000000000000000bdd44193bb2556f64d711edd7cf956c20f3be582",
    ),
    (
        "r=0",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001c00000000000000000000000000000000000000000000000000000000000000002638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0a",
        "",
    ),
    (
        "s=0",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f90000000000000000000000000000000000000000000000000000000000000000",
        "",
    ),
    (
        "r=N",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd03641412638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0a",
        "",
    ),
    (
        "s=N",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f9fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141",
        "",
    ),
    (
        "s=N-1",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f9fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364140",
        "00000000000000000000000012914873ee24a0fbfc4e58750e5ae7d124d4ecd8",
    ),
    (
        "v=27 with nonzero v-word high byte",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084010000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f92638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0a",
        "",
    ),
    (
        "v=0 (raw recid)",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d0840000000000000000000000000000000000000000000000000000000000000001ec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f92638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0a",
        "",
    ),
    (
        "v=1 (raw recid)",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d0840000000000000000000000000000000000000000000000000000000000000001ec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f92638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0a",
        "",
    ),
    (
        "truncated to 97 bytes",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f926",
        "000000000000000000000000e61e1fc4574ee3890135a5632dd19d08d7d26e5b",
    ),
    (
        "valid + 32 trailing bytes",
        "05051e4f8b0d2063dca8bd77f53b4ab704fbe3fe07e13517ece4b0588045d084000000000000000000000000000000000000000000000000000000000000001cec74131dea6662607cc5b75270f93d785f8bec131b83be829470f280e15fa7f92638f285b6bb7795d9299b152f14cb49ea5eece4e9bed40f9d4392eb14f07f0aabababababababababababababababababababababababababababababababab",
        "000000000000000000000000fd5de5cf1b54d7c844f7ece006b067c680f69e2c",
    ),
    ("empty input", "", ""),
];

#[test]
fn profile1_ecrecover_cross_client_probes() {
    let p1 = P1::new();
    let cases: Vec<Case> = ECRECOVER_PROBES
        .iter()
        .map(|(name, input, output)| Case {
            name: format!("ecrecover probe/{name}"),
            to: ECRECOVER,
            input: hex::decode(input).expect("hex").into(),
            expect: Expect::Ok {
                output: hex::decode(output).expect("hex").into(),
                gas: 3000,
            },
        })
        .collect();
    assert_eq!(cases.len(), 15);
    let tally = check(&p1, &cases, false);
    assert_eq!(tally.cases, cases.len());
    assert!(
        tally.failures.is_empty(),
        "{} of {} ecrecover probes differ:\n{}",
        tally.failures.len(),
        tally.cases,
        tally.failures.join("\n")
    );
}

// ---------------------------------------------------------------------------
// The downloaded suites.

/// A vector directory with every file of its `MANIFEST.tsv` (`path`, `url`,
/// `sha256`) checked; `None` when `env` is unset.
fn vectors(env: &str) -> Option<(PathBuf, BTreeMap<String, String>)> {
    let root = PathBuf::from(std::env::var_os(env)?);
    let manifest = std::fs::read_to_string(root.join("MANIFEST.tsv")).expect("MANIFEST.tsv");
    let mut sources = BTreeMap::new();
    for line in manifest.lines().skip(1) {
        let fields: Vec<&str> = line.split('\t').collect();
        let [path, url, sha] = fields[..] else {
            panic!("manifest line {line:?}")
        };
        let raw = std::fs::read(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(
            hex::encode(sha2::Sha256::digest(&raw)),
            sha,
            "{path} changed"
        );
        sources.insert(path.to_owned(), url.to_owned());
    }
    Some((root, sources))
}

fn json_vectors(root: &Path, path: &str) -> Vec<Value> {
    let raw = std::fs::read(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_slice::<Value>(&raw)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .as_array()
        .unwrap_or_else(|| panic!("{path} is not a list"))
        .clone()
}

fn field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{key} in {v}"))
}

/// A `Gas` field: go-ethereum writes a decimal string, EEST and the EIP
/// assets a number.
fn gas_field(v: &Value, key: &str) -> Option<u64> {
    match v.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// How a file's gas is taken.
#[derive(Clone, Copy)]
enum GasRule {
    /// The file's `Gas`.
    File,
    /// A fixed gas (the file's value is a superseded schedule).
    Fixed(u64),
    /// The EIP-7883 oracle here, with EIP-7823 bounds; where the file gives
    /// Osaka gas (`key`), the oracle must reproduce it.
    Modexp(Option<&'static str>),
}

/// Cases of a file of `Input`/`Expected`/`Gas` vectors, or of
/// `Input`/`ExpectedError` vectors (`fail-*`), with notes on gas overrides.
fn vector_cases(
    root: &Path,
    path: &str,
    to: Address,
    rule: GasRule,
    notes: &mut Vec<String>,
) -> Vec<Case> {
    let failing = Path::new(path)
        .file_name()
        .is_some_and(|f| f.to_string_lossy().starts_with("fail-"));
    let mut cases = Vec::new();
    let mut overridden = 0usize;
    for vector in json_vectors(root, path) {
        let input: Bytes = hex::decode(field(&vector, "Input"))
            .expect("Input hex")
            .into();
        let name = format!("{path}: {}", field(&vector, "Name"));
        if failing {
            assert!(
                vector.get("ExpectedError").is_some(),
                "{name}: ExpectedError"
            );
            cases.push(Case {
                name,
                to,
                input,
                expect: Expect::Fail,
            });
            continue;
        }
        let output: Bytes = hex::decode(field(&vector, "Expected"))
            .expect("Expected hex")
            .into();
        let expect = match rule {
            GasRule::File => Expect::Ok {
                output,
                gas: gas_field(&vector, "Gas").expect("Gas"),
            },
            GasRule::Fixed(gas) => {
                if gas_field(&vector, "Gas") != Some(gas) {
                    overridden += 1;
                }
                Expect::Ok { output, gas }
            }
            GasRule::Modexp(_) if modexp_over_bound(&input) => {
                notes.push(format!(
                    "{name}: a length is over 1024 bytes, failure per EIP-7823"
                ));
                Expect::Fail
            }
            GasRule::Modexp(key) => {
                let gas = modexp_gas(&input);
                if let Some(key) = key {
                    let file = gas_field(&vector, key).expect("Osaka gas");
                    assert_eq!(
                        gas, file,
                        "{name}: the EIP-7883 oracle against the file's {key}"
                    );
                }
                Expect::Ok { output, gas }
            }
        };
        cases.push(Case {
            name,
            to,
            input,
            expect,
        });
    }
    if overridden > 0 {
        notes.push(format!(
            "{path}: {overridden} vectors carry a superseded Gas; checked against EIP-7951's 6900"
        ));
    }
    cases
}

/// A KZG proof check `(commitment, z, y, proof) -> true | false | null` as a
/// point-evaluation call: success with `FIELD_ELEMENTS_PER_BLOB ||
/// BLS_MODULUS` at 50000 gas for true, a failure otherwise.
fn kzg_case(name: String, commitment: &str, z: &str, y: &str, proof: &str, output: &Value) -> Case {
    const BLS_MODULUS: &str = "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001";
    let decode = |what: &str, text: &str| {
        hex::decode(text.trim_matches('\'')).unwrap_or_else(|e| panic!("{name}: {what}: {e}"))
    };
    let commitment = decode("commitment", commitment);
    let mut hash = sha2::Sha256::digest(&commitment);
    hash[0] = 0x01;
    let input: Bytes = [
        hash.to_vec(),
        decode("z", z),
        decode("y", y),
        commitment,
        decode("proof", proof),
    ]
    .concat()
    .into();
    let expect = if *output == Value::Bool(true) {
        Expect::Ok {
            output: [
                U256::from(4096).to_be_bytes::<32>().to_vec(),
                hex::decode(BLS_MODULUS).unwrap(),
            ]
            .concat()
            .into(),
            gas: 50_000,
        }
    } else {
        Expect::Fail
    };
    Case {
        name: format!("{name} (output {output})"),
        to: POINT_EVALUATION,
        input,
        expect,
    }
}

/// EEST `go_kzg_4844_verify_kzg_proof.json`: `{input: {commitment, z, y,
/// proof}, output, name}`.
fn eest_kzg_cases(root: &Path, path: &str) -> Vec<Case> {
    json_vectors(root, path)
        .iter()
        .map(|v| {
            let input = &v["input"];
            let text = |key: &str| {
                input[key]
                    .as_str()
                    .unwrap_or_else(|| panic!("{key} in {v}"))
            };
            kzg_case(
                format!("{path}: {}", field(v, "name")),
                text("commitment"),
                text("z"),
                text("y"),
                text("proof"),
                &v["output"],
            )
        })
        .collect()
}

/// c-kzg-4844 `tests/verify_kzg_proof/*/data.yaml` (appendix source).
fn ckzg_cases(root: &Path, dir: &str) -> Vec<Case> {
    let mut names: Vec<_> = std::fs::read_dir(root.join(dir))
        .expect("kzg dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let text = std::fs::read_to_string(root.join(dir).join(&name).join("data.yaml"))
                .expect("data.yaml");
            let value = |key: &str| -> String {
                let line = text
                    .lines()
                    .find(|l| l.trim_start().starts_with(&format!("{key}:")))
                    .unwrap_or_else(|| panic!("{name}: {key}"));
                line.split_once(':').unwrap().1.trim().to_owned()
            };
            let output: Value = serde_json::from_str(&value("output")).expect("output");
            kzg_case(
                format!("{dir}/{name}"),
                &value("commitment"),
                &value("z"),
                &value("y"),
                &value("proof"),
                &output,
            )
        })
        .collect()
}

/// Runs one file's cases and adds its row: `| file | vectors | pass | fail |
/// not includable | cap-bound | proxy skipped | source |`.
fn run_file(
    p1: &P1,
    path: &str,
    source: &str,
    cases: Vec<Case>,
    notes: Vec<String>,
    report: &mut String,
    failures: &mut Vec<String>,
) -> (usize, usize) {
    let tally = check(p1, &cases, false);
    writeln!(
        report,
        "| {path} | {} | {} | {} | {} | {} | {} | {source} |",
        tally.cases,
        tally.passes,
        tally.failures.len(),
        tally.not_includable,
        tally.cap_bound,
        tally.harness_skipped
    )
    .unwrap();
    for classed in &tally.classed {
        writeln!(report, "|  | classed: {classed} | | | | | | |").unwrap();
    }
    for note in notes {
        writeln!(report, "|  | note: {note} | | | | | | |").unwrap();
    }
    failures.extend(tally.failures);
    (tally.cases, tally.passes)
}

const REPORT_HEADER: &str = "| file | vectors | pass | fail | not includable (call only) | \
                             cap-bound | proxy skipped | source |\n|---|---|---|---|---|---|---|---|";

/// The 60 files every Profile-1 client runs: go-ethereum 91bc0a94
/// `core/vm/testdata/precompiles` (29 files, `geth/`) and EEST 10eaa63d
/// vector files (31, `eest/`), from `N42_PRECOMPILE_VECTORS`; skipped when
/// unset. Each vector runs (a) as a direct call, (b) against the registry of
/// the block's EVM and (c) as signed transactions in a Profile-1 block.
#[test]
fn profile1_precompile_public_suites() {
    let Some((root, sources)) = vectors(VECTORS_ENV) else {
        eprintln!("{VECTORS_ENV} is unset: the public precompile suites are skipped");
        return;
    };
    let p1 = P1::new();
    println!("genesis: {}", p1.genesis);
    let mut files: Vec<(String, Address, GasRule)> = Vec::new();
    for (name, to) in [
        ("blsG1Add", BLS12_G1ADD),
        ("blsG1Mul", BLS12_G1MSM),
        ("blsG1MultiExp", BLS12_G1MSM),
        ("blsG2Add", BLS12_G2ADD),
        ("blsG2Mul", BLS12_G2MSM),
        ("blsG2MultiExp", BLS12_G2MSM),
        ("blsPairing", BLS12_PAIRING),
        ("blsMapG1", BLS12_MAP_FP_TO_G1),
        ("blsMapG2", BLS12_MAP_FP2_TO_G2),
    ] {
        files.push((format!("geth/{name}.json"), to, GasRule::File));
        files.push((format!("geth/fail-{name}.json"), to, GasRule::File));
    }
    files.push((
        "geth/pointEvaluation.json".into(),
        POINT_EVALUATION,
        GasRule::File,
    ));
    files.push(("geth/p256Verify.json".into(), P256VERIFY, GasRule::File));
    files.push(("geth/modexp.json".into(), MODEXP, GasRule::Modexp(None)));
    files.push((
        "geth/modexp_eip2565.json".into(),
        MODEXP,
        GasRule::Modexp(None),
    ));
    files.push((
        "geth/modexp_eip7883.json".into(),
        MODEXP,
        GasRule::Modexp(Some("Gas")),
    ));
    for (name, to) in [
        ("ecRecover", ECRECOVER),
        ("bn256Add", BN254_ADD),
        ("bn256ScalarMul", BN254_MUL),
        ("bn256Pairing", BN254_PAIRING),
        ("blake2F", BLAKE2F),
        ("fail-blake2f", BLAKE2F),
    ] {
        files.push((format!("geth/{name}.json"), to, GasRule::File));
    }
    for (name, to) in [
        ("add_G1_bls", BLS12_G1ADD),
        ("mul_G1_bls", BLS12_G1MSM),
        ("msm_G1_bls", BLS12_G1MSM),
        ("add_G2_bls", BLS12_G2ADD),
        ("mul_G2_bls", BLS12_G2MSM),
        ("msm_G2_bls", BLS12_G2MSM),
        ("pairing_check_bls", BLS12_PAIRING),
        ("map_fp_to_G1_bls", BLS12_MAP_FP_TO_G1),
        ("map_fp2_to_G2_bls", BLS12_MAP_FP2_TO_G2),
    ] {
        files.push((format!("eest/eip2537/{name}.json"), to, GasRule::File));
        files.push((format!("eest/eip2537/fail-{name}.json"), to, GasRule::File));
    }
    files.push((
        "eest/eip7883/vectors.json".into(),
        MODEXP,
        GasRule::Modexp(Some("GasNew")),
    ));
    files.push((
        "eest/eip7883/legacy.json".into(),
        MODEXP,
        GasRule::Modexp(None),
    ));
    for name in [
        "k_and_s",
        "modified_r_s",
        "public_key",
        "shamir_multiplication",
        "signature_specific",
        "small_large_r_s",
        "special_case_hash",
        "special_case_r_s",
        "special_points",
        "u1_u2",
    ] {
        files.push((
            format!("eest/eip7951/secp256r1_{name}.json"),
            P256VERIFY,
            GasRule::File,
        ));
    }

    let mut report = String::new();
    let mut failures = Vec::new();
    let (mut total, mut passed, mut file_count) = (0, 0, 0);
    for (path, to, rule) in &files {
        let source = sources
            .get(path)
            .unwrap_or_else(|| panic!("{path} is not in the manifest"));
        let mut notes = Vec::new();
        let cases = vector_cases(&root, path, *to, *rule, &mut notes);
        let (n, p) = run_file(&p1, path, source, cases, notes, &mut report, &mut failures);
        total += n;
        passed += p;
        file_count += 1;
    }
    let kzg = "eest/eip4844/go_kzg_4844_verify_kzg_proof.json";
    let (n, p) = run_file(
        &p1,
        kzg,
        &sources[kzg],
        eest_kzg_cases(&root, kzg),
        Vec::new(),
        &mut report,
        &mut failures,
    );
    total += n;
    passed += p;
    file_count += 1;
    assert_eq!(file_count, sources.len(), "every manifest file runs");
    assert_eq!(file_count, 60);

    println!("{REPORT_HEADER}");
    print!("{report}");
    println!(
        "TOTAL files {file_count} vectors {total} pass {passed} fail {}",
        failures.len()
    );
    for failure in &failures {
        println!("FAILURE {failure}");
    }
    assert!(
        failures.is_empty(),
        "{} vectors differ (see FAILURE lines)",
        failures.len()
    );
}

/// Appendix sources (`N42_PRECOMPILE_VECTORS_EXTRA`; skipped when unset):
/// the EIP-2537 and EIP-7951 assets of ethereum/EIPs 23492327 and c-kzg-4844
/// a751e2d9 `tests/verify_kzg_proof`, through the same three checks.
#[test]
fn profile1_precompile_appendix_suites() {
    let Some((root, sources)) = vectors("N42_PRECOMPILE_VECTORS_EXTRA") else {
        eprintln!("N42_PRECOMPILE_VECTORS_EXTRA is unset: the appendix suites are skipped");
        return;
    };
    let p1 = P1::new();
    println!("genesis: {}", p1.genesis);
    let mut files: Vec<(String, Address, GasRule)> = Vec::new();
    for (name, to) in [
        ("add_G1_bls", BLS12_G1ADD),
        ("mul_G1_bls", BLS12_G1MSM),
        ("msm_G1_bls", BLS12_G1MSM),
        ("add_G2_bls", BLS12_G2ADD),
        ("mul_G2_bls", BLS12_G2MSM),
        ("msm_G2_bls", BLS12_G2MSM),
        ("pairing_check_bls", BLS12_PAIRING),
        ("map_fp_to_G1_bls", BLS12_MAP_FP_TO_G1),
        ("map_fp2_to_G2_bls", BLS12_MAP_FP2_TO_G2),
    ] {
        for prefix in ["", "fail-"] {
            files.push((
                format!("bls12-381/eip-2537/{prefix}{name}.json"),
                to,
                GasRule::File,
            ));
        }
    }
    files.push((
        "p256verify/eip-7951/test-vectors.json".into(),
        P256VERIFY,
        GasRule::Fixed(P256_GAS),
    ));
    let mut report = String::new();
    let mut failures = Vec::new();
    let (mut total, mut passed) = (0, 0);
    for (path, to, rule) in &files {
        let mut notes = Vec::new();
        let cases = vector_cases(&root, path, *to, *rule, &mut notes);
        let (n, p) = run_file(
            &p1,
            path,
            &sources[path],
            cases,
            notes,
            &mut report,
            &mut failures,
        );
        total += n;
        passed += p;
    }
    let kzg = "kzg/c-kzg-4844/verify_kzg_proof";
    let cases = ckzg_cases(&root, kzg);
    assert_eq!(
        cases.len(),
        sources.keys().filter(|p| p.starts_with(kzg)).count()
    );
    let (n, p) = run_file(
        &p1,
        kzg,
        "https://github.com/ethereum/c-kzg-4844/tree/a751e2d92abcd63b01d1400789789f5ea289a8b0/tests/verify_kzg_proof/kzg-mainnet",
        cases,
        Vec::new(),
        &mut report,
        &mut failures,
    );
    total += n;
    passed += p;
    println!("{REPORT_HEADER}");
    print!("{report}");
    println!(
        "TOTAL vectors {total} pass {passed} fail {}",
        failures.len()
    );
    for failure in &failures {
        println!("FAILURE {failure}");
    }
    assert!(
        failures.is_empty(),
        "{} vectors differ (see FAILURE lines)",
        failures.len()
    );
}

/// A file of `testdata/profile1/shared-vectors` (byte-exact copies of the
/// partner clients' shared vectors, see its README), after checking its
/// SHA-256.
fn shared_vector(path: &str, sha256: &str) -> Vec<u8> {
    let full = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/shared-vectors")
        .join(path);
    let raw = std::fs::read(&full).unwrap_or_else(|e| panic!("{}: {e}", full.display()));
    assert_eq!(
        hex::encode(sha2::Sha256::digest(&raw)),
        sha256,
        "{path} changed"
    );
    raw
}

/// The shared P256VERIFY length vectors (gov5's `p256-length-v2`, 11
/// cases, a JSON array of `{name, input_hex, expected_output_hex, gas}`),
/// committed under `testdata/profile1/shared-vectors/p256-length-v2`.
#[test]
fn profile1_p256_shared_length_vectors() {
    let raw = shared_vector(
        "p256-length-v2/p256_length_vectors.json",
        "4c45de7d6084ab029218cb77c381649222d8479e4e7e46c64ba39de26d0c3568",
    );
    let vectors: Vec<Value> = serde_json::from_slice(&raw).expect("json");
    let cases: Vec<Case> = vectors
        .iter()
        .map(|v| Case {
            name: format!("p256-length/{}", field(v, "name")),
            to: P256VERIFY,
            input: hex::decode(field(v, "input_hex"))
                .expect("input hex")
                .into(),
            expect: Expect::Ok {
                output: hex::decode(field(v, "expected_output_hex"))
                    .expect("output hex")
                    .into(),
                gas: v["gas"].as_u64().expect("gas"),
            },
        })
        .collect();
    assert_eq!(cases.len(), 11);
    let p1 = P1::new();
    let tally = check(&p1, &cases, true);
    for line in &tally.lines {
        println!("{line}");
    }
    assert!(tally.failures.is_empty(), "{}", tally.failures.join("\n"));
}

/// gov5's derived precompile vectors (`p1-precompile-derived-v1/
/// derived_vectors.json`, 39 vectors, each built from an upstream vector by
/// one mutation: `{name, address, input_hex, expected_output_hex, gas,
/// success}`), committed under `testdata/profile1/shared-vectors`.
#[test]
fn profile1_precompile_derived_vectors() {
    let raw = shared_vector(
        "p1-precompile-derived-v1/derived_vectors.json",
        "300a3e0f68b63399bfe9f441f6631345a60021b7641b16cd86051e37272653da",
    );
    let vectors: Vec<Value> = serde_json::from_slice(&raw).expect("json");
    let cases: Vec<Case> = vectors
        .iter()
        .map(|v| {
            let to: Address = field(v, "address").parse().expect("address");
            let input: Bytes = hex::decode(field(v, "input_hex"))
                .expect("input hex")
                .into();
            let expect = if v["success"].as_bool().expect("success") {
                Expect::Ok {
                    output: hex::decode(field(v, "expected_output_hex"))
                        .expect("output hex")
                        .into(),
                    gas: gas_field(v, "gas").expect("gas"),
                }
            } else {
                Expect::Fail
            };
            Case {
                name: format!("derived/{to}/{}", field(v, "name")),
                to,
                input,
                expect,
            }
        })
        .collect();
    assert_eq!(cases.len(), 39);
    let p1 = P1::new();
    let tally = check(&p1, &cases, true);
    for line in &tally.lines {
        println!("{line}");
    }
    println!(
        "TOTAL derived vectors {} pass {}",
        tally.cases, tally.passes
    );
    assert!(tally.failures.is_empty(), "{}", tally.failures.join("\n"));
}
