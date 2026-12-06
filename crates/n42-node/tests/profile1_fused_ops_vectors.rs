//! gov5's fused-ops-v1 vectors (`testdata/p1_fused_ops/fused_ops_vectors.json`,
//! a byte-exact copy of gov5's file; SHA-256 in `SHA256SUMS`, provenance in
//! `PROVENANCE.md` beside it) run through this node's Profile-1 execution.
//!
//! gov5 rewrites PUSH1/PUSH2 + JUMP/JUMPI with a constant destination into
//! synthetic opcodes 0x0c-0x0f in a cached view of the code; the vectors pin
//! that this is invisible. n42-26 (evm2) has no such fusion, so the file is a
//! plain conformance check here: opcodes 0x0c-0x0f and 0x21, jumps into push
//! data, stack edges, EIP-8024 DUPN/SWAPN immediates, EIP-7702 delegation,
//! CREATE / CREATE2 initcode, and 77 gas sweeps.
//!
//! One block (number 1) on gov5's standard genesis
//! (`testdata/profile1/gov5/V10/standard_genesis.json`, chain 1144,
//! `n42Profile = 1`, `amsterdamTime = 0`) plus the file's `allocAdditions`
//! (code as base64, as gov5 writes it), executed by `N42EvmConfig` with the
//! A8 rewards as withdrawals, the way the node imports a Profile-1 block.
//! Checked: the genesis hash (the header's `parentHash`), every transaction's
//! status, gas used, cumulative gas, return data, created address and logs,
//! the block's gas used and receipts root (B7), the QMDB write set and state
//! root, and every sweep point against the driver's storage.

use alloy_consensus::{BlockBody, Header};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256, Bytes, U256};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, Profile1Config, profile1_chain_spec};
use n42_execution::{N42EvmConfig, restored_slots_for};
use n42_node::qmdb_state::{
    gov5_block_operations, gov5_qmdb_genesis_tree, gov5_restored_slots_key,
};
use n42_tx_types::{Block, N42TxEnvelope};
use reth_chainspec::ChainSpec;
use reth_evm::{
    BlockExecutor, BlockExecutorFactory, CommitChanges, ConfigureEvm,
    execute::{BasicBlockExecutor, Executor},
};
use reth_primitives_traits::{RecoveredBlock, SignedTransaction};
use reth_trie_common::bundle_state::BundleState;
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

const VECTOR_FILE: &str = "testdata/p1_fused_ops/fused_ops_vectors.json";
const VECTOR_SHA256: &str = "6e3e685b41792713ad8f1cd776113518724cabd9cab9db3c0c65fb34ba4e40da";
const STANDARD_GENESIS: &str = "testdata/profile1/gov5/V10/standard_genesis.json";
const STANDARD_GENESIS_SHA256: &str =
    "eb23413935174d45d5f7569abffd22c6bc8c57e342d9cccbc4f76dc21ffeed0e";

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_checked(path: &str, sha: &str) -> Vec<u8> {
    use sha2::Digest;
    let raw = std::fs::read(manifest().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
        sha,
        "{path}"
    );
    raw
}

fn hex(value: &Value) -> Vec<u8> {
    alloy_primitives::hex::decode(value.as_str().expect("a hex string")).expect("hex")
}

fn b256(value: &Value) -> B256 {
    B256::from_slice(&hex(value))
}

fn address(value: &Value) -> Address {
    value
        .as_str()
        .expect("an address")
        .parse()
        .expect("address")
}

fn u64_of(value: &Value) -> u64 {
    value.as_u64().expect("a number")
}

