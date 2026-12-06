//! n42-rs's shared EIP-7702 runtime-out-of-gas vector (`p1-7702-oog-v2`,
//! format `n42-p1-7702-oog/2`), committed under
//! `testdata/profile1/shared-vectors/p1-7702-oog-v2` and checked against its
//! SHA-256.
//!
//! The vector's rules: Profile 1 on chain 94, every fork through Amsterdam
//! at 0, which is V1's public `genesis_8s.json` with `chainId` 94, through
//! the Profile-1 chain-spec parser and `N42EvmConfig`. Each transaction runs
//! as the only one of block `env` on the vector's `pre` state, without
//! system calls:
//!
//! - `tx` (type 4, gas limit = intrinsic gas 22,816, one valid
//!   authorization): status 0, gas used 22,816, the authority keeps no code
//!   and nonce 0, the sender's nonce and balance as given;
//! - `oneUnderIntrinsic` (22,815): refused as invalid (intrinsic gas too
//!   low), by the executor and by block import (pre-execution consensus
//!   checks, then the block executor import uses: the block is invalid);
//! - `contrast` (500,000): status 1, gas used 70,006, the delegation set.

use alloy_consensus::{BlockBody, Header, proofs};
use alloy_eips::{eip2718::Decodable2718, eip4895::Withdrawals};
use alloy_primitives::{Address, B256, Bytes, U256, hex, keccak256};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, profile1_chain_spec};
use n42_execution::N42EvmConfig;
use n42_tx_types::{Block, N42TxEnvelope};
use reth_chainspec::ChainSpec;
use reth_evm::{
    BlockExecutor, BlockExecutorFactory, CommitChanges, ConfigureEvm,
    execute::{BasicBlockExecutor, Executor},
};
use reth_primitives_traits::{RecoveredBlock, SignedTransaction};
use serde_json::Value;
use sha2::Digest;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

const SHA256: &str = "ddd46cf5fd546feb5ddc5afa2d9ce7911fa8daa82b61bb39aa224434174a0f3c";

fn vector() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/profile1/shared-vectors/p1-7702-oog-v2/p1_7702_oog_vector.json");
    let raw = std::fs::read(&path).expect("7702 OOG vector");
    assert_eq!(
        hex::encode(sha2::Sha256::digest(&raw)),
        SHA256,
        "vector changed"
    );
    let vector: Value = serde_json::from_slice(&raw).expect("json");
    assert_eq!(vector["format"], "n42-p1-7702-oog/2");
    vector
}

fn bytes(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().expect("hex string")).expect("hex")
}

fn u256(value: &Value) -> U256 {
    value.as_str().expect("quantity").parse().expect("quantity")
}

fn u64_of(value: &Value) -> u64 {
    value.as_u64().expect("a number")
}

/// V1's `genesis_8s.json` with `chainId` 94.
fn chain() -> (Arc<ChainSpec>, n42_chainspec::profile1::Profile1Config) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis_8s")).expect("json");
    genesis["config"]["chainId"] = 94.into();
    let (spec, config, _) = profile1_chain_spec(&genesis).expect("a Profile-1 genesis");
    assert_eq!(spec.chain.id(), 94);
    (Arc::new(spec), config)
}

fn pre_state(vector: &Value) -> CacheDB<EmptyDB> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (who, account) in vector["pre"].as_object().expect("pre") {
        let code = Bytes::from(bytes(&account["code"]));
        let mut info = AccountInfo {
            balance: u256(&account["balance"]),
            nonce: u64_of(&account["nonce"]),
            ..Default::default()
        };
        if !code.is_empty() {
            info.code_hash = keccak256(&code);
            info.code = Some(Bytecode::new_raw(code));
        }
        db.insert_account_info(&who.parse().expect("address"), info);
    }
    db
}

fn decode(raw: &Value) -> N42TxEnvelope {
    let raw = bytes(raw);
    let mut buf = raw.as_slice();
    let tx = N42TxEnvelope::decode_2718(&mut buf).expect("the transaction decodes");
    assert!(buf.is_empty(), "trailing bytes");
    tx
}

/// Block `env` with `tx` as its only transaction.
fn block(vector: &Value, tx: N42TxEnvelope) -> RecoveredBlock<Block> {
    let env = &vector["env"];
    let sender = tx.try_recover().expect("recover");
    let transactions = vec![tx];
    let header = Header {
        number: u64_of(&env["number"]),
        timestamp: u64_of(&env["timestamp"]),
        beneficiary: env["coinbase"].as_str().unwrap().parse().unwrap(),
        gas_limit: u64_of(&env["gasLimit"]),
        base_fee_per_gas: Some(u64_of(&env["baseFee"])),
        parent_beacon_block_root: Some(B256::from_slice(&bytes(&env["parentBeaconRoot"]))),
        withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(u64_of(&env["excessBlobGas"])),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(u64_of(&env["number"])),
        transactions_root: proofs::calculate_transaction_root(&transactions),
        ..Default::default()
    };
    RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions,
                ommers: Vec::new(),
                withdrawals: Some(Withdrawals::default()),
            },
        },
        vec![sender],
    )
}

