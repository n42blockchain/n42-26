//! gov5's self-contained single-transaction replay samples R1-R3
//! (`testdata/profile1/gov5/replay-status0`, byte-exact copies of gov5's
//! `replay-v2-status0/samples`, SHA-256 asserted here), re-executed by this
//! node's execution engine.
//!
//! Each sample carries the pre-state of every account the transaction
//! touched, the block environment with the block gas meters as they stood
//! before the transaction, the `config` of the target's Profile-1 genesis
//! (chain id 94, every fork from zero, Amsterdam execution on; only the
//! `hotstuff` section dropped), the raw transaction and gov5's result: all
//! three end with status 0 (out of gas). R1: a create with exact gas whose
//! code deposit runs out of gas (EIP-3860 initcode cost leaves too little);
//! R2: EIP-8037 new-slot state gas on a token transfer; R3: EIP-8037
//! code-deposit state gas.
//!
//! The run follows `profile1_vectors.rs`: the chain spec is gov5's `config`
//! through the Profile-1 genesis parser, executed by
//! `n42_execution::N42EvmConfig` (the Amsterdam execution raised by
//! `amsterdamTime`, AM1). Unlike a block run, only the transaction executes:
//! the pre-state already follows the block's system calls and earlier
//! transactions, so neither the pre-execution system calls nor the
//! post-execution withdrawals run. The block executor's gas meters
//! (`cumulative_gas_used`, `block_regular_gas_used`, `block_state_gas_used`)
//! are seeded from the sample's `cumulativeGasUsedBefore`,
//! `blockExecGasBefore` and `blockStateGasBefore` before the transaction;
//! gov5 checks inclusion per EIP-8037 dimension against `execRemaining` and
//! `stateRemaining` (block gas used = the larger dimension); both are
//! asserted to equal the gas limit minus the seeded execution / state meter,
//! the bounds evm2 derives from those meters.
//!
//! Compared per sample: status, gas used, logs and the post-state diff
//! (balance, nonce, code and storage of every account the transaction
//! changed, and deletions) against `expected`. Return data is not compared:
//! the samples omit it on failure (not consensus data).

use alloy_consensus::{BlockBody, Header};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, profile1_chain_spec};
use n42_execution::N42EvmConfig;
use n42_tx_types::{Block, N42TxEnvelope};
use reth_evm::{BlockExecutor, BlockExecutorFactory, CommitChanges, ConfigureEvm};
use reth_primitives_traits::{RecoveredBlock, SignedTransaction};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

/// SHA-256 of the sample files as gov5 published them.
const SAMPLES_SHA256: [(&str, &str); 4] = [
    (
        "R1.json",
        "66c8d8c1c700121fc840ef517fdfb2662c8f2328eb547cb72b9f0fa06dc7d8f9",
    ),
    (
        "R2.json",
        "749afd9dd178f307e5936c4108691bc16c06e106442018cb537670408059e670",
    ),
    (
        "R3.json",
        "b23fc2da0caaf01ca20221860a53a3be85b91ab9ddd3da5c7eb633e6671bc841",
    ),
    (
        "README.md",
        "9bda70f4cecebc2a51cbf512d67f7ad79efc54449a71d4fe6ffffea57775c8c7",
    ),
];

fn testdata() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/profile1/gov5/replay-status0")
}