/// Standard base64 (gov5 marshals `[]byte` genesis code as base64).
fn base64(text: &str) -> Vec<u8> {
    let value = |c: u8| -> u32 {
        match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a') as u32 + 26,
            b'0'..=b'9' => (c - b'0') as u32 + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("not base64: {c:#04x}"),
        }
    };
    let text = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in text {
        acc = (acc << 6) | value(c);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn vector() -> Value {
    serde_json::from_slice(&read_checked(VECTOR_FILE, VECTOR_SHA256)).expect("vector json")
}

/// The standard genesis plus the vector's alloc additions (code as hex).
fn chain(vector: &Value) -> (Arc<ChainSpec>, Profile1Config) {
    let mut genesis: Value =
        serde_json::from_slice(&read_checked(STANDARD_GENESIS, STANDARD_GENESIS_SHA256))
            .expect("genesis json");
    for (who, account) in vector["allocAdditions"]
        .as_object()
        .expect("allocAdditions")
    {
        let mut account = account.clone();
        if let Some(code) = account.get("code").and_then(Value::as_str) {
            account["code"] = Value::String(alloy_primitives::hex::encode_prefixed(base64(code)));
        }
        genesis["alloc"][who] = account;
    }
    let (spec, config, _) = profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    (Arc::new(spec), config)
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
            info.code_hash = alloy_primitives::keccak256(code);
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
    db
}

/// A block's post-state written back into `db`.
fn apply(db: &mut CacheDB<EmptyDB>, bundle: &BundleState) {
    for (who, account) in &bundle.state {
        match &account.info {
            Some(info) => {
                let mut info = info.clone();
                if info.code.is_none() {
                    info.code = bundle.contracts.get(&info.code_hash).cloned();
                }
                db.insert_account_info(who, info);
            }
            None => {
                db.cache.accounts.insert(*who, None);
                db.cache.storage.entry(*who).or_default().wipe();
            }
        }
        for (slot, value) in &account.storage {
            db.insert_account_storage(who, slot, &value.present_value);
        }
    }
}

fn header(fields: &Value) -> Header {
    let number = u64_of(&fields["number"]);
    Header {
        number,
        timestamp: u64_of(&fields["timestamp"]),
        parent_hash: b256(&fields["parentHash"]),
        beneficiary: address(&fields["coinbase"]),
        gas_limit: u64_of(&fields["gasLimit"]),
        base_fee_per_gas: Some(u64_of(&fields["baseFeePerGas"])),
        parent_beacon_block_root: Some(b256(&fields["parentBeaconBlockRoot"])),
        mix_hash: b256(&fields["prevRandao"]),
        ommers_hash: B256::ZERO,
        withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(u64_of(&fields["slotNumber"])),
        ..Default::default()
    }
}

/// What one transaction came to here.
#[derive(Debug)]
struct TxOutcome {
    status: bool,
    gas_used: u64,
    cumulative: u64,
    output: Bytes,
    /// evm2's created address (none when the creation failed).
    created: Option<Address>,
    /// The receipt's `contractAddress` as the RPC reports it for a creation
    /// transaction: sender and nonce, whatever the status (geth and reth).
    contract_address: Option<Address>,
    logs: Vec<alloy_primitives::Log>,
}

struct Run {
    vector: Value,
    genesis_hash: B256,
    genesis_root: B256,
    outcomes: Vec<TxOutcome>,
    block_gas_used: u64,
    receipts_root: B256,
    state_root: B256,
    /// The QMDB write set, sorted by key (`None` = delete).
    writes: Vec<(B256, Option<Vec<u8>>)>,
    db: CacheDB<EmptyDB>,
}

fn run() -> Run {
    let vector = vector();
    let (spec, config) = chain(&vector);
    let evm_config = N42EvmConfig::new(spec.clone());
    let txs: Vec<N42TxEnvelope> = vector["transactions"]
        .as_array()
        .expect("transactions")
        .iter()
        .map(|tx| {
            let raw = hex(&tx["raw"]);
            let mut buf = raw.as_slice();
            let decoded = N42TxEnvelope::decode_2718(&mut buf).expect("a transaction");
            assert!(buf.is_empty(), "trailing bytes");
            decoded
        })
        .collect();
    let senders = txs
        .iter()
        .map(|tx| tx.try_recover().expect("recover"))
        .collect();
    let header = header(&vector["header"]);
    let rewards =
        [header.beneficiary, config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
            address,
            amount: config.dev_block_reward,
        });
    let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("whole gwei");
    let block = RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions: txs,
                ommers: Vec::new(),
                withdrawals: Some(withdrawals.into()),
            },
        },
        senders,
    );

    // Per transaction, through the block executor.
    let evm_env = evm_config.evm_env(block.header()).expect("env");
    assert!(
        evm_env.spec.enables(evm2::SpecId::AMSTERDAM),
        "P1 runs evm2 Amsterdam"
    );
    let mut outcomes = Vec::new();
    {
        let evm = evm_config
            .block_executor_factory()
            .evm_with_database(genesis_state(&spec), evm_env.clone());
        let ctx = evm_config
            .context_for_block(block.sealed_block())
            .expect("ctx");
        let mut executor = evm_config
            .block_executor_factory()
            .create_executor(evm, ctx);
        executor
            .apply_pre_execution_changes()
            .expect("pre-execution");
        let mut previous = 0;
        for (i, tx) in block.transactions_recovered().enumerate() {
            let mut seen = None;
            executor
                .execute_transaction_with_commit_condition(tx, |result, _| {
                    seen = Some((result.output.clone(), result.created_address));
                    CommitChanges::Yes
                })
                .unwrap_or_else(|e| panic!("tx {i} is refused: {e}"));
            let (output, created) = seen.expect("executed");
            use alloy_consensus::Transaction as _;
            let contract_address = tx.to().is_none().then(|| tx.signer().create(tx.nonce()));
            let receipt = executor.receipts().last().expect("receipt").clone();
            outcomes.push(TxOutcome {
                status: receipt.success,
                gas_used: receipt.cumulative_gas_used - previous,
                cumulative: receipt.cumulative_gas_used,
                output,
                created,
                contract_address,
                logs: receipt.logs,
            });
            previous = outcomes.last().expect("pushed").cumulative;
        }
    }

    // The block as the import executes it.
    let env_key = n42_execution::restored_slots_env_key(&evm_env.block);
    let output = BasicBlockExecutor::new(evm_config.clone(), genesis_state(&spec))
        .execute(&block)
        .expect("the block executes");
    let restored = restored_slots_for(gov5_restored_slots_key(block.sealed_block(), env_key))
        .map(|restored| restored.as_ref().clone())
        .unwrap_or_default();
    let mut tree = gov5_qmdb_genesis_tree(&spec.genesis).expect("the genesis tree");
    let genesis_root = B256::from(tree.root());
    let operations =
        gov5_block_operations(&output.state, &restored, &*spec, block.header().timestamp);
    let mut writes: Vec<(B256, Option<Vec<u8>>)> = operations
        .iter()
        .map(|op| (B256::from(op.key), op.value.clone()))
        .collect();
    writes.sort_by_key(|(key, _)| *key);
    let state_root = B256::from(
        tree.apply_sorted_ops(operations)
            .expect("the block applies"),
    );
    let receipts_root = n42_consensus::gov5_native_receipts_root(&output.result.receipts);
    for (ours, receipt) in outcomes.iter().zip(&output.result.receipts) {
        assert_eq!(
            ours.cumulative, receipt.cumulative_gas_used,
            "the two executions agree"
        );
    }
    let mut db = genesis_state(&spec);
    apply(&mut db, &output.state);
    Run {
        vector,
        genesis_hash: spec.genesis_hash(),
        genesis_root,
        outcomes,
        block_gas_used: output.result.gas_used,
        receipts_root,
        state_root,
        writes,
        db,
    }
}