/// (balance, code, nonce) of an account.
type Post = (U256, Bytes, u64);

/// Executes `raw` alone on `pre` without system calls: Ok((status, gas used,
/// post-state of the vector's accounts)) or the executor's refusal.
fn run(
    vector: &Value,
    spec: &Arc<ChainSpec>,
    raw: &Value,
) -> Result<(u64, u64, BTreeMap<Address, Post>), String> {
    let evm_config = N42EvmConfig::new(spec.clone());
    let block = block(vector, decode(raw));
    let env = evm_config.evm_env(block.header()).expect("env");
    assert!(env.spec.enables(evm2::SpecId::AMSTERDAM));
    let evm = evm_config
        .block_executor_factory()
        .evm_with_database(pre_state(vector), env);
    let ctx = evm_config
        .context_for_block(block.sealed_block())
        .expect("ctx");
    let mut executor = evm_config
        .block_executor_factory()
        .create_executor(evm, ctx);
    let tx = block
        .transactions_recovered()
        .next()
        .expect("one transaction");
    executor
        .execute_transaction_with_commit_condition(tx, |_, _| CommitChanges::Yes)
        .map_err(|e| e.to_string())?;
    let receipt = executor.receipts().last().expect("receipt").clone();
    let bundle = executor.into_state();
    let mut post = BTreeMap::new();
    for (who, account) in vector["pre"].as_object().unwrap() {
        let who: Address = who.parse().unwrap();
        let entry = match bundle.state.get(&who).and_then(|a| a.info.as_ref()) {
            Some(info) => {
                let code = match &info.code {
                    Some(code) => code.original_bytes(),
                    None => bundle
                        .contracts
                        .get(&info.code_hash)
                        .map(|c| c.original_bytes())
                        .unwrap_or_default(),
                };
                (info.balance, code, info.nonce)
            }
            None => (
                u256(&account["balance"]),
                Bytes::from(bytes(&account["code"])),
                u64_of(&account["nonce"]),
            ),
        };
        post.insert(who, entry);
    }
    // The coinbase is not in `pre`.
    let coinbase: Address = vector["env"]["coinbase"].as_str().unwrap().parse().unwrap();
    if let Some(info) = bundle.state.get(&coinbase).and_then(|a| a.info.as_ref()) {
        post.insert(coinbase, (info.balance, Bytes::new(), info.nonce));
    }
    Ok((
        u64::from(receipt.success),
        receipt.cumulative_gas_used,
        post,
    ))
}

/// The block fields of `raw` as the only transaction of block `env`: the
/// header gas used and the receipts root (Profile 1, B7: gov5's native
/// receipts root), from the executor's `finish()`.
fn block_fields(vector: &Value, spec: &Arc<ChainSpec>, raw: &Value) -> (u64, B256) {
    let evm_config = N42EvmConfig::new(spec.clone());
    let block = block(vector, decode(raw));
    let env = evm_config.evm_env(block.header()).expect("env");
    let evm = evm_config
        .block_executor_factory()
        .evm_with_database(pre_state(vector), env);
    let ctx = evm_config
        .context_for_block(block.sealed_block())
        .expect("ctx");
    let mut executor = evm_config
        .block_executor_factory()
        .create_executor(evm, ctx);
    let tx = block
        .transactions_recovered()
        .next()
        .expect("one transaction");
    executor.execute_transaction(tx).expect("executes");
    let output = executor.finish().expect("finish");
    (
        output.result.gas_used,
        n42_consensus::gov5_native_receipts_root(&output.result.receipts),
    )
}

/// The `block` object of a case: header gasUsed and receiptsRoot.
fn compare_block(
    label: &str,
    vector: &Value,
    spec: &Arc<ChainSpec>,
    case: &Value,
    lines: &mut Vec<String>,
) {
    let (gas_used, receipts_root) = block_fields(vector, spec, &case["raw"]);
    let want = &case["block"];
    for (name, want, got) in [
        (
            "block gasUsed",
            want["gasUsed"].to_string(),
            gas_used.to_string(),
        ),
        (
            "block receiptsRoot",
            want["receiptsRoot"].as_str().unwrap().to_owned(),
            receipts_root.to_string(),
        ),
    ] {
        let verdict = if want == got { "PASS" } else { "FAIL" };
        lines.push(format!(
            "{verdict} {label} {name}: expected {want}, got {got}"
        ));
    }
}