/// The sample `name` (`R1`..`R3`), after checking every file's SHA-256.
fn sample(name: &str) -> Value {
    use sha2::Digest;
    for (file, sha) in SAMPLES_SHA256 {
        let raw = std::fs::read(testdata().join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(
            alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
            sha,
            "{file} is not gov5's byte-exact copy"
        );
    }
    let raw = std::fs::read(testdata().join(format!("{name}.json"))).expect("sample");
    let sample: Value = serde_json::from_slice(&raw).expect("sample json");
    assert_eq!(sample["format"], "n42-status0-sample/1", "{name}");
    sample
}

fn hex(value: &Value) -> Vec<u8> {
    alloy_primitives::hex::decode(value.as_str().expect("a hex string")).expect("hex")
}

fn b256(value: &Value) -> B256 {
    B256::from_slice(&hex(value))
}

fn u256(value: &Value) -> U256 {
    U256::from_be_slice(&hex(value))
}

fn address(value: &str) -> Address {
    value.parse().expect("address")
}

fn u64_of(value: &Value) -> u64 {
    value.as_u64().expect("a number")
}

/// gov5's chain config as a Profile-1 genesis (empty alloc: the state is the
/// sample's pre-state), through the Profile-1 chain-spec parser.
fn chain(sample: &Value) -> Arc<reth_chainspec::ChainSpec> {
    let env = &sample["env"];
    // The samples drop the genesis `hotstuff` section, which the Profile-1
    // parser requires. Execution reads none of it here (its block reward and
    // faucet are withdrawals, which do not run), so V10's standard-genesis
    // section stands in, with `gasLimit` set to the sample's (the parser
    // checks it against the genesis gas limit).
    assert!(sample["config"].get("hotstuff").is_none());
    let standard: Value = serde_json::from_slice(
        &std::fs::read(testdata().join("../V10/standard_genesis.json")).expect("standard genesis"),
    )
    .expect("json");
    let mut hotstuff = standard["config"]["hotstuff"].clone();
    hotstuff["gasLimit"] = env["gasLimit"].clone();
    let mut config = sample["config"].clone();
    config["hotstuff"] = hotstuff;
    let genesis = serde_json::json!({
        "config": config,
        "nonce": "0x0",
        "timestamp": "0x0",
        "extraData": "0x",
        "gasLimit": format!("{:#x}", u64_of(&env["gasLimit"])),
        "difficulty": "0x0",
        "mixHash": B256::ZERO,
        "coinbase": Address::ZERO,
        "baseFeePerGas": format!("{:#x}", u256(&env["baseFee"])),
        "alloc": {},
    });
    let (spec, _, _) = profile1_chain_spec(&genesis).expect("gov5's config as a Profile-1 genesis");
    assert_eq!(spec.chain.id(), u64_of(&sample["config"]["chainId"]));
    Arc::new(spec)
}

/// The sample's `pre` as the executor reads it; `absent` accounts stay
/// missing.
fn pre_state(sample: &Value) -> CacheDB<EmptyDB> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (who, account) in sample["pre"].as_object().expect("pre") {
        let who = address(who);
        let mut info = AccountInfo {
            balance: u256(&account["balance"]),
            nonce: u64_of(&account["nonce"]),
            ..Default::default()
        };
        if let Some(code) = account.get("code") {
            let code = Bytes::from(hex(code));
            info.code_hash = keccak256(&code);
            info.code = Some(Bytecode::new_raw(code));
        }
        db.insert_account_info(&who, info);
        for (slot, value) in account
            .get("storage")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            db.insert_account_storage(&who, &u256(&Value::from(slot.as_str())), &u256(value));
        }
    }
    db
}

/// The block of the sample's `env` carrying its transaction alone.
fn block(sample: &Value) -> RecoveredBlock<Block> {
    let env = &sample["env"];
    let header = Header {
        number: u64_of(&env["number"]),
        timestamp: u64_of(&env["timestamp"]),
        parent_hash: b256(&env["parentHash"]),
        beneficiary: address(env["coinbase"].as_str().expect("coinbase")),
        gas_limit: u64_of(&env["gasLimit"]),
        base_fee_per_gas: Some(u256(&env["baseFee"]).to()),
        difficulty: u256(&env["difficulty"]),
        parent_beacon_block_root: Some(b256(&env["parentBeaconRoot"])),
        mix_hash: b256(&env["prevRandao"]),
        withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
        blob_gas_used: Some(u64_of(&env["blobGasUsed"])),
        excess_blob_gas: Some(u64_of(&env["excessBlobGas"])),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        slot_number: Some(u64_of(&env["slotNumber"])),
        ..Default::default()
    };
    let raw = hex(&sample["tx"]["raw"]);
    let mut buf = raw.as_slice();
    let tx = N42TxEnvelope::decode_2718(&mut buf).expect("the sample transaction decodes");
    assert!(buf.is_empty(), "trailing bytes");
    assert_eq!(*tx.hash(), b256(&sample["tx"]["hash"]), "tx hash");
    let sender = tx.try_recover().expect("recover");
    assert_eq!(
        sender,
        address(sample["tx"]["sender"].as_str().expect("sender")),
        "sender"
    );
    let body = BlockBody {
        transactions: vec![tx],
        ommers: Vec::new(),
        withdrawals: Some(Vec::new().into()),
    };
    RecoveredBlock::new_unhashed(Block { header, body }, vec![sender])
}