fn logs_of(expected: &Value) -> Vec<alloy_primitives::Log> {
    expected["logs"]
        .as_array()
        .expect("logs")
        .iter()
        .map(|log| {
            alloy_primitives::Log::new_unchecked(
                address(&log["address"]),
                log["topics"]
                    .as_array()
                    .expect("topics")
                    .iter()
                    .map(b256)
                    .collect(),
                hex(&log["data"]).into(),
            )
        })
        .collect()
}

/// Every difference from the file, one line each.
fn differences(run: &Run) -> Vec<String> {
    let vector = &run.vector;
    let mut out = Vec::new();
    if run.genesis_hash != b256(&vector["header"]["parentHash"]) {
        out.push(format!(
            "genesis hash ours {} gov5 parentHash {}",
            run.genesis_hash, vector["header"]["parentHash"]
        ));
    }
    if run.genesis_root != b256(&vector["genesis"]["genesisQmdbStateRoot"]) {
        out.push(format!(
            "genesis QMDB root ours {} gov5 {}",
            run.genesis_root, vector["genesis"]["genesisQmdbStateRoot"]
        ));
    }
    let txs = vector["transactions"].as_array().expect("transactions");
    if txs.len() != run.outcomes.len() {
        out.push(format!(
            "{} outcomes here, gov5 {}",
            run.outcomes.len(),
            txs.len()
        ));
    }
    for (i, (tx, ours)) in txs.iter().zip(&run.outcomes).enumerate() {
        let expected = &tx["expected"];
        let name = tx["name"].as_str().unwrap_or_default();
        let mut fields = Vec::new();
        let status = u64_of(&expected["status"]);
        if u64::from(ours.status) != status {
            fields.push(format!(
                "status ours {} gov5 {status}",
                u64::from(ours.status)
            ));
        }
        let gas = u64_of(&expected["gasUsed"]);
        if ours.gas_used != gas {
            fields.push(format!("gasUsed ours {} gov5 {gas}", ours.gas_used));
        }
        let cumulative = u64_of(&expected["cumulativeGasUsed"]);
        if ours.cumulative != cumulative {
            fields.push(format!(
                "cumulativeGasUsed ours {} gov5 {cumulative}",
                ours.cumulative
            ));
        }
        let data = hex(&expected["returnData"]);
        if ours.output.as_ref() != data.as_slice() {
            fields.push(format!(
                "returnData ours {} gov5 {}",
                ours.output, expected["returnData"]
            ));
        }
        let theirs = expected.get("contractAddress").map(address);
        if ours.contract_address != theirs {
            fields.push(format!(
                "contractAddress ours {:?} gov5 {theirs:?}",
                ours.contract_address
            ));
        }
        // A successful creation deploys at that address.
        if ours.status && ours.contract_address.is_some() && ours.created != ours.contract_address {
            fields.push(format!(
                "created at {:?}, receipt contractAddress {:?}",
                ours.created, ours.contract_address
            ));
        }
        let logs = logs_of(expected);
        if ours.logs != logs {
            fields.push(format!("logs ours {:?} gov5 {logs:?}", ours.logs));
        }
        if !fields.is_empty() {
            out.push(format!("tx {i} ({name}): {}", fields.join("; ")));
        }
    }
    let gas_used = u64_of(&vector["gasUsed"]);
    if run.block_gas_used != gas_used {
        out.push(format!(
            "block gasUsed ours {} gov5 {gas_used}",
            run.block_gas_used
        ));
    }
    if run.receipts_root != b256(&vector["receiptsRoot"]) {
        out.push(format!(
            "receiptsRoot ours {} gov5 {}",
            run.receipts_root, vector["receiptsRoot"]
        ));
    }
    if run.state_root != b256(&vector["qmdbStateRoot"]) {
        out.push(format!(
            "qmdbStateRoot ours {} gov5 {}",
            run.state_root, vector["qmdbStateRoot"]
        ));
    }
    let mut theirs: Vec<(B256, Option<Vec<u8>>)> = vector["qmdbWrites"]
        .as_array()
        .expect("qmdbWrites")
        .iter()
        .map(|w| {
            let value = hex(&w["value"]);
            (b256(&w["key"]), (!value.is_empty()).then_some(value))
        })
        .collect();
    theirs.sort_by_key(|(key, _)| *key);
    if run.writes != theirs {
        let ours: std::collections::BTreeMap<_, _> = run.writes.iter().cloned().collect();
        let gov5: std::collections::BTreeMap<_, _> = theirs.iter().cloned().collect();
        for (key, value) in &gov5 {
            match ours.get(key) {
                None => out.push(format!("write {key}: missing here, gov5 {value:?}")),
                Some(v) if v != value => {
                    out.push(format!("write {key}: ours {v:?} gov5 {value:?}"))
                }
                _ => {}
            }
        }
        for key in ours.keys().filter(|key| !gov5.contains_key(*key)) {
            out.push(format!("write {key}: here only, {:?}", ours[key]));
        }
    }
    out.extend(sweep_differences(run));
    out
}