/// One line per field: PASS or FAIL.
fn compare(
    label: &str,
    case: &Value,
    got: &(u64, u64, BTreeMap<Address, Post>),
    lines: &mut Vec<String>,
) {
    let mut field = |name: String, want: String, got: String| {
        let verdict = if want == got { "PASS" } else { "FAIL" };
        lines.push(format!(
            "{verdict} {label} {name}: expected {want}, got {got}"
        ));
    };
    field(
        "status".into(),
        case["status"].to_string(),
        got.0.to_string(),
    );
    field(
        "gasUsed".into(),
        case["gasUsed"].to_string(),
        got.1.to_string(),
    );
    for (who, want) in case["post"].as_object().expect("post") {
        let who: Address = who.parse().unwrap();
        let (balance, code, nonce) = got.2.get(&who).cloned().unwrap_or_default();
        field(
            format!("{who} balance"),
            format!("{:#x}", u256(&want["balance"])),
            format!("{balance:#x}"),
        );
        field(
            format!("{who} code"),
            format!("{}", Bytes::from(bytes(&want["code"]))),
            format!("{code}"),
        );
        field(
            format!("{who} nonce"),
            want["nonce"].to_string(),
            nonce.to_string(),
        );
    }
}

#[test]
fn profile1_7702_runtime_oog_vector() {
    let vector = vector();
    let (spec, config) = chain();
    let mut lines = Vec::new();

    // The tx at exactly its intrinsic gas.
    let expected = &vector["expected"];
    assert_eq!(
        *decode(&expected["raw"]).hash(),
        expected["hash"].as_str().unwrap().parse::<B256>().unwrap()
    );
    assert_eq!(
        u64_of(&expected["gasLimit"]),
        u64_of(&vector["intrinsicGas"])
    );
    let got = run(&vector, &spec, &expected["raw"]).expect("the tx at intrinsic gas executes");
    compare("tx(22816)", expected, &got, &mut lines);
    compare_block("tx(22816)", &vector, &spec, expected, &mut lines);

    // The contrast tx.
    let contrast = &vector["contrast"];
    assert_eq!(
        *decode(&contrast["raw"]).hash(),
        contrast["hash"].as_str().unwrap().parse::<B256>().unwrap()
    );
    let got = run(&vector, &spec, &contrast["raw"]).expect("the contrast tx executes");
    compare("contrast(500000)", contrast, &got, &mut lines);
    compare_block("contrast(500000)", &vector, &spec, contrast, &mut lines);

    // One under the intrinsic gas: the executor refuses it ...
    let under = &vector["oneUnderIntrinsic"];
    let refusal = run(&vector, &spec, &under["raw"]).err();
    let refused = refusal
        .as_deref()
        .is_some_and(|e| e.contains("intrinsic gas too low"));
    lines.push(format!(
        "{} oneUnderIntrinsic(22815) executor: refused ({})",
        if refused { "PASS" } else { "FAIL" },
        refusal.as_deref().unwrap_or("accepted")
    ));

    // ... and so does block import: the pre-execution consensus checks, then
    // the block executor import runs (with its system calls); the block is
    // invalid.
    {
        use reth_consensus::Consensus;
        let consensus = n42_consensus::N42Consensus::new(spec.clone());
        // The block as a leader would seal it: its withdrawals are this
        // node's rewards (B6), so the pre-execution checks see a valid shape.
        let coinbase: Address = vector["env"]["coinbase"].as_str().unwrap().parse().unwrap();
        let rewards =
            [coinbase, config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
                address,
                amount: config.dev_block_reward,
            });
        let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("whole gwei");
        let mut sealed = block(&vector, decode(&under["raw"])).into_block();
        sealed.header.withdrawals_root = Some(proofs::calculate_withdrawals_root(&withdrawals));
        sealed.body.withdrawals = Some(withdrawals.into());
        let sender = decode(&under["raw"]).try_recover().expect("recover");
        let block = RecoveredBlock::new_unhashed(sealed, vec![sender]);
        let pre_execution = consensus.validate_block_pre_execution(block.sealed_block());
        lines.push(format!(
            "INFO oneUnderIntrinsic(22815) import pre-execution checks: {}",
            match &pre_execution {
                Ok(()) => "accepted (the gas limit is checked at execution)".to_owned(),
                Err(e) => format!("refused: {e}"),
            }
        ));
        let execution =
            BasicBlockExecutor::new(N42EvmConfig::new(spec.clone()), pre_state(&vector))
                .execute(&block)
                .map(|_| ())
                .map_err(|e| e.to_string());
        let invalid = execution
            .as_ref()
            .err()
            .is_some_and(|e| e.contains("intrinsic gas too low"));
        lines.push(format!(
            "{} oneUnderIntrinsic(22815) import: block invalid ({})",
            if invalid { "PASS" } else { "FAIL" },
            execution.as_ref().err().map_or("executed", String::as_str)
        ));
    }

    for line in &lines {
        println!("{line}");
    }
    let failed: Vec<&String> = lines.iter().filter(|l| l.starts_with("FAIL")).collect();
    assert!(failed.is_empty(), "{failed:#?}");
}