/// One account after the transaction (`None` = deleted).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Post {
    balance: U256,
    nonce: u64,
    code: Bytes,
    storage: BTreeMap<U256, U256>,
}

/// What this node made of a sample.
#[derive(Debug)]
struct Outcome {
    status: u64,
    gas_used: u64,
    state_gas: u64,
    stop: String,
    output: Bytes,
    logs: Vec<alloy_primitives::Log>,
    /// The accounts the transaction changed: balance, nonce and code as they
    /// end, and only the storage slots whose value changed.
    changed: BTreeMap<Address, Option<Post>>,
}

/// Executes the sample's transaction alone on its pre-state, with the block
/// gas meters seeded from `env`.
fn run(name: &str) -> (Value, Outcome) {
    let sample = sample(name);
    let env = &sample["env"];
    let spec = chain(&sample);
    let evm_config = N42EvmConfig::new(spec);
    let block = block(&sample);

    let regular_before = u64_of(&env["blockExecGasBefore"]);
    let state_before = u64_of(&env["blockStateGasBefore"]);
    let cumulative_before = u64_of(&env["cumulativeGasUsedBefore"]);
    // gov5's per-dimension remainders; evm2 derives the same bounds from the
    // meters seeded below.
    let gas_limit = u64_of(&env["gasLimit"]);
    assert_eq!(
        u64_of(&env["execRemaining"]),
        gas_limit - regular_before,
        "{name}: execRemaining"
    );
    assert_eq!(
        u64_of(&env["stateRemaining"]),
        gas_limit - state_before,
        "{name}: stateRemaining"
    );

    let evm_env = evm_config.evm_env(block.header()).expect("env");
    let evm = evm_config
        .block_executor_factory()
        .evm_with_database(pre_state(&sample), evm_env);
    let ctx = evm_config
        .context_for_block(block.sealed_block())
        .expect("ctx");
    let mut executor = evm_config
        .block_executor_factory()
        .create_executor(evm, ctx);
    // TrackingExecutor -> reth EthBlockExecutor -> evm2 EthBlockExecutor.
    let inner = &mut executor.inner_mut().inner;
    inner.cumulative_gas_used = cumulative_before;
    inner.block_regular_gas_used = regular_before;
    inner.block_state_gas_used = state_before;

    let mut seen = None;
    let tx = block
        .transactions_recovered()
        .next()
        .expect("one transaction");
    executor
        .execute_transaction_with_commit_condition(tx, |result, _| {
            seen = Some((result.stop, result.output.clone(), result.state_gas_spent));
            CommitChanges::Yes
        })
        .unwrap_or_else(|e| panic!("{name}: execution: {e}"));
    let (stop, output, state_gas) = seen.expect("executed");
    let receipt = executor.receipts().last().expect("a receipt").clone();
    let bundle = executor.into_state();

    let pre = &sample["pre"];
    let mut changed = BTreeMap::new();
    for (who, account) in &bundle.state {
        let before = pre.get(alloy_primitives::hex::encode_prefixed(who));
        let post = account.info.as_ref().map(|info| {
            let code = match &info.code {
                Some(code) => code.original_bytes(),
                None => bundle
                    .contracts
                    .get(&info.code_hash)
                    .map(|c| c.original_bytes())
                    .unwrap_or_default(),
            };
            let storage = account
                .storage
                .iter()
                .filter(|(slot, value)| {
                    let was = before
                        .and_then(|b| b.get("storage"))
                        .and_then(|s| s.get(format!("{:#066x}", slot)))
                        .map(u256)
                        .unwrap_or_default();
                    value.present_value != was
                })
                .map(|(slot, value)| (*slot, value.present_value))
                .collect();
            Post {
                balance: info.balance,
                nonce: info.nonce,
                code,
                storage,
            }
        });
        let unchanged = match (before, &post) {
            (None, None) => true,
            (Some(before), Some(post)) => {
                post.balance == u256(&before["balance"])
                    && post.nonce == u64_of(&before["nonce"])
                    && post.code
                        == before
                            .get("code")
                            .map(|c| Bytes::from(hex(c)))
                            .unwrap_or_default()
                    && post.storage.is_empty()
            }
            _ => false,
        };
        if !unchanged {
            changed.insert(*who, post);
        }
    }

    let outcome = Outcome {
        status: u64::from(receipt.success),
        gas_used: receipt.cumulative_gas_used - cumulative_before,
        state_gas,
        stop: format!("{stop:?}"),
        output,
        logs: receipt.logs.clone(),
        changed,
    };
    (sample, outcome)
}