/// The sweep points against the driver's storage after the block.
fn sweep_differences(run: &Run) -> Vec<String> {
    let driver = run.vector["contracts"]
        .as_array()
        .expect("contracts")
        .iter()
        .find(|c| c["name"] == "driver")
        .map(|c| address(&c["address"]))
        .expect("the driver");
    let storage = run.db.cache.storage.get(&driver).expect("driver storage");
    let mut out = Vec::new();
    for point in run.vector["sweepPoints"].as_array().expect("sweepPoints") {
        let (tag, g) = (u64_of(&point["tag"]), u64_of(&point["g"]));
        let slot = (U256::from(tag) << 32) | U256::from(g);
        let value = storage
            .slots
            .get(&slot)
            .copied()
            .unwrap_or_default()
            .to_be_bytes::<32>();
        let success = value[0] != 0;
        let consumed =
            u64::from_be_bytes(value[0..8].try_into().expect("8 bytes")) & ((1 << 56) - 1);
        let low = alloy_primitives::hex::encode(&value[8..]);
        let want_success = point["success"].as_bool().expect("success");
        let want_consumed = u64_of(&point["gasConsumed"]);
        let want_low = point["returnDataKeccakLow192"].as_str().expect("keccak");
        if (success, consumed, low.as_str()) != (want_success, want_consumed, want_low) {
            out.push(format!(
                "sweep tag {tag} g {g}: ours ({success}, {consumed}, {low}) gov5 ({want_success}, {want_consumed}, {want_low})"
            ));
        }
    }
    out
}

/// gov5's fused-ops-v1: every field equal on this node.
#[test]
fn fused_ops_v1_equals_gov5() {
    let run = run();
    let txs = run.vector["transactions"]
        .as_array()
        .expect("transactions")
        .len();
    let writes = run.vector["qmdbWrites"]
        .as_array()
        .expect("qmdbWrites")
        .len();
    let points = run.vector["sweepPoints"]
        .as_array()
        .expect("sweepPoints")
        .len();
    let differences = differences(&run);
    println!(
        "fused-ops-v1: {txs} txs, {writes} writes ({} here), {points} sweep points; receiptsRoot {}, gasUsed {}, qmdbStateRoot {}; {} differences",
        run.writes.len(),
        run.receipts_root,
        run.block_gas_used,
        run.state_root,
        differences.len()
    );
    assert!(
        differences.is_empty(),
        "fused-ops-v1:\n{}",
        differences.join("\n")
    );
}