/// gov5's `expected.logs`.
fn expected_logs(expected: &Value) -> Vec<alloy_primitives::Log> {
    expected["logs"]
        .as_array()
        .expect("logs")
        .iter()
        .map(|log| {
            alloy_primitives::Log::new_unchecked(
                address(log["address"].as_str().expect("log address")),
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

/// gov5's `expected.post` in [`Outcome::changed`]'s shape. An account's code
/// is its pre-state code unless `post` gives one.
fn expected_post(sample: &Value) -> BTreeMap<Address, Option<Post>> {
    let pre = &sample["pre"];
    sample["expected"]["post"]
        .as_object()
        .expect("post")
        .iter()
        .map(|(who, entry)| {
            let deleted = entry
                .get("deleted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let post = (!deleted).then(|| Post {
                balance: u256(&entry["balance"]),
                nonce: u64_of(&entry["nonce"]),
                code: entry
                    .get("code")
                    .or_else(|| pre.get(who).and_then(|p| p.get("code")))
                    .map(|c| Bytes::from(hex(c)))
                    .unwrap_or_default(),
                storage: entry
                    .get("storage")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .map(|(slot, value)| (u256(&Value::from(slot.as_str())), u256(value)))
                    .collect(),
            });
            (address(who), post)
        })
        .collect()
}

/// Every field (status, gas used, logs, post-state) where this node differs
/// from gov5's `expected`, one line each.
fn differences(name: &str) -> Vec<String> {
    let (sample, ours) = run(name);
    let expected = &sample["expected"];
    println!(
        "{name}: status {} gasUsed {} stateGas {} stop {} output {} bytes, {} logs, {} changed accounts",
        ours.status,
        ours.gas_used,
        ours.state_gas,
        ours.stop,
        ours.output.len(),
        ours.logs.len(),
        ours.changed.len()
    );
    assert_eq!(expected["receiptStatus"], expected["status"], "{name}");
    assert_eq!(expected["receiptGasUsed"], expected["gasUsed"], "{name}");

    let mut differences = Vec::new();
    let status = u64_of(&expected["status"]);
    if ours.status != status {
        differences.push(format!("{name}: status ours {} gov5 {status}", ours.status));
    }
    let gas_used = u64_of(&expected["gasUsed"]);
    if ours.gas_used != gas_used {
        differences.push(format!(
            "{name}: gasUsed ours {} gov5 {gas_used}",
            ours.gas_used
        ));
    }
    let logs = expected_logs(expected);
    if ours.logs != logs {
        differences.push(format!("{name}: logs ours {:?} gov5 {logs:?}", ours.logs));
    }
    let post = expected_post(&sample);
    for who in post
        .keys()
        .chain(ours.changed.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        let (o, t) = (ours.changed.get(who), post.get(who));
        if o != t {
            differences.push(format!("{name}: post {who} ours {o:?} gov5 {t:?}"));
        }
    }
    assert!(
        expected.get("returnData").is_none(),
        "{name}: no returnData on failure"
    );
    differences
}

fn assert_equal(name: &str) {
    let differences = differences(name);
    assert!(
        differences.is_empty(),
        "{name} differs from gov5:\n{}",
        differences.join("\n")
    );
}

/// R1 (block 87467, tx 0): a create with exact gas; EIP-3860's initcode
/// word cost leaves too little for the code deposit, so the initcode reaches
/// RETURN and the code deposit runs out of gas; status 0, gas used 439668.
#[test]
fn r1_code_deposit_oog_equals_gov5() {
    assert_equal("R1");
}

/// R2 (block 9894927, tx 0): a token transfer out of gas on EIP-8037
/// new-slot state gas (with EIP-8038 SSTORE); status 0, gas used 46358.
#[test]
fn r2_new_slot_state_gas_equals_gov5() {
    assert_equal("R2");
}

/// R3 (block 9894853, tx 1, after a 21000-gas transfer): a create out of
/// gas on EIP-8037 code-deposit state gas; status 0, gas used 8000000.
#[test]
fn r3_code_deposit_state_gas_equals_gov5() {
    assert_equal("R3");
}
