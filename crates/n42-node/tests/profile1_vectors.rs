//! gov5's Profile-1 conformance vectors V3 (QMDB write sets) and V4
//! (transaction validity), run against this node's execution
//! (`testdata/profile1/gov5`, byte-exact copies of n42-rs
//! `crates/n42/engine-types/testdata/profile1/gov5`; SHA-256 manifest in its
//! README).
//!
//! Ported from n42-rs `crates/n42/engine-types/src/profile1_vectors.rs` at
//! f6c2fd6aa, with n42-26's types: the chain is the Profile-1 chain spec of
//! V1's `genesis_8s.json` plus the vector's `allocAdditions`
//! (`n42_chainspec::profile1::profile1_chain_spec`, no reth Amsterdam
//! hardfork), executed by `n42_execution::N42EvmConfig` (the Amsterdam
//! execution raised by `amsterdamTime`, AM1). Each block's bundle becomes QMDB
//! operations by `n42_node::qmdb_state::gov5_block_operations`, the rule the
//! node's root job and builder apply, over the QMDB tree of the genesis alloc.
//! The block rewards (A8) are the withdrawals `devBlockReward` to the
//! coinbase and to `devFaucetAddress`.
//!
//! V2 (roots, v1.2): the receipts block executed by this node, every
//! receipt's fields and encoding, the receipts roots (with AM34 item 5's
//! EIP-7708 transfer log), the withdrawals roots and the committee evidence
//! (`v2_*`).
//!
//! V5's `builder_request_contracts.json` (EIP-8282 code at both builder
//! request addresses, no call on a native chain) runs the same way
//! (`v5_builder_request_contracts_*`); V5's header chain runs through the
//! import path in `profile1_deferred.rs`.
//!
//! V10 (EIP-7708 ETH transfer logs, with EIP-8246 SELFDESTRUCT): eight
//! chained blocks on gov5's standard genesis, receipts and QMDB roots,
//! receipt logs against the Transfer logs the EIP requires, and the
//! post-state of the SELFDESTRUCT and reverted-frame cases (`v10_*`).
//!
//! V10b (EIP-7708 edge cases): five chained blocks on the same chain setup
//! (precompile, system address and coinbase recipients, reverted frames,
//! SELFDESTRUCT to self), run like V10 plus every transaction's gas used
//! (`v10b_*`).
//!
//! V11 (Osaka/Amsterdam execution set): ten chained blocks, requests and
//! requestsHash, the EIP `expect` lines, the gas-cap refusals and the
//! EIP-6110 deposit log layouts through the import (`v11_*`).

use alloy_consensus::{BlockBody, Header};
use alloy_eips::{Typed2718, eip2718::Decodable2718};
use alloy_primitives::{Address, B256, U256};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_chainspec::profile1::{PROFILE1_REQUESTS_HASH, Profile1Config, profile1_chain_spec};
use n42_execution::{N42EvmConfig, restored_slots_for};
use n42_node::qmdb_state::{gov5_block_operations, gov5_qmdb_genesis_tree, gov5_restored_slots_key};
use n42_tx_types::{Block, N42TxEnvelope};
use reth_chainspec::ChainSpec;
use reth_evm::{
    ConfigureEvm,
    execute::{BasicBlockExecutor, Executor},
};
use reth_primitives_traits::{RecoveredBlock, SignedTransaction};
use reth_trie_common::bundle_state::BundleState;
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

fn testdata() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/profile1/gov5")
}

fn vector(name: &str) -> Value {
    let path = testdata().join(name);
    let raw = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_slice(&raw).expect("vector json")
}

fn hex(value: &Value) -> Vec<u8> {
    alloy_primitives::hex::decode(value.as_str().expect("a hex string")).expect("hex")
}

fn b256(value: &Value) -> B256 {
    B256::from_slice(&hex(value))
}

fn address(value: &Value) -> Address {
    value.as_str().expect("an address").parse().expect("address")
}

fn u64_of(value: &Value) -> u64 {
    value.as_u64().expect("a number")
}

/// V1's test genesis plus `additions`, through the Profile-1 chain-spec
/// parser (P4, A5-A8, the closed key lists).
fn chain(additions: &Value) -> (Arc<ChainSpec>, Profile1Config) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json");
    let genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis_8s.json")).expect("json");
    chain_on(genesis, additions)
}

/// `genesis` plus `additions`, through the Profile-1 chain-spec parser.
fn chain_on(mut genesis: Value, additions: &Value) -> (Arc<ChainSpec>, Profile1Config) {
    for (who, account) in additions.as_object().expect("allocAdditions") {
        genesis["alloc"][who] = account.clone();
    }
    let (spec, config, _) = profile1_chain_spec(&genesis).expect("a valid Profile-1 genesis");
    (Arc::new(spec), config)
}

/// The genesis state as the executor reads it.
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

/// A block's post-state written back into `db` for the next block.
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

/// A8: `devBlockReward` to the coinbase and to the faucet, as withdrawals.
fn rewards(config: &Profile1Config, coinbase: Address) -> Vec<alloy_eips::eip4895::Withdrawal> {
    let rewards = [coinbase, config.dev_faucet_address].map(|address| n42_consensus::Gov5Reward {
        address,
        amount: config.dev_block_reward,
    });
    n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("whole gwei")
}

/// The vector's header fields as an executable Profile-1 header.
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
        slot_number: Some(number),
        ..Default::default()
    }
}

fn decode(raw: &[u8]) -> Result<N42TxEnvelope, String> {
    let mut buf = raw;
    let tx = N42TxEnvelope::decode_2718(&mut buf).map_err(|e| e.to_string())?;
    if !buf.is_empty() {
        return Err("trailing bytes".to_owned());
    }
    Ok(tx)
}

fn block_of(
    config: &Profile1Config,
    fields: &Value,
    txs: Vec<N42TxEnvelope>,
) -> Result<RecoveredBlock<Block>, String> {
    let header = header(fields);
    let senders = txs
        .iter()
        .map(|tx| tx.try_recover().map_err(|e| format!("recover: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    let body = BlockBody {
        transactions: txs,
        ommers: Vec::new(),
        withdrawals: Some(rewards(config, header.beneficiary).into()),
    };
    Ok(RecoveredBlock::new_unhashed(Block { header, body }, senders))
}

/// Executes `block` on `db` as the node's import does; returns the bundle
/// and the restored slots the tracking executor filed for it.
fn execute(
    evm: &N42EvmConfig,
    db: CacheDB<EmptyDB>,
    block: &RecoveredBlock<Block>,
) -> Result<(BundleState, Vec<n42_execution::RestoredSlot>), String> {
    let Ok(env) = evm.evm_env(block.header());
    let env_key = n42_execution::restored_slots_env_key(&env.block);
    let output = BasicBlockExecutor::new(evm.clone(), db)
        .execute(block)
        .map_err(|e| e.to_string())?;
    let restored = restored_slots_for(gov5_restored_slots_key(block.sealed_block(), env_key))
        .map(|restored| restored.as_ref().clone())
        .unwrap_or_default();
    Ok((output.state, restored))
}

// --------------------------------------------------------------------- V3 --

/// One operation: key, and the value (`None` = delete).
type Op = (B256, Option<Vec<u8>>);

fn expected_ops(block: &Value) -> Vec<Op> {
    let mut ops: Vec<Op> = Vec::new();
    for op in block["accountOps"].as_array().expect("accountOps") {
        let value = (op["op"] == "write").then(|| hex(&op["qmdbValue"]));
        ops.push((b256(&op["qmdbKeyHash"]), value));
    }
    for op in block["storageOps"].as_array().expect("storageOps") {
        let value = (op["op"] == "write").then(|| hex(&op["value"]));
        ops.push((b256(&op["qmdbKeyHash"]), value));
    }
    ops.sort();
    ops
}

/// What one V3 block came to on this node.
#[derive(Debug)]
struct V3Block {
    case: String,
    ours: Vec<Op>,
    theirs: Vec<Op>,
    our_root: B256,
    their_root: B256,
    must_not_appear: Vec<(Address, bool)>,
}

/// Runs a V3 file's blocks in order, each on the post-state of the one
/// before (ours, so a difference carries forward and shows where it starts).
fn run_v3(file: &str) -> (B256, B256, Vec<V3Block>) {
    run_v3_on(&vector(file), &[])
}

/// [`run_v3`] on a vector value (a test may change its alloc additions).
/// `empty_leaves`: accounts that hold gov5's empty-account leaf `[0]` before
/// block 1 (the genesis tree keeps none), as a retained leaf of an earlier
/// block would; the genesis-root check is then skipped.
fn run_v3_on(vector: &Value, empty_leaves: &[Address]) -> (B256, B256, Vec<V3Block>) {
    let (spec, config) = chain(&vector["allocAdditions"]);
    let evm = N42EvmConfig::new(spec.clone());
    let blocks = vector["blocks"].as_array().expect("blocks");

    let mut tree = gov5_qmdb_genesis_tree(&spec.genesis).expect("the genesis tree");
    let genesis_root = B256::from(tree.root());
    if empty_leaves.is_empty() {
        assert_eq!(
            spec.genesis_header().state_root,
            genesis_root,
            "the genesis header carries the QMDB root"
        );
    } else {
        let mut seeds: Vec<_> = empty_leaves
            .iter()
            .map(|who| n42_twig_core::qmdb_compat::QmdbOperation {
                key: n42_twig_core::qmdb_compat::gov5_account_key(&who.0.0),
                value: Some(vec![0]),
            })
            .collect();
        seeds.sort_by_key(|op| op.key);
        tree.apply_sorted_ops(seeds).expect("the seeded empty leaves");
    }

    let mut db = genesis_state(&spec);
    let mut out = Vec::new();
    for block in blocks {
        let case = block["case"].as_str().expect("case").to_owned();
        let txs = block["transactions"]
            .as_array()
            .expect("transactions")
            .iter()
            .map(|raw| decode(&hex(raw)).expect("a V3 transaction decodes"))
            .collect();
        let recovered = block_of(&config, &block["header"], txs).expect("a V3 block");
        let (state, restored) = execute(&evm, db.clone(), &recovered)
            .unwrap_or_else(|e| panic!("{case}: execution: {e}"));
        let operations =
            gov5_block_operations(&state, &restored, &spec, recovered.header().timestamp);
        let mut ours: Vec<Op> = operations
            .iter()
            .map(|op| (B256::from(op.key), op.value.clone()))
            .collect();
        ours.sort();
        let our_root = B256::from(tree.apply_sorted_ops(operations).expect("the block applies"));
        apply(&mut db, &state);
        let must_not_appear = block["mustNotAppear"]
            .as_array()
            .expect("mustNotAppear")
            .iter()
            .map(|who| {
                let who = address(who);
                let key = B256::from(n42_twig_core::qmdb_compat::gov5_account_key(&who.0.0));
                (who, ours.iter().any(|(k, _)| *k == key))
            })
            .collect();
        out.push(V3Block {
            case,
            theirs: expected_ops(block),
            ours,
            our_root,
            their_root: b256(&block["qmdbStateRoot"]),
            must_not_appear,
        });
    }
    (genesis_root, b256(&vector["genesisQmdbStateRoot"]), out)
}

/// Every difference of a V3 file, one line per block.
fn v3_differences(file: &str) -> Vec<String> {
    let (our_genesis, their_genesis, blocks) = run_v3(file);
    let mut differences = Vec::new();
    if our_genesis != their_genesis {
        differences.push(format!("genesis root ours {our_genesis} gov5 {their_genesis}"));
    }
    for block in &blocks {
        for (who, present) in &block.must_not_appear {
            if *present {
                differences.push(format!("{}: {who} must not appear", block.case));
            }
        }
        if block.ours != block.theirs || block.our_root != block.their_root {
            let only_ours: Vec<_> = block
                .ours
                .iter()
                .filter(|op| !block.theirs.contains(op))
                .collect();
            let only_theirs: Vec<_> = block
                .theirs
                .iter()
                .filter(|op| !block.ours.contains(op))
                .collect();
            differences.push(format!(
                "{}: root ours {} gov5 {}; only ours {only_ours:?}; only gov5 {only_theirs:?}",
                block.case, block.our_root, block.their_root
            ));
        } else {
            println!("{file} {}: equal ({} ops, root {})", block.case, block.ours.len(), block.our_root);
        }
    }
    differences
}

fn assert_v3(file: &str, cases: usize) {
    let vector = vector(file);
    assert_eq!(vector["blocks"].as_array().unwrap().len(), cases, "{file}");
    let differences = v3_differences(file);
    assert!(differences.is_empty(), "{file}:\n{}", differences.join("\n"));
}

/// The genesis header hash with the vector's alloc additions equals the one
/// gov5's block 1 names.
#[test]
fn v3_genesis_hash_equals_gov5() {
    for file in ["V3/main.json", "V3/system_address_live.json"] {
        let vector = vector(file);
        let (spec, _) = chain(&vector["allocAdditions"]);
        assert_eq!(
            spec.genesis_hash(),
            b256(&vector["blocks"][0]["header"]["parentHash"]),
            "{file}"
        );
    }
}

/// V3 `main.json`: seven blocks, every write set and root equal to gov5's.
#[test]
fn v3_main_write_sets_and_roots_equal_gov5() {
    assert_v3("V3/main.json", 7);
}

/// An empty account that exists in the execution state (a CP1 dump row is
/// written as an empty account) and is touched by a zero-value transfer is
/// removed by EIP-161: its leaf gets a delete op, as gov5 deletes the leaf.
/// V3 `empty-account-touch` with its recipient added to the genesis as an
/// empty account. 26-only, no cross-client reference: gov5 has not published
/// ops or a root for this variant, so it checks the delete op and gov5's
/// other ops only, and is not counted as a cross-client vector.
#[test]
fn a_touched_existing_empty_account_gets_a_delete_op() {
    use alloy_consensus::Transaction;
    let mut vector = vector("V3/main.json");
    let touch = vector["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["case"] == "empty-account-touch")
        .expect("the empty-account-touch block")
        .clone();
    let tx = decode(&hex(&touch["transactions"][0])).expect("the touch transaction");
    let target = tx.to().expect("a call");
    assert!(tx.value().is_zero());
    vector["allocAdditions"][target.to_string()] = serde_json::json!({ "balance": "0x0" });

    let (spec, _) = chain(&vector["allocAdditions"]);
    let tree = gov5_qmdb_genesis_tree(&spec.genesis).expect("the genesis tree");
    let key = n42_twig_core::qmdb_compat::gov5_account_key(&target.0.0);
    // The Profile-1 genesis tree drops empty alloc accounts; the retained
    // `[0]` leaf is seeded by `run_v3_on`.
    assert_eq!(tree.get(&key), None);

    let (_, _, blocks) = run_v3_on(&vector, &[target]);
    let block = blocks
        .iter()
        .find(|block| block.case == "empty-account-touch")
        .unwrap();
    assert!(
        block.ours.contains(&(B256::from(key), None)),
        "the touched empty account must be deleted: {:?}",
        block.ours
    );
    // The other ops are gov5's for the never-existing recipient (no op for it).
    let rest: Vec<_> = block
        .ours
        .iter()
        .filter(|op| op.0 != B256::from(key))
        .cloned()
        .collect();
    assert_eq!(rest, block.theirs);
}

/// V3 `system_address_live.json`: `0xff..fe` exists (1 wei) and is never
/// written (D3).
#[test]
fn v3_system_address_live_write_sets_and_roots_equal_gov5() {
    assert_v3("V3/system_address_live.json", 2);
}

// --------------------------------------------------------------------- V4 --

/// This node's verdict on one V4 transaction: the first stage that refused.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Refused {
    /// The consensus envelope does not decode it.
    Decode(String),
    /// C1-C4: only 0x00, 0x01, 0x02 and 0x04 on Profile 1.
    TypeRule(String),
    /// C5: its gas limit exceeds the block's gas limit.
    BlockGas(u64),
    /// The import of block 1 carrying it alone refuses.
    Execution(String),
}

fn judge(spec: &Arc<ChainSpec>, config: &Profile1Config, block: &Value, raw: &[u8]) -> Result<(), Refused> {
    let tx = decode(raw).map_err(Refused::Decode)?;
    n42_chainspec::profile1::check_profile1_tx_type(tx.ty()).map_err(Refused::TypeRule)?;
    let gas_limit = alloy_consensus::Transaction::gas_limit(&tx);
    if gas_limit > u64_of(&block["gasLimit"]) {
        return Err(Refused::BlockGas(gas_limit));
    }
    import_alone(spec, config, block, tx).map_err(Refused::Execution)
}

/// The import alone (no type gate, no gas pre-check) of block 1 carrying
/// the transaction: what block execution says by itself.
fn import_alone(
    spec: &Arc<ChainSpec>,
    config: &Profile1Config,
    block: &Value,
    tx: N42TxEnvelope,
) -> Result<(), String> {
    let recovered = block_of(config, block, vec![tx])?;
    let evm = N42EvmConfig::new(spec.clone());
    execute(&evm, genesis_state(spec), &recovered).map(|_| ())
}

/// Every V4 case judged; `(case, gov5 verdict, gov5 stage, ours)`.
fn run_v4() -> Vec<(String, String, String, Result<(), Refused>)> {
    let vector = vector("V4/transactions.json");
    let (spec, config) = chain(&vector["allocAdditions"]);
    vector["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .map(|case| {
            let ours = judge(&spec, &config, &vector["block"], &hex(&case["raw"]));
            (
                case["case"].as_str().expect("case").to_owned(),
                case["verdict"].as_str().expect("verdict").to_owned(),
                case["refusedAt"].as_str().unwrap_or("-").to_owned(),
                ours,
            )
        })
        .collect()
}

/// V4: every case gets gov5's verdict (valid / invalid) on this node. The
/// stage may differ and is printed; the verdict is the vector.
#[test]
fn v4_transaction_verdicts_equal_gov5() {
    let mut differences = Vec::new();
    for (case, verdict, stage, ours) in run_v4() {
        println!("{case:24} gov5 {verdict:7} at {stage:10} | ours {ours:?}");
        if ours.is_ok() != (verdict == "valid") {
            differences.push(format!("{case}: gov5 {verdict} at {stage}, ours {ours:?}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// The import alone (block execution without the type gate and the gas
/// pre-check) on each V4 case, printed; for the report.
#[test]
fn v4_the_import_alone() {
    let vector = vector("V4/transactions.json");
    let (spec, config) = chain(&vector["allocAdditions"]);
    for case in vector["cases"].as_array().expect("cases") {
        let name = case["case"].as_str().expect("case");
        let alone = decode(&hex(&case["raw"]))
            .and_then(|tx| import_alone(&spec, &config, &vector["block"], tx));
        println!("{name:24} gov5 {:7} | import alone {alone:?}", case["verdict"].as_str().unwrap());
    }
}

/// C5: a transaction at the 2^32-1 cap, or over it, is above the 480M block
/// gas limit and refused for that; one at exactly the block gas limit is
/// valid and executes.
#[test]
fn v4_c5_gas_above_the_block_limit_is_refused() {
    let verdicts = run_v4();
    let of = |name: &str| {
        verdicts
            .iter()
            .find(|(case, ..)| case == name)
            .map(|(.., ours)| ours.clone())
            .expect(name)
    };
    assert_eq!(of("gas-at-block-limit"), Ok(()));
    assert_eq!(of("gas-at-cap"), Err(Refused::BlockGas(u32::MAX as u64)));
    assert_eq!(of("gas-over-cap"), Err(Refused::BlockGas(1 << 32)));
}

// ---------------------------------------------------------------- EIP-8282 --

/// Puts the two EIP-8282 predeploys into `db`: alloy-eips' code, nonce 1, the
/// excess slot (0) at the inhibitor 2^256-1 a deployment leaves, and one
/// queued request each (count 1, queue tail 1, the entry's slots from 4 on:
/// six for a builder deposit, three for an exit). A system call would reset
/// the excess and drain the queue into a 0x03 / 0x04 request.
fn deploy_eip8282_predeploys(db: &mut CacheDB<EmptyDB>) {
    use alloy_eips::eip8282::{
        BUILDER_DEPOSIT_CONTRACT_ADDRESS, BUILDER_DEPOSIT_CONTRACT_CODE,
        BUILDER_EXIT_CONTRACT_ADDRESS, BUILDER_EXIT_CONTRACT_CODE,
    };
    for (who, code, entry_slots) in [
        (BUILDER_DEPOSIT_CONTRACT_ADDRESS, &BUILDER_DEPOSIT_CONTRACT_CODE, 6u64),
        (BUILDER_EXIT_CONTRACT_ADDRESS, &BUILDER_EXIT_CONTRACT_CODE, 3),
    ] {
        db.insert_account_info(
            &who,
            AccountInfo {
                nonce: 1,
                code_hash: alloy_primitives::keccak256(code),
                code: Some(Bytecode::new_raw(code.clone())),
                ..Default::default()
            },
        );
        db.insert_account_storage(&who, &U256::ZERO, &U256::MAX);
        db.insert_account_storage(&who, &U256::from(1), &U256::from(1));
        db.insert_account_storage(&who, &U256::from(3), &U256::from(1));
        for slot in 4..4 + entry_slots {
            db.insert_account_storage(&who, &U256::from(slot), &U256::from(0x4242_0000 + slot));
        }
    }
}

const EIP8282_ADDRESSES: [Address; 2] = [
    alloy_eips::eip8282::BUILDER_DEPOSIT_CONTRACT_ADDRESS,
    alloy_eips::eip8282::BUILDER_EXIT_CONTRACT_ADDRESS,
];

/// What one block of [`run_eip8282_blocks`] came to.
struct Eip8282Block {
    ops: Vec<Op>,
    root: B256,
    state: BundleState,
    requests: alloy_eips::eip7685::Requests,
}

/// V3 main's first two blocks (empty, plain transfer) executed in turn on
/// `db` by `evm`, the EIP-8282 predeploys put into the state before block
/// `deploy_before` when it is `Some`: each block's sorted QMDB operations and
/// root (over the QMDB tree of `spec`'s genesis, which never holds the
/// predeploys, so roots compare the blocks' own writes), bundle and requests.
fn run_eip8282_blocks(
    spec: &Arc<ChainSpec>,
    config: &Profile1Config,
    deploy_before: Option<usize>,
) -> Vec<Eip8282Block> {
    let evm = N42EvmConfig::new(spec.clone());
    let vector = vector("V3/main.json");
    let mut tree = gov5_qmdb_genesis_tree(&spec.genesis).expect("the genesis tree");
    let mut db = genesis_state(spec);
    let mut out = Vec::new();
    for (index, block) in vector["blocks"].as_array().expect("blocks").iter().take(2).enumerate() {
        if deploy_before == Some(index) {
            deploy_eip8282_predeploys(&mut db);
        }
        let txs = block["transactions"]
            .as_array()
            .expect("transactions")
            .iter()
            .map(|raw| decode(&hex(raw)).expect("a V3 transaction decodes"))
            .collect();
        let recovered = block_of(config, &block["header"], txs).expect("a V3 block");
        let env_key = n42_execution::restored_slots_env_key(
            &evm.evm_env(recovered.header()).expect("env").block,
        );
        let output = BasicBlockExecutor::new(evm.clone(), db.clone())
            .execute(&recovered)
            .expect("the block executes");
        let restored = restored_slots_for(gov5_restored_slots_key(recovered.sealed_block(), env_key))
            .map(|restored| restored.as_ref().clone())
            .unwrap_or_default();
        let operations =
            gov5_block_operations(&output.state, &restored, spec, recovered.header().timestamp);
        let mut ops: Vec<Op> = operations
            .iter()
            .map(|op| (B256::from(op.key), op.value.clone()))
            .collect();
        ops.sort();
        let root = B256::from(tree.apply_sorted_ops(operations).expect("the block applies"));
        apply(&mut db, &output.state);
        out.push(Eip8282Block {
            ops,
            root,
            state: output.state,
            requests: output.result.requests,
        });
    }
    out
}

/// Every block of `deployed` equals the same block of `empty` (QMDB write
/// set, root, requests) and leaves both predeploys alone.
fn assert_no_eip8282_calls(empty: &[Eip8282Block], deployed: &[Eip8282Block]) {
    for (block, (empty, deployed)) in empty.iter().zip(deployed).enumerate() {
        for who in EIP8282_ADDRESSES {
            assert!(!deployed.state.state.contains_key(&who), "block {block}: {who} changed");
        }
        assert!(
            deployed.requests.iter().all(|r| !matches!(r.first(), Some(0x03 | 0x04))),
            "block {block}: a builder request"
        );
        assert_eq!(deployed.requests, empty.requests, "block {block}: requests");
        assert_eq!(deployed.ops, empty.ops, "block {block}: QMDB write set");
        assert_eq!(deployed.root, empty.root, "block {block}: QMDB root");
    }
}

/// A Profile-1 chain under its Amsterdam execution makes no EIP-8282
/// builder-request call even with code (and queued requests) at both
/// predeploys from the start: their state is untouched, no 0x03 / 0x04
/// request, and every block's QMDB write set, root and requests equal those
/// of the same blocks with the addresses empty (gov5: no
/// `UsesEIP8282BuilderRequests` on a native chain; standard D2).
#[test]
fn profile1_amsterdam_makes_no_eip8282_calls() {
    let vector = vector("V3/main.json");
    let (spec, config) = chain(&vector["allocAdditions"]);
    let timestamp = u64_of(&vector["blocks"][0]["header"]["timestamp"]);
    assert!(
        N42EvmConfig::new(spec.clone()).amsterdam_execution_active_at(timestamp),
        "the blocks run the Amsterdam rules"
    );
    assert!(!n42_execution::eip8282_builder_requests_active(&spec.genesis));

    let empty = run_eip8282_blocks(&spec, &config, None);
    let deployed = run_eip8282_blocks(&spec, &config, Some(0));
    assert_no_eip8282_calls(&empty, &deployed);
}

/// The same with the predeploys appearing mid-chain, as a Nick's-method
/// CREATE in block k would leave them: code in the state after block k (0),
/// block k+1 (1) executed on it. Block k+1 makes no call and equals the same
/// block with the addresses empty.
#[test]
fn profile1_mid_chain_eip8282_deploy_makes_no_calls() {
    let vector = vector("V3/main.json");
    let (spec, config) = chain(&vector["allocAdditions"]);
    let empty = run_eip8282_blocks(&spec, &config, None);
    let deployed = run_eip8282_blocks(&spec, &config, Some(1));
    assert_no_eip8282_calls(&empty, &deployed);
}

/// The upstream default stays on for a chain that is not N42-native: the
/// same alloc and blocks on a genesis without the Profile-1 and HotStuff keys,
/// with reth's Amsterdam scheduled, make both calls — each resets its
/// contract's excess slot and drains the queued request into a 0x03 / 0x04
/// request (and so this is what the tests above would see without the gate).
#[test]
fn non_native_amsterdam_chain_keeps_the_eip8282_calls() {
    use reth_chainspec::{EthereumHardfork, ForkCondition};

    let vector = vector("V3/main.json");
    let (spec, config) = chain(&vector["allocAdditions"]);
    let mut plain = (*spec).clone();
    for key in ["n42Profile", "consensus", "hotstuff"] {
        plain.genesis.config.extra_fields.remove(key);
    }
    plain
        .hardforks
        .insert(EthereumHardfork::Amsterdam, ForkCondition::Timestamp(0));
    let spec = Arc::new(plain);
    assert!(n42_execution::eip8282_builder_requests_active(&spec.genesis));
    assert!(n42_execution::profile1_amsterdam_execution_at(spec.as_ref()).is_none());

    let deployed = run_eip8282_blocks(&spec, &config, Some(0));
    let first = &deployed[0];
    for who in EIP8282_ADDRESSES {
        let account = first.state.state.get(&who).unwrap_or_else(|| panic!("{who} was not called"));
        let excess = account.storage.get(&U256::ZERO).expect("the excess slot changed");
        assert_eq!(excess.original_value(), U256::MAX, "{who}");
        assert_eq!(excess.present_value, U256::ZERO, "{who}");
    }
    for request_type in [0x03, 0x04] {
        assert!(
            first.requests.iter().any(|r| r.first() == Some(&request_type) && r.len() > 1),
            "no {request_type:#04x} request"
        );
    }
}

// ------------------------------------------ V5 builder request contracts --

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

/// `builder_request_contracts.json`'s `allocAdditions` with the code as the
/// hex our genesis parser reads (gov5 writes it as base64).
fn v5_builder_alloc(vector: &Value) -> Value {
    let mut additions = vector["allocAdditions"].clone();
    for account in additions.as_object_mut().expect("allocAdditions").values_mut() {
        if let Some(code) = account.get("code").and_then(Value::as_str) {
            let code = alloy_primitives::hex::encode_prefixed(base64(code));
            account["code"] = Value::String(code);
        }
    }
    additions
}

/// What one block of the builder-request case came to on this node.
struct V5BuilderBlock {
    ops: Vec<Op>,
    root: B256,
    state: BundleState,
    receipts_root: B256,
    gas_used: u64,
    requests: alloy_eips::eip7685::Requests,
}

/// The block header gov5's V3 runner builds for the case's block: its
/// number, time and parent, the first validator as coinbase, the genesis gas
/// limit, base fee 1 gwei and parentBeaconBlockRoot 0x11..11.
fn v5_builder_header(spec: &ChainSpec, config: &Profile1Config, block: &Value, parent: B256) -> Value {
    serde_json::json!({
        "number": block["number"],
        "timestamp": block["timestamp"],
        "parentHash": parent,
        "coinbase": config.validators[0].address,
        "gasLimit": spec.genesis.gas_limit,
        "baseFeePerGas": 1_000_000_000u64,
        "parentBeaconBlockRoot": B256::repeat_byte(0x11),
        "prevRandao": B256::ZERO,
    })
}

/// The parent hash of each block of the case. gov5's runner hashes its own
/// unsealed headers, which the vector does not list; each block's EIP-2935
/// write (slot `(n - 1) % 8191` = the parent hash) names it. Block 1's
/// parent is the genesis, which the same write must name.
fn v5_builder_parents(spec: &ChainSpec, vector: &Value) -> Vec<B256> {
    let history = alloy_eips::eip2935::HISTORY_STORAGE_ADDRESS;
    vector["blocks"]
        .as_array()
        .expect("blocks")
        .iter()
        .map(|block| {
            let slot = B256::from(U256::from(u64_of(&block["number"]) - 1));
            let written = block["storageOps"]
                .as_array()
                .expect("storageOps")
                .iter()
                .find(|op| address(&op["address"]) == history && b256(&op["slot"]) == slot)
                .map(|op| b256(&op["value"]))
                .expect("the EIP-2935 parent-hash write");
            if u64_of(&block["number"]) == 1 {
                assert_eq!(written, spec.genesis_hash(), "block 1's parent is this genesis");
            }
            written
        })
        .collect()
}

/// Runs the case's blocks in turn on the genesis state of `spec` with `evm`;
/// the write sets are taken by the rules of `rules` (the native chain), over
/// its genesis QMDB tree.
fn run_v5_builder(
    vector: &Value,
    rules: &Arc<ChainSpec>,
    config: &Profile1Config,
    evm: &N42EvmConfig,
) -> (Vec<V5BuilderBlock>, CacheDB<EmptyDB>) {
    let mut tree = gov5_qmdb_genesis_tree(&rules.genesis).expect("the genesis tree");
    let mut db = genesis_state(rules);
    let parents = v5_builder_parents(rules, vector);
    let mut out = Vec::new();
    for (block, parent) in vector["blocks"].as_array().expect("blocks").iter().zip(parents) {
        let txs = block["transactions"]
            .as_array()
            .expect("transactions")
            .iter()
            .map(|raw| decode(&hex(raw)).expect("a V5 transaction decodes"))
            .collect();
        let fields = v5_builder_header(rules, config, block, parent);
        let recovered = block_of(config, &fields, txs).expect("a V5 block");
        let env_key =
            n42_execution::restored_slots_env_key(&evm.evm_env(recovered.header()).expect("env").block);
        let output = BasicBlockExecutor::new(evm.clone(), db.clone())
            .execute(&recovered)
            .unwrap_or_else(|e| panic!("{}: execution: {e}", block["name"]));
        let restored = restored_slots_for(gov5_restored_slots_key(recovered.sealed_block(), env_key))
            .map(|restored| restored.as_ref().clone())
            .unwrap_or_default();
        let operations =
            gov5_block_operations(&output.state, &restored, rules, recovered.header().timestamp);
        let mut ops: Vec<Op> = operations.iter().map(|op| (B256::from(op.key), op.value.clone())).collect();
        ops.sort();
        let root = B256::from(tree.apply_sorted_ops(operations).expect("the block applies"));
        apply(&mut db, &output.state);
        out.push(V5BuilderBlock {
            ops,
            root,
            receipts_root: n42_consensus::gov5_native_receipts_root(&output.result.receipts),
            gas_used: output.result.gas_used,
            requests: output.result.requests,
            state: output.state,
        });
    }
    (out, db)
}

/// QMDB key of slot 0 of `who`.
fn slot0_key(who: Address) -> B256 {
    B256::from(n42_twig_core::qmdb_compat::gov5_storage_key(&who.0.0, &[0u8; 32]))
}

/// V5 `builder_request_contracts.json` (gov5 `TestProfile1VectorV5BuilderRequestContracts`):
/// code at both EIP-8282 addresses from the genesis on a native Profile-1
/// chain. With the native switch off (the default here) the code never runs:
/// every block's QMDB write set and root, receipts root, gasUsed (EIP-8037),
/// requests (types 0x01 / 0x02 only) and requestsHash equal gov5's, and both
/// accounts stay as the genesis made them, in no write set.
#[test]
fn v5_builder_request_contracts_equal_gov5_without_eip8282_calls() {
    let vector = vector("V5/builder_request_contracts.json");
    assert_eq!(vector["case"], "builder-request-contract-code-no-call");
    assert_eq!(
        [address(&vector["builderDepositAddress"]), address(&vector["builderExitAddress"])],
        EIP8282_ADDRESSES
    );
    let additions = v5_builder_alloc(&vector);
    let code = alloy_primitives::hex!("5f546001015f5500");
    let code_hash = b256(&vector["builderCodeHash"]);
    assert_eq!(alloy_primitives::keccak256(code), code_hash);
    for who in EIP8282_ADDRESSES {
        let account = &additions[who.to_string().to_lowercase()];
        assert_eq!(hex(&account["code"]), code, "{who}");
        assert_eq!(account["nonce"], 1, "{who}");
    }
    let (spec, config) = chain(&additions);
    assert!(!n42_execution::eip8282_builder_requests_active(&spec.genesis));
    assert_eq!(
        B256::from(gov5_qmdb_genesis_tree(&spec.genesis).expect("tree").root()),
        b256(&vector["genesisQmdbStateRoot"]),
        "genesis QMDB root"
    );
    let evm = N42EvmConfig::new(spec.clone());
    let (blocks, db) = run_v5_builder(&vector, &spec, &config, &evm);
    let theirs = vector["blocks"].as_array().expect("blocks");
    assert_eq!(blocks.len(), 2);

    let mut differences = Vec::new();
    for (ours, theirs) in blocks.iter().zip(theirs) {
        let name = theirs["name"].as_str().unwrap();
        let mut differ = |field: &str, ours: String, gov5: String| {
            if ours != gov5 {
                differences.push(format!("{name}: {field} ours {ours} gov5 {gov5}"));
            }
        };
        differ("stateRoot", ours.root.to_string(), theirs["stateRoot"].as_str().unwrap().to_owned());
        differ(
            "receiptsRoot",
            ours.receipts_root.to_string(),
            theirs["receiptsRoot"].as_str().unwrap().to_owned(),
        );
        differ("gasUsed", ours.gas_used.to_string(), u64_of(&theirs["gasUsed"]).to_string());
        differ(
            "requestsHash",
            ours.requests.requests_hash().to_string(),
            theirs["requestsHash"].as_str().unwrap().to_owned(),
        );
        let requests: Vec<Vec<u8>> = ours.requests.iter().map(|r| r.to_vec()).collect();
        let gov5_requests: Vec<Vec<u8>> = theirs["requests"].as_array().unwrap().iter().map(hex).collect();
        differ("requests", format!("{requests:02x?}"), format!("{gov5_requests:02x?}"));
        differ("write set", format!("{:?}", ours.ops), format!("{:?}", expected_ops(theirs)));
        println!("V5 8282 {name}: stateRoot {} receiptsRoot {} gasUsed {}", ours.root, ours.receipts_root, ours.gas_used);

        assert!(
            requests.iter().all(|r| matches!(r.first(), Some(0x01 | 0x02))),
            "{name}: only EIP-7002 / EIP-7251 requests"
        );
        for who in EIP8282_ADDRESSES {
            assert!(!ours.state.state.contains_key(&who), "{name}: {who} changed");
            let account_key = B256::from(n42_twig_core::qmdb_compat::gov5_account_key(&who.0.0));
            assert!(!ours.ops.iter().any(|(key, _)| *key == account_key || *key == slot0_key(who)), "{name}: {who}");
            for op in theirs["accountOps"].as_array().unwrap().iter().chain(theirs["storageOps"].as_array().unwrap()) {
                assert_ne!(address(&op["address"]), who, "{name}: gov5's write set names {who}");
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    assert_eq!(theirs[1]["requests"].as_array().map(Vec::len), Some(2), "both requests in block 2");

    // After every block: code, nonce and slot 0 of both as the genesis made them.
    for who in EIP8282_ADDRESSES {
        let info = db.cache.accounts.get(&who).cloned().flatten().expect("in the state");
        assert_eq!((info.nonce, info.code_hash, info.balance), (1, code_hash, U256::ZERO), "{who}");
        let slot0 = db.cache.storage.get(&who).and_then(|storage| storage.slots.get(&U256::ZERO).copied());
        assert_eq!(slot0.unwrap_or_default(), U256::ZERO, "{who}: slot 0");
    }
}

/// The same case with the switch forced on, as gov5's sensitivity run does
/// ("chain config made non-native"): the genesis without `n42Profile`,
/// `consensus` and `hotstuff` (so `eip8282_builder_requests_active` is true)
/// and reth's Amsterdam from 0 (so evm2 runs the Amsterdam spec). Each block
/// then calls both addresses: slot 0 of each is written (1 after block 1, 2
/// after block 2) and every stateRoot differs from gov5's.
#[test]
fn v5_builder_request_contracts_with_eip8282_calls_write_the_slots() {
    use reth_chainspec::{EthereumHardfork, ForkCondition};

    let vector = vector("V5/builder_request_contracts.json");
    let (spec, config) = chain(&v5_builder_alloc(&vector));
    let mut plain = (*spec).clone();
    for key in ["n42Profile", "consensus", "hotstuff"] {
        plain.genesis.config.extra_fields.remove(key);
    }
    plain.hardforks.insert(EthereumHardfork::Amsterdam, ForkCondition::Timestamp(0));
    assert!(n42_execution::eip8282_builder_requests_active(&plain.genesis));
    let flipped = N42EvmConfig::new(Arc::new(plain));

    let (blocks, _) = run_v5_builder(&vector, &spec, &config, &flipped);
    for (index, (ours, theirs)) in blocks.iter().zip(vector["blocks"].as_array().unwrap()).enumerate() {
        let name = theirs["name"].as_str().unwrap();
        let calls = U256::from(index + 1);
        for who in EIP8282_ADDRESSES {
            let account = ours.state.state.get(&who).unwrap_or_else(|| panic!("{name}: {who} not called"));
            let slot = account.storage.get(&U256::ZERO).expect("slot 0 written");
            assert_eq!(slot.present_value, calls, "{name}: {who}");
            let written = ours.ops.iter().find(|(key, _)| *key == slot0_key(who));
            assert!(written.is_some_and(|(_, value)| value.is_some()), "{name}: {who} slot 0 not in the write set");
        }
        assert_ne!(ours.root, b256(&theirs["stateRoot"]), "{name}: stateRoot");
        // The rest of the case is not the switch's: receipts, gas, requests as gov5's.
        assert_eq!(ours.receipts_root, b256(&theirs["receiptsRoot"]), "{name}");
        assert_eq!(ours.gas_used, u64_of(&theirs["gasUsed"]), "{name}");
        assert_eq!(ours.requests.requests_hash(), b256(&theirs["requestsHash"]), "{name}");
    }
}

// --------------------------------------------------------------------- V2 --
//
// gov5's V2 (roots; `testdata/profile1/gov5/V2`, a byte-exact copy of gov5
// 08ecf671 `internal/testdata/profile1/vectors/V2`). The receipts block is
// executed here, by the node's executor, on V1's genesis plus the vector's
// sender (the standard genesis and V1's share every execution-relevant
// field), and each receipt must equal gov5's field by field and byte by
// byte. AM34 item 5: the plain 1-wei transfer's receipt carries the
// Amsterdam EIP-7708 transfer log from `0xff..fe`, and the receipts root
// includes it.

/// SHA-256 of `V2/roots.json` as gov5 published it.
const V2_ROOTS_SHA256: &str = "deff5a4736778ef0b70aedc30f747d7ccd89422479393d37cba04fc541cdef18";

fn v2() -> Value {
    use sha2::Digest;
    let raw = std::fs::read(testdata().join("V2/roots.json")).expect("V2/roots.json");
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
        V2_ROOTS_SHA256,
        "V2/roots.json is not gov5's byte-exact copy"
    );
    serde_json::from_slice(&raw).expect("json")
}

/// The vector's logs of one receipt.
fn v2_logs(receipt: &Value) -> Vec<alloy_primitives::Log> {
    receipt["logs"]
        .as_array()
        .expect("logs")
        .iter()
        .map(|log| {
            alloy_primitives::Log::new_unchecked(
                address(&log["address"]),
                log["topics"].as_array().expect("topics").iter().map(b256).collect(),
                hex(&log["data"]).into(),
            )
        })
        .collect()
}

/// The receipts of V2's block as this node's executor produces them.
fn v2_receipts(vector: &Value) -> Vec<n42_tx_types::Receipt> {
    let (spec, config) = chain(&vector["allocAdditions"]);
    let evm = N42EvmConfig::new(spec.clone());
    let txs = vector["transactions"]
        .as_array()
        .expect("transactions")
        .iter()
        .map(|raw| decode(&hex(raw)).expect("a V2 transaction decodes"))
        .collect();
    let block = block_of(&config, &vector["receiptsBlock"], txs).expect("the V2 block");
    let output = BasicBlockExecutor::new(evm, genesis_state(&spec))
        .execute(&block)
        .expect("the V2 block executes");
    output.result.receipts
}

#[test]
fn v2_receipts_and_receipts_roots_equal_gov5() {
    let vector = v2();
    let ours = v2_receipts(&vector);
    let theirs = vector["receipts"].as_array().expect("receipts");
    assert_eq!(ours.len(), theirs.len(), "receipt count");
    for (i, (our, their)) in ours.iter().zip(theirs).enumerate() {
        assert_eq!(u64_of(&their["txIndex"]), i as u64);
        assert_eq!(u64::from(our.success), u64_of(&their["status"]), "receipt {i}: status");
        assert_eq!(
            our.cumulative_gas_used,
            u64_of(&their["cumulativeGasUsed"]),
            "receipt {i}: cumulative gas"
        );
        assert_eq!(our.logs, v2_logs(their), "receipt {i}: logs");
        assert_eq!(
            alloy_primitives::hex::encode_prefixed(n42_consensus::gov5_native_receipt_rlp(our)),
            their["encoding"].as_str().expect("encoding"),
            "receipt {i}: encoding"
        );
    }
    // What the block is for: a reverted CREATE, and AM34 item 5's EIP-7708
    // log on the plain transfer, from 0xff..fe with the ERC-20 Transfer
    // topic (from, to) and the value.
    assert!(!ours[1].success);
    let transfer = &ours[2].logs;
    assert_eq!(transfer.len(), 1, "the transfer's receipt carries one log");
    let log = &transfer[0];
    assert_eq!(log.address, evm2::evm::SYSTEM_ADDRESS);
    assert_eq!(log.topics()[0], evm2::constants::EIP7708_TRANSFER_TOPIC);
    let roots = vector["receiptsRoots"].as_array().expect("receiptsRoots");
    assert_eq!(roots.len(), 4);
    for row in roots {
        let picked: Vec<_> = row["receiptIndexes"]
            .as_array()
            .expect("receiptIndexes")
            .iter()
            .map(|i| ours[u64_of(i) as usize].clone())
            .collect();
        assert_eq!(
            n42_consensus::gov5_native_receipts_root(&picked),
            b256(&row["receiptsRoot"]),
            "{}",
            row["name"]
        );
    }
}

/// Without EIP-7708 the transfer's receipt has no log and the block's
/// receipts root is not gov5's: the log is what V2 pins.
#[test]
fn v2_the_transfer_log_is_part_of_the_receipts_root() {
    let vector = v2();
    let mut ours = v2_receipts(&vector);
    let block_root = b256(&vector["receiptsRoots"][3]["receiptsRoot"]);
    assert_eq!(n42_consensus::gov5_native_receipts_root(&ours), block_root);
    ours[2].logs.clear();
    assert_ne!(n42_consensus::gov5_native_receipts_root(&ours), block_root);
}

#[test]
fn v2_withdrawals_roots_equal_gov5() {
    let vector = v2();
    let rows = vector["withdrawalsRoots"].as_array().expect("withdrawalsRoots");
    assert_eq!(rows.len(), 6);
    for row in rows {
        let name = &row["name"];
        let rewards: Vec<n42_consensus::Gov5Reward> = row["rewards"]
            .as_array()
            .expect("rewards")
            .iter()
            .map(|reward| {
                let one = n42_consensus::Gov5Reward {
                    address: address(&reward["address"]),
                    amount: reward["amountWei"]
                        .as_str()
                        .expect("decimal")
                        .parse::<U256>()
                        .expect("wei"),
                };
                assert_eq!(
                    n42_consensus::gov5_native_rewards_root(std::slice::from_ref(&one)),
                    alloy_primitives::keccak256(hex(&reward["encoding"])),
                    "{name}: encoding"
                );
                one
            })
            .collect();
        let expected = b256(&row["withdrawalsRoot"]);
        assert_eq!(n42_consensus::gov5_native_rewards_root(&rewards), expected, "{name}");
        // Through the withdrawals a block carries them (the import path).
        let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("whole gwei");
        assert_eq!(
            n42_consensus::gov5_native_rewards_root(&n42_consensus::gov5_withdrawals_to_rewards(
                &withdrawals
            )),
            expected,
            "{name}: via withdrawals"
        );
    }
}

#[test]
fn v2_committee_evidence_equals_gov5() {
    use n42_consensus::committee_pool::{active_pool, committee, signing_message};
    let vector = v2();
    let cfg = &vector["committeePool"];
    let pool = n42_consensus::SimulatedCommitteePool::new(n42_consensus::CommitteePoolConfig {
        seed: b256(&cfg["seedHex"]),
        pool_size: u64_of(&cfg["poolSize"]) as usize,
        committee_size: u64_of(&cfg["committeeSize"]) as usize,
        ramp_blocks: u64_of(&cfg["rampBlocks"]),
    })
    .expect("pool");
    let config = pool.config().clone();
    // The pool V1's genesis (this node's profile-1 parser) configures.
    let (spec, _) = chain(&serde_json::json!({}));
    assert_eq!(
        n42_consensus::CommitteePoolConfig::from_genesis(&spec.genesis)
            .expect("committeePool")
            .expect("on"),
        config
    );
    let number = |value: &Value| -> u64 {
        value
            .as_u64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            .expect("a number")
    };
    let rows = vector["committeeEvidence"].as_array().expect("committeeEvidence");
    assert_eq!(rows.len(), 10);
    for row in rows {
        let parent = number(&row["parentNumber"]);
        let name = format!("{} (parent {parent})", row["name"].as_str().unwrap_or("?"));
        let hash = b256(&row["parentHash"]);
        let receipts_root = b256(&row["parentReceiptsRoot"]);
        let active = number(&row["activePoolSize"]) as usize;
        assert_eq!(
            active_pool(parent, config.pool_size, config.committee_size, config.ramp_blocks),
            active,
            "{name}: active pool"
        );
        let members: Vec<usize> = row["committee"]
            .as_array()
            .expect("committee")
            .iter()
            .map(|i| number(i) as usize)
            .collect();
        assert_eq!(committee(parent, &hash, active, config.committee_size), members, "{name}: committee");
        assert_eq!(pool.committee_at(parent, &hash), members, "{name}: committee");
        assert_eq!(
            signing_message(parent, &hash).as_slice(),
            hex(&row["signingMessage"]),
            "{name}: signing message"
        );
        let evidence = pool.build_evidence(parent, &hash, &receipts_root).expect("evidence");
        assert_eq!(u64::from(evidence.signer_count), number(&row["signerCount"]), "{name}: signers");
        assert_eq!(evidence.signers_packed, hex(&row["signersPacked"]), "{name}: signer bitmap");
        assert_eq!(
            evidence.aggregate_signature.as_slice(),
            hex(&row["aggregateSignature"]),
            "{name}: aggregate signature"
        );
        let marshalled = evidence.marshal();
        assert_eq!(marshalled.len(), 405, "{name}: evidence length");
        assert_eq!(marshalled, hex(&row["evidence"]), "{name}: evidence bytes");
        let root = b256(&row["parentBeaconRoot"]);
        assert_eq!(evidence.beacon_root(), root, "{name}: parentBeaconRoot");
        assert_eq!(
            pool.parent_beacon_root(parent, &hash, &receipts_root).expect("root"),
            Some(root),
            "{name}: parent_beacon_root"
        );
    }
    // B5: a child of genesis carries the zero root.
    assert_eq!(
        pool.child_beacon_root(0, &B256::repeat_byte(1), &B256::ZERO).expect("root"),
        B256::ZERO
    );
}

// -------------------------------------------------------------------- V10 --
//
// gov5's V10 (EIP-7708 ETH transfer logs, with EIP-8246 SELFDESTRUCT;
// `testdata/profile1/gov5/V10`, a byte-exact copy of gov5 6339fe38
// `internal/testdata/profile1/vectors/V10` and of its standard genesis).
// Eight blocks run in order on one chain, each executed by the node's
// executor as a Profile-1 import (system calls, transactions, A8 rewards as
// withdrawals), each on the post-state of the one before (ours). Per block:
// the receipts root, the QMDB state root, every transaction's status,
// cumulative gas and receipt logs, the logs against `expectedTransferLogs`
// rendered as EIP-7708 Transfer logs, and for cases 7 and 8 the `postState`.

/// SHA-256 of the V10 files as gov5 published them.
const V10_SHA256: [(&str, &str); 3] = [
    ("V10/eip7708_transfer_logs.json", "bb935460b48c74594962fbeaf5aed13cce6e069611db348b3ecfe05c6b8930b5"),
    ("V10/README.md", "f6bb6bdcd2b59cc10217c93e35995f7a850558b28516be0a6da47b78ecc0ef9c"),
    ("V10/standard_genesis.json", "eb23413935174d45d5f7569abffd22c6bc8c57e342d9cccbc4f76dc21ffeed0e"),
];

/// The V10 vector and the chain it runs on (the standard genesis plus the
/// vector's `allocAdditions`, contract code turned from base64 into hex).
fn v10() -> (Value, Arc<ChainSpec>, Profile1Config) {
    use sha2::Digest;
    for (file, sha) in V10_SHA256 {
        let raw = std::fs::read(testdata().join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(
            alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
            sha,
            "{file} is not gov5's byte-exact copy"
        );
    }
    let vector = vector("V10/eip7708_transfer_logs.json");
    assert_eq!(vector["vector"], "V10");
    let genesis = self::vector("V10/standard_genesis.json");
    let (spec, config) = chain_on(genesis, &v5_builder_alloc(&vector));
    (vector, spec, config)
}

/// The EIP-7708 Transfer log of `amount` wei from `from` to `to`.
fn transfer_log(from: Address, to: Address, amount: U256) -> alloy_primitives::Log {
    alloy_primitives::Log::new_unchecked(
        evm2::evm::SYSTEM_ADDRESS,
        vec![evm2::constants::EIP7708_TRANSFER_TOPIC, from.into_word(), to.into_word()],
        B256::from(amount).0.to_vec().into(),
    )
}

fn wei(value: &Value) -> U256 {
    U256::from_str_radix(value.as_str().expect("a decimal string"), 10).expect("wei")
}

/// A transaction's `expectedTransferLogs` as receipt logs.
fn v10_expected_logs(tx: &Value) -> Vec<alloy_primitives::Log> {
    tx["expectedTransferLogs"]
        .as_array()
        .expect("expectedTransferLogs")
        .iter()
        .map(|log| transfer_log(address(&log["from"]), address(&log["to"]), wei(&log["amountWei"])))
        .collect()
}

/// One `postState` entry against `db` (the state after the block); the
/// fields gov5 lists, each a difference when ours is not the same.
fn v10_post_state(case: &str, db: &CacheDB<EmptyDB>, entry: &Value, differences: &mut Vec<String>) {
    let who = address(&entry["address"]);
    let ours = db.cache.accounts.get(&who).cloned().flatten().filter(|info| !info.is_empty());
    let exists = entry["exists"].as_bool().expect("exists");
    let Some(info) = ours else {
        if exists {
            differences.push(format!("{case}: postState {who}: absent here, gov5 exists"));
        }
        return;
    };
    if !exists {
        differences.push(format!(
            "{case}: postState {who}: exists here (balance {} nonce {} code {}), gov5 absent",
            info.balance,
            info.nonce,
            !info.is_empty_code_hash()
        ));
        return;
    }
    if let Some(balance) = entry.get("balanceWei")
        && info.balance != wei(balance)
    {
        differences.push(format!("{case}: postState {who}: balance ours {} gov5 {}", info.balance, wei(balance)));
    }
    if let Some(nonce) = entry.get("nonce")
        && info.nonce != u64_of(nonce)
    {
        differences.push(format!("{case}: postState {who}: nonce ours {} gov5 {}", info.nonce, u64_of(nonce)));
    }
    if let Some(has_code) = entry.get("hasCode") {
        let ours = !info.is_empty_code_hash();
        if ours != has_code.as_bool().expect("hasCode") {
            differences.push(format!("{case}: postState {who}: hasCode ours {ours} gov5 {has_code}"));
        }
    }
    if let Some(code) = entry.get("code") {
        // A block's bundle carries no code for an account whose code did not
        // change, so the code is looked up by hash as the executor does.
        let ours = info
            .code
            .as_ref()
            .or_else(|| db.cache.contracts.get(&info.code_hash))
            .map(|code| code.original_bytes())
            .unwrap_or_default();
        if ours.as_ref() != hex(code).as_slice() {
            differences.push(format!("{case}: postState {who}: code ours {ours} gov5 {code}"));
        }
    }
    if let Some(code_hash) = entry.get("codeHash")
        && info.code_hash != b256(code_hash)
    {
        differences.push(format!("{case}: postState {who}: codeHash ours {} gov5 {code_hash}", info.code_hash));
    }
}

/// Every difference of V10, one line per block or transaction; the
/// per-block outcome is printed as it goes.
fn v10_differences() -> Vec<String> {
    let (vector, spec, config) = v10();
    transfer_log_differences("V10", &vector, &spec, &config)
}

/// Every difference of an EIP-7708 vector in V10's format (V10, V10b), one
/// line per block or transaction, prefixed with the case name; a
/// transaction's `gasUsed` is checked when the vector records it.
fn transfer_log_differences(
    label: &str,
    vector: &Value,
    spec: &Arc<ChainSpec>,
    config: &Profile1Config,
) -> Vec<String> {
    let evm = N42EvmConfig::new(spec.clone());
    let mut differences = Vec::new();

    let mut tree = gov5_qmdb_genesis_tree(&spec.genesis).expect("the genesis tree");
    let genesis_root = B256::from(tree.root());
    if genesis_root != b256(&vector["genesisQmdbStateRoot"]) {
        differences.push(format!(
            "genesis root ours {genesis_root} gov5 {}",
            vector["genesisQmdbStateRoot"]
        ));
    }

    let mut db = genesis_state(spec);
    for case in vector["cases"].as_array().expect("cases") {
        let name = case["case"].as_str().expect("case");
        let txs = case["transactions"].as_array().expect("transactions");
        let decoded = txs
            .iter()
            .map(|tx| decode(&hex(&tx["raw"])).unwrap_or_else(|e| panic!("a {label} transaction decodes: {e}")))
            .collect();
        let block = block_of(config, &case["header"], decoded).expect("an EIP-7708 vector block");
        let env_key =
            n42_execution::restored_slots_env_key(&evm.evm_env(block.header()).expect("env").block);
        let output = match BasicBlockExecutor::new(evm.clone(), db.clone()).execute(&block) {
            Ok(output) => output,
            Err(e) => {
                // Later blocks build on this one: stop here.
                differences.push(format!("{name}: execution refused: {e}"));
                break;
            }
        };
        let restored = restored_slots_for(gov5_restored_slots_key(block.sealed_block(), env_key))
            .map(|restored| restored.as_ref().clone())
            .unwrap_or_default();
        let operations =
            gov5_block_operations(&output.state, &restored, spec, block.header().timestamp);
        let root = B256::from(tree.apply_sorted_ops(operations).expect("the block applies"));
        apply(&mut db, &output.state);
        let receipts = &output.result.receipts;
        let receipts_root = n42_consensus::gov5_native_receipts_root(receipts);
        let mut block_differences = Vec::new();

        if receipts_root != b256(&case["receiptsRoot"]) {
            block_differences.push(format!(
                "{name}: receiptsRoot ours {receipts_root} gov5 {}",
                case["receiptsRoot"]
            ));
        }
        if root != b256(&case["qmdbStateRoot"]) {
            block_differences.push(format!(
                "{name}: qmdbStateRoot ours {root} gov5 {}",
                case["qmdbStateRoot"]
            ));
        }
        if receipts.len() != txs.len() {
            block_differences.push(format!(
                "{name}: {} receipts here, gov5 {}",
                receipts.len(),
                txs.len()
            ));
        }
        let mut previous = 0;
        for (i, (ours, theirs)) in receipts.iter().zip(txs).enumerate() {
            let mut fields = Vec::new();
            let status = u64_of(&theirs["status"]);
            if u64::from(ours.success) != status {
                fields.push(format!("status ours {} gov5 {status}", u64::from(ours.success)));
            }
            let gas_used = ours.cumulative_gas_used - previous;
            previous = ours.cumulative_gas_used;
            if let Some(theirs) = theirs.get("gasUsed")
                && gas_used != u64_of(theirs)
            {
                fields.push(format!("gasUsed ours {gas_used} gov5 {}", u64_of(theirs)));
            }
            let cumulative = u64_of(&theirs["cumulativeGasUsed"]);
            if ours.cumulative_gas_used != cumulative {
                fields.push(format!(
                    "cumulativeGasUsed ours {} gov5 {cumulative}",
                    ours.cumulative_gas_used
                ));
            }
            let their_logs = v2_logs(theirs);
            if ours.logs != their_logs {
                fields.push(format!("logs ours {:?} gov5 {their_logs:?}", ours.logs));
            }
            let expected = v10_expected_logs(theirs);
            if ours.logs != expected {
                fields.push(format!("logs ours {:?} expectedTransferLogs {expected:?}", ours.logs));
            }
            if their_logs != expected {
                fields.push("gov5's own logs differ from its expectedTransferLogs".to_owned());
            }
            if !fields.is_empty() {
                block_differences.push(format!("{name} tx {i}: {}", fields.join("; ")));
            }
        }
        for entry in case["postState"].as_array().into_iter().flatten() {
            v10_post_state(name, &db, entry, &mut block_differences);
        }
        if block_differences.is_empty() {
            println!(
                "{label} {name}: equal ({} txs, receiptsRoot {receipts_root}, qmdbStateRoot {root})",
                txs.len()
            );
        }
        differences.extend(block_differences);
    }
    differences
}

/// The genesis header hash of the standard genesis plus V10's alloc
/// additions equals the parent gov5's block 1 names.
#[test]
fn v10_genesis_hash_equals_gov5() {
    let (vector, spec, _) = v10();
    assert_eq!(spec.genesis_hash(), b256(&vector["cases"][0]["header"]["parentHash"]));
}

/// V10 `eip7708_transfer_logs.json`: eight chained blocks; every receipts
/// root, QMDB state root, status, cumulative gas, receipt log list
/// (equal to gov5's and to the EIP-7708 Transfer logs it expects) and the
/// post-state of cases 7 and 8 equal gov5's.
#[test]
fn v10_eip7708_transfer_logs_equal_gov5() {
    let (vector, _, _) = v10();
    assert_eq!(vector["cases"].as_array().expect("cases").len(), 8);
    let differences = v10_differences();
    assert!(differences.is_empty(), "V10:\n{}", differences.join("\n"));
}

// -------------------------------------------------------------------- V11 --
//
// gov5's V11 (Osaka/Amsterdam execution set; `testdata/profile1/gov5/V11`, a
// byte-exact copy of gov5 d9e57818 `internal/testdata/profile1/vectors/V11`;
// the genesis is V10's `standard_genesis.json`, the same file). Ten blocks run
// in order on one chain as a Profile-1 import. Per block: the receipts root,
// the QMDB state root, the block's own EIP-7685 requests and requestsHash;
// per transaction status, gasUsed, cumulative gas and receipt logs (which
// carry the probes' return data); the machine-checkable `expect` lines; and
// `postStorage` / `postState` where given. `refusals` must be refused by the
// import; `depositLogLayouts` are run through the deposit-request parsing of
// the import (`v11_deposit_log_layouts_*`).

/// SHA-256 of the V11 files as gov5 published them.
const V11_SHA256: [(&str, &str); 2] = [
    ("V11/osaka_amsterdam.json", "7c82f7203ddac03531c6b6957406e83881cfc20d7991ac5e3a1f9a7ef6b4b111"),
    ("V11/README.md", "15e93e2b1ff4d5df15e7f3195876a5ee61afdad9d6e14f7c2a36c96572cfa4ef"),
];

/// The EIP-6110 deposit contract (mainnet address) V11 puts code at.
const V11_DEPOSIT_CONTRACT: Address = alloy_primitives::address!("0x00000000219ab540356cbb839cbe05303d7705fa");

/// The V11 vector and its chain (standard genesis plus `allocAdditions`).
fn v11() -> (Value, Arc<ChainSpec>, Profile1Config) {
    use sha2::Digest;
    for (file, sha) in V11_SHA256 {
        let raw = std::fs::read(testdata().join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(
            alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
            sha,
            "{file} is not gov5's byte-exact copy"
        );
    }
    let vector = vector("V11/osaka_amsterdam.json");
    assert_eq!(vector["vector"], "V11");
    assert_eq!(vector["genesis"], "internal/testdata/profile1/standard_genesis.json");
    // The same file as V10's (SHA-256 asserted by `v10`).
    let _ = v10();
    let genesis = self::vector("V10/standard_genesis.json");
    let (spec, config) = chain_on(genesis, &v5_builder_alloc(&vector));
    (vector, spec, config)
}

/// A V11 header as `header` reads it: no `prevRandao` in V11 (zero), and
/// `slotNumber` must be the block number (AM1).
fn v11_header_fields(fields: &Value) -> Value {
    assert_eq!(fields["slotNumber"], fields["number"], "AM1: slotNumber = number");
    let mut fields = fields.clone();
    fields["prevRandao"] = Value::String(B256::ZERO.to_string());
    fields
}

/// Word `i` of a log's data.
fn word(data: &[u8], i: usize) -> U256 {
    U256::from_be_slice(&data[i * 32..i * 32 + 32])
}

/// The `expect` lines that can be checked from the receipt alone: status,
/// gasUsed, and the prober's (`0x..c101`) success, precompile gas, output
/// and the all-gas-consumed failure. Returns the failed lines; the other
/// lines are covered by the log equality with gov5 and by the fixed
/// expectations in `v11_fixed_expectations`.
fn v11_expect(tx: &Value, receipt: &n42_tx_types::Receipt, gas_used: u64) -> Vec<String> {
    let prober: Address = alloy_primitives::address!("0x000000000000000000000000000000000000c101");
    let probe = receipt.logs.iter().find(|log| log.address == prober).map(|log| log.data.data.clone());
    let mut failed = Vec::new();
    for line in tx["expect"].as_array().expect("expect") {
        let line = line.as_str().expect("an expect line");
        let ok = if let Some(status) = line.strip_prefix("status ") {
            Some(status == if receipt.success { "1" } else { "0" })
        } else if let Some(gas) = line.strip_prefix("gasUsed ") {
            let gas: u64 = gas.split(' ').next().unwrap().parse().expect("gasUsed");
            Some(gas == gas_used)
        } else if let Some(probe) = &probe {
            if let Some(success) = line.strip_prefix("success ") {
                Some(word(probe, 0) == U256::from(success.parse::<u64>().expect("success")))
            } else if let Some(gas) = line.strip_prefix("precompile gas ") {
                Some(word(probe, 1) == U256::from(118 + gas.parse::<u64>().expect("gas")))
            } else if let Some(output) = line.strip_prefix("output ") {
                let size = word(probe, 3).to::<usize>();
                Some(probe.get(128..) == Some(&alloy_primitives::hex::decode(output).expect("output")[..])
                    && size == probe.len() - 128)
            } else if line == "the call consumes all gas forwarded to it" {
                let avail = word(probe, 2) - U256::from(116);
                Some(word(probe, 1) == U256::from(118) + avail - avail / U256::from(64))
            } else {
                None
            }
        } else {
            None
        };
        if ok == Some(false) {
            failed.push(line.to_owned());
        }
    }
    failed
}

/// EIP expectations of V11 written out here from the EIP text (README
/// table), independent of gov5's logs: `(case, tx, log, words)`.
fn v11_fixed_expectations() -> Vec<(&'static str, usize, usize, Vec<u64>)> {
    vec![
        // EIP-7939: CLZ(0) 256, CLZ(1) 255, CLZ(2^255) 0, CLZ(max) 0; PUSH1 + CLZ + POP + GAS = 12.
        ("clz-and-stack-ops", 0, 0, vec![256, 255, 0, 0, 12]),
        // EIP-8038 GAS deltas: price + stack ops.
        (
            "eip8038-access-costs",
            0,
            2,
            vec![
                3000 + 7,                    // BALANCE cold
                100 + 7,                     // BALANCE warm
                3000 + 100 + 7,              // EXTCODESIZE cold
                100 + 100 + 7,               // EXTCODESIZE warm
                2100 + 7,                    // SLOAD cold
                100 + 7,                     // SLOAD warm
                2100 + 10000 + 8,            // SSTORE 5 -> 6 cold
                100 + 8,                     // SSTORE 6 -> 7 warm
                2100 + 10000 + 64 * 1530 + 8, // SSTORE 0 -> 1 new slot (EIP-8037)
                3000 + 19,                   // CALL, no value, cold EOA
                3000 + 11300 - 2300 + 20,    // CALL 1 wei, cold existing EOA
                12000 + 120 * 1530 + 20,     // CALL 1 wei, empty account
            ],
        ),
    ]
}

/// What a V11 run came to: every difference, and the state before each
/// block (ours), for the deposit-layout and refusal runs.
struct V11Run {
    differences: Vec<String>,
    pre_states: Vec<CacheDB<EmptyDB>>,
    last: CacheDB<EmptyDB>,
}

/// Runs V11's blocks on the genesis QMDB tree, alloc storage included (A7).
fn run_v11() -> V11Run {
    let (vector, spec, config) = v11();
    run_v11_format("V11", &vector, &spec, &config)
}

/// Runs the blocks of a vector in V11's format (V11, V12).
fn run_v11_format(
    label: &str,
    vector: &Value,
    spec: &Arc<ChainSpec>,
    config: &Profile1Config,
) -> V11Run {
    let evm = N42EvmConfig::new(spec.clone());
    let mut differences = Vec::new();
    let mut pre_states = Vec::new();

    let mut tree = gov5_qmdb_genesis_tree(&spec.genesis).expect("the genesis tree");
    let genesis_root = B256::from(tree.root());
    if genesis_root != b256(&vector["genesisQmdbStateRoot"]) {
        differences.push(format!("genesis root ours {genesis_root} gov5 {}", vector["genesisQmdbStateRoot"]));
    }
    let fixed = v11_fixed_expectations();

    let mut db = genesis_state(spec);
    for case in vector["blocks"].as_array().expect("blocks") {
        pre_states.push(db.clone());
        let name = case["case"].as_str().expect("case");
        let txs = case["transactions"].as_array().expect("transactions");
        let decoded = txs
            .iter()
            .map(|tx| decode(&hex(&tx["raw"])).expect("a V11 transaction decodes"))
            .collect();
        let block =
            block_of(config, &v11_header_fields(&case["header"]), decoded).expect("a V11 block");
        let env_key =
            n42_execution::restored_slots_env_key(&evm.evm_env(block.header()).expect("env").block);
        let output = match BasicBlockExecutor::new(evm.clone(), db.clone()).execute(&block) {
            Ok(output) => output,
            Err(e) => {
                differences.push(format!("{name}: execution refused: {e}"));
                break;
            }
        };
        let restored = restored_slots_for(gov5_restored_slots_key(block.sealed_block(), env_key))
            .map(|restored| restored.as_ref().clone())
            .unwrap_or_default();
        let operations =
            gov5_block_operations(&output.state, &restored, spec, block.header().timestamp);
        let root = B256::from(tree.apply_sorted_ops(operations).expect("the block applies"));
        apply(&mut db, &output.state);
        let receipts = &output.result.receipts;
        let receipts_root = n42_consensus::gov5_native_receipts_root(receipts);
        let mut block_differences = Vec::new();

        if receipts_root != b256(&case["receiptsRoot"]) {
            block_differences.push(format!("{name}: receiptsRoot ours {receipts_root} gov5 {}", case["receiptsRoot"]));
        }
        if root != b256(&case["qmdbStateRoot"]) {
            block_differences.push(format!("{name}: qmdbStateRoot ours {root} gov5 {}", case["qmdbStateRoot"]));
        }
        let requests = &output.result.requests;
        let ours: Vec<String> =
            requests.iter().map(alloy_primitives::hex::encode_prefixed).collect();
        let theirs: Vec<String> = case["requests"]
            .as_array()
            .expect("requests")
            .iter()
            .map(|r| r.as_str().expect("a request").to_owned())
            .collect();
        if ours != theirs {
            block_differences.push(format!("{name}: requests ours {ours:?} gov5 {theirs:?}"));
        }
        if requests.requests_hash() != b256(&case["requestsHash"]) {
            block_differences.push(format!(
                "{name}: requestsHash ours {} gov5 {}",
                requests.requests_hash(),
                case["requestsHash"]
            ));
        }
        if receipts.len() != txs.len() {
            block_differences.push(format!("{name}: {} receipts here, gov5 {}", receipts.len(), txs.len()));
        }
        let mut previous = 0;
        for (i, (ours, theirs)) in receipts.iter().zip(txs).enumerate() {
            let mut fields = Vec::new();
            let gas_used = ours.cumulative_gas_used - previous;
            previous = ours.cumulative_gas_used;
            let status = u64_of(&theirs["status"]);
            if u64::from(ours.success) != status {
                fields.push(format!("status ours {} gov5 {status}", u64::from(ours.success)));
            }
            if gas_used != u64_of(&theirs["gasUsed"]) {
                fields.push(format!("gasUsed ours {gas_used} gov5 {}", theirs["gasUsed"]));
            }
            let cumulative = u64_of(&theirs["cumulativeGasUsed"]);
            if ours.cumulative_gas_used != cumulative {
                fields.push(format!("cumulativeGasUsed ours {} gov5 {cumulative}", ours.cumulative_gas_used));
            }
            let their_logs = v2_logs(theirs);
            if ours.logs != their_logs {
                fields.push(format!("logs ours {:?} gov5 {their_logs:?}", ours.logs));
            }
            let failed = v11_expect(theirs, ours, gas_used);
            if !failed.is_empty() {
                fields.push(format!("expect lines failed: {failed:?}"));
            }
            for (_, _, log, words) in fixed.iter().filter(|(case, tx, ..)| *case == name && *tx == i) {
                let got: Option<Vec<U256>> = ours.logs.get(*log).map(|log| {
                    (0..log.data.data.len() / 32).map(|w| word(&log.data.data, w)).collect()
                });
                let want: Vec<U256> = words.iter().map(|w| U256::from(*w)).collect();
                if got.as_ref() != Some(&want) {
                    fields.push(format!("log {log} words ours {got:?}, the EIPs {want:?}"));
                }
            }
            if !fields.is_empty() {
                block_differences.push(format!("{name} tx {i}: {}", fields.join("; ")));
            }
        }
        for entry in case["postStorage"].as_array().into_iter().flatten() {
            let who = address(&entry["address"]);
            let slot = U256::from_be_bytes(b256(&entry["slot"]).0);
            let ours = db.cache.storage.get(&who).and_then(|s| s.slots.get(&slot).copied()).unwrap_or_default();
            let theirs = U256::from_be_bytes(b256(&entry["value"]).0);
            if ours != theirs {
                block_differences.push(format!("{name}: postStorage {who}[{slot}] ours {ours} gov5 {theirs}"));
            }
        }
        for entry in case["postState"].as_array().into_iter().flatten() {
            v10_post_state(name, &db, entry, &mut block_differences);
        }
        if block_differences.is_empty() {
            println!(
                "{label} {name}: equal ({} txs, receiptsRoot {receipts_root}, qmdbStateRoot {root}, requestsHash {})",
                txs.len(),
                requests.requests_hash()
            );
        }
        differences.extend(block_differences);
    }
    V11Run { differences, pre_states, last: db }
}

/// The genesis header hash of the standard genesis plus V11's alloc
/// additions equals the parent gov5's block 1 names.
#[test]
fn v11_genesis_hash_equals_gov5() {
    let (vector, spec, _) = v11();
    assert_eq!(spec.genesis_hash(), b256(&vector["blocks"][0]["header"]["parentHash"]));
}

/// V11 `osaka_amsterdam.json`: ten chained blocks; every receipts root,
/// QMDB state root, requests list and requestsHash, status, gasUsed,
/// cumulative gas, receipt log list, checkable `expect` line, post-storage
/// and post-state equal gov5's (and the EIPs').
#[test]
fn v11_osaka_amsterdam_equal_gov5() {
    let (vector, _, _) = v11();
    assert_eq!(vector["blocks"].as_array().expect("blocks").len(), 10);
    let differences = run_v11().differences;
    assert!(differences.is_empty(), "V11:\n{}", differences.join("\n"));
}

/// V11 `refusals`: each alone in block 11 on the chain's state; the import
/// refuses both (gov5: "gas limit reached" and the EIP-8037 cap).
#[test]
fn v11_refusals_are_refused() {
    let (vector, spec, config) = v11();
    let run = run_v11();
    assert!(run.differences.is_empty(), "the chain before the refusals");
    let evm = N42EvmConfig::new(spec.clone());
    let mut fields = v11_header_fields(&vector["blocks"][9]["header"]);
    fields["number"] = 11.into();
    fields["slotNumber"] = 11.into();
    fields["timestamp"] = (u64_of(&fields["timestamp"]) + 1).into();
    for refusal in vector["refusals"].as_array().expect("refusals") {
        let tx = decode(&hex(&refusal["raw"])).expect("a refusal decodes");
        assert_eq!(alloy_consensus::Transaction::gas_limit(&tx), u64_of(&refusal["gas"]));
        let block = block_of(&config, &fields, vec![tx]).expect("block 11");
        let verdict = BasicBlockExecutor::new(evm.clone(), run.last.clone()).execute(&block).map(|_| ());
        println!("V11 refusal {}: ours {verdict:?}; gov5 {}", refusal["case"], refusal["gov5Error"]);
        assert!(verdict.is_err(), "{}: the import accepts it", refusal["case"]);
    }
}

/// n42-26's verdict on one deposit log layout.
#[derive(Debug, PartialEq, Eq)]
enum DepositVerdict {
    /// The import refuses the block.
    Invalid(String),
    /// The block imports, with these EIP-7685 requests.
    Accepted(Vec<alloy_primitives::Bytes>),
}

/// Code that emits `data` as one LOG1 with the DepositEvent topic:
/// CODECOPY(0, 47, len); LOG1(0, len, topic); STOP; then `data`.
fn deposit_emitter(data: &[u8]) -> alloy_primitives::Bytes {
    let len = u16::try_from(data.len()).expect("short").to_be_bytes();
    let mut code = vec![0x61, len[0], len[1], 0x61, 0x00, 47, 0x5f, 0x39, 0x7f];
    code.extend_from_slice(
        &alloy_primitives::hex!("649bbc62d0e31342afea4e5cd82d4049e7e1ee912fc0889aa790803be39038c5"),
    );
    code.extend_from_slice(&[0x61, len[0], len[1], 0x5f, 0xa1, 0x00]);
    assert_eq!(code.len(), 47);
    code.extend_from_slice(data);
    code.into()
}

/// Block 8 (`deposit-request`, whose transaction calls the deposit
/// contract) on its own pre-state, with the deposit contract's code
/// replaced by one emitting `data`: what the import makes of the log.
fn deposit_verdict(run: &V11Run, vector: &Value, spec: &Arc<ChainSpec>, config: &Profile1Config, data: &[u8]) -> DepositVerdict {
    let case = &vector["blocks"][7];
    assert_eq!(case["case"], "deposit-request");
    let mut db = run.pre_states[7].clone();
    let mut info = db
        .cache
        .accounts
        .get(&V11_DEPOSIT_CONTRACT)
        .cloned()
        .flatten()
        .expect("the deposit contract");
    let code = deposit_emitter(data);
    info.code_hash = alloy_primitives::keccak256(&code);
    info.code = Some(Bytecode::new_raw(code));
    db.insert_account_info(&V11_DEPOSIT_CONTRACT, info);
    let txs = case["transactions"]
        .as_array()
        .expect("transactions")
        .iter()
        .map(|tx| decode(&hex(&tx["raw"])).expect("decodes"))
        .collect();
    let block = block_of(config, &v11_header_fields(&case["header"]), txs).expect("block 8");
    match BasicBlockExecutor::new(N42EvmConfig::new(spec.clone()), db).execute(&block) {
        Ok(output) => {
            let logs = &output.result.receipts[0].logs;
            assert!(
                logs.iter().any(|log| log.address == V11_DEPOSIT_CONTRACT && log.data.data[..] == data[..]),
                "the emitter logs the layout"
            );
            DepositVerdict::Accepted(output.result.requests.iter().cloned().collect())
        }
        Err(e) => DepositVerdict::Invalid(e.to_string()),
    }
}

/// V11 `depositLogLayouts` through this node's import (evm2's EIP-6110
/// parsing, `block_requests_from_receipts`): the mainnet layout yields the
/// one deposit request of block 8; a wrong pubkey offset, 608 bytes and 575
/// bytes make the block invalid. That is the EIP-6110 verdict in every row,
/// and gov5's (`matchesEip`, gov5 0618058c and later).
#[test]
fn v11_deposit_log_layouts_follow_eip6110() {
    let (vector, spec, config) = v11();
    let run = run_v11();
    assert!(run.differences.is_empty(), "the chain before block 8");
    let block8_requests: Vec<alloy_primitives::Bytes> =
        vector["blocks"][7]["requests"].as_array().unwrap().iter().map(|r| hex(r).into()).collect();
    let expected_errors = [
        None,
        Some("invalid offset for deposit field 0"),
        Some("invalid deposit event data length"),
        Some("invalid deposit event data length"),
    ];
    let layouts = vector["depositLogLayouts"].as_array().expect("depositLogLayouts");
    assert_eq!(layouts.len(), expected_errors.len());
    for (layout, expected) in layouts.iter().zip(expected_errors) {
        let verdict = deposit_verdict(&run, &vector, &spec, &config, &hex(&layout["data"]));
        let valid = matches!(verdict, DepositVerdict::Accepted(_));
        println!(
            "V11 deposit layout {}: n42-26 {verdict:?}; EIP-6110 valid {}; gov5 {}",
            layout["case"], layout["eip6110Valid"], layout["gov5Result"]
        );
        match expected {
            None => assert_eq!(verdict, DepositVerdict::Accepted(block8_requests.clone()), "{}", layout["case"]),
            Some(message) => match &verdict {
                DepositVerdict::Invalid(e) => assert!(e.contains(message), "{}: {e}", layout["case"]),
                DepositVerdict::Accepted(_) => panic!("{}: accepted", layout["case"]),
            },
        }
        assert_eq!(valid, layout["eip6110Valid"].as_bool().unwrap(), "{}: n42-26 vs EIP-6110", layout["case"]);
        assert_eq!(layout["matchesEip"], true, "{}: gov5 vs EIP-6110", layout["case"]);
        let gov5_accepts = layout["gov5Result"].as_str().expect("gov5Result") == "accepted";
        assert_eq!(valid, gov5_accepts, "{}: n42-26 vs gov5", layout["case"]);
    }
}

// ------------------------------------------------------------------- V10b --
//
// gov5's V10b (EIP-7708 edge cases; `testdata/profile1/gov5/V10b`, a
// byte-exact copy of gov5 d68fbd0d `internal/testdata/profile1/vectors/V10b`).
// Same chain setup and runner as V10 (the standard genesis is V10's
// `standard_genesis.json`, SHA-256 asserted by `v10`): five blocks in order on
// one chain; per block the receipts root and QMDB state root, per
// transaction status, gas used, cumulative gas and receipt logs (equal to
// gov5's and to `expectedTransferLogs`), and every case's `postState`.

/// SHA-256 of the V10b files as gov5 published them.
const V10B_SHA256: [(&str, &str); 2] = [
    ("V10b/eip7708_edge_cases.json", "5dd0cfacfc7b1f3640b7534ec7d1a977c077dca4f6b5d751bd14ba1c1011f87f"),
    ("V10b/README.md", "6f5fef71f4bcdf62878fbf05e58ba66088e5790c1e186f8a5ea335c41d517a37"),
];

/// The V10b vector and the chain it runs on (V10's standard genesis plus the
/// vector's `allocAdditions`).
fn v10b() -> (Value, Arc<ChainSpec>, Profile1Config) {
    use sha2::Digest;
    for (file, sha) in V10B_SHA256 {
        let raw = std::fs::read(testdata().join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(
            alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
            sha,
            "{file} is not gov5's byte-exact copy"
        );
    }
    let vector = vector("V10b/eip7708_edge_cases.json");
    assert_eq!(vector["vector"], "V10b");
    assert_eq!(vector["genesis"], "internal/testdata/profile1/standard_genesis.json");
    // The same file as V10's (SHA-256 asserted by `v10`).
    let _ = v10();
    let genesis = self::vector("V10/standard_genesis.json");
    let (spec, config) = chain_on(genesis, &v5_builder_alloc(&vector));
    (vector, spec, config)
}

/// The genesis header hash of the standard genesis plus V10b's alloc
/// additions equals the parent gov5's block 1 names.
#[test]
fn v10b_genesis_hash_equals_gov5() {
    let (vector, spec, _) = v10b();
    assert_eq!(spec.genesis_hash(), b256(&vector["cases"][0]["header"]["parentHash"]));
}

/// V10b `eip7708_edge_cases.json`: five chained blocks; every receipts root,
/// QMDB state root, status, gas used, cumulative gas, receipt log list (equal
/// to gov5's and to the EIP-7708 Transfer logs it expects) and every case's
/// post-state (existence, balance, nonce, code and code hash) equal gov5's.
#[test]
fn v10b_eip7708_edge_cases_equal_gov5() {
    let (vector, spec, config) = v10b();
    assert_eq!(vector["cases"].as_array().expect("cases").len(), 5);
    let differences = transfer_log_differences("V10b", &vector, &spec, &config);
    assert!(differences.is_empty(), "V10b:\n{}", differences.join("\n"));
}

/// Review probe (task 14, 26-only, no cross-client reference). The branch
/// test above adds the touched recipient to the genesis as an empty account
/// and expects a live `[0]` leaf. Probes: (1) a Profile-1 genesis refuses an
/// empty account with storage (A7); (2) for an empty account without storage
/// the genesis tree holds no leaf, and this prints what 26 then writes for it
/// when the zero-value transfer touches it, and whether 26's root for that
/// block still equals gov5's root for the never-existing recipient.
#[test]
fn review_probe_a_touched_genesis_empty_account() {
    use alloy_consensus::Transaction;
    let vector = vector("V3/main.json");
    let touch = vector["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["case"] == "empty-account-touch")
        .expect("the empty-account-touch block")
        .clone();
    let tx = decode(&hex(&touch["transactions"][0])).expect("the touch transaction");
    let target = tx.to().expect("a call");

    // (1) With storage: refused by the Profile-1 genesis rules.
    let mut with_storage = vector.clone();
    with_storage["allocAdditions"][target.to_string()] = serde_json::json!({
        "balance": "0x0",
        "storage": { B256::with_last_byte(5).to_string(): B256::with_last_byte(6).to_string() }
    });
    let refused = std::panic::catch_unwind(|| chain(&with_storage["allocAdditions"])).is_err();
    println!("probe: Profile-1 genesis with an empty account holding storage refused: {refused}");
    assert!(refused);

    // (2) Without storage.
    let mut plain = vector.clone();
    plain["allocAdditions"][target.to_string()] = serde_json::json!({ "balance": "0x0" });
    let (spec, _) = chain(&plain["allocAdditions"]);
    let tree = gov5_qmdb_genesis_tree(&spec.genesis).expect("the genesis tree");
    let key = B256::from(n42_twig_core::qmdb_compat::gov5_account_key(&target.0.0));
    println!(
        "probe: genesis leaf for the empty account: {:?}",
        tree.get(&key.0)
    );
    let (_, _, blocks) = run_v3_on(&plain, &[]);
    let block = blocks
        .iter()
        .find(|block| block.case == "empty-account-touch")
        .unwrap();
    let ours: Vec<_> = block.ours.iter().filter(|op| op.0 == key).collect();
    println!(
        "probe: 26 ops for the account: {ours:?}; ops other than it equal gov5's: {}; \
         block root equals gov5's (never-existing recipient): {}",
        block
            .ours
            .iter()
            .filter(|op| op.0 != key)
            .cloned()
            .collect::<Vec<_>>()
            == block.theirs,
        block.our_root == block.their_root
    );
}

// -------------------------------------------------------------------- V12 --
//
// gov5's V12 (AM51: `amsterdamTime` later than genesis) and its signed chain
// over that time (`testdata/profile1/gov5/V12`, byte-exact copies of gov5
// 7953657f). `osaka_time.json` runs blocks before `osakaTime`, which this
// node refuses, so it is not copied.

fn v12(file: &str, sha: &str) -> Value {
    use sha2::Digest;
    let raw =
        std::fs::read(testdata().join("V12").join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
        sha,
        "{file}"
    );
    serde_json::from_slice(&raw).expect("json")
}

/// The stateless gas rules of the vote check on `tx` in a block of `header`.
fn vote_gas_rules(spec: &ChainSpec, header: &Header, txs: &[N42TxEnvelope]) -> Result<(), String> {
    use n42_consensus_service::deferred_check::{PlanHeader, deferred_tx_plan, plan_tx};
    let txs: Vec<_> = txs
        .iter()
        .map(|tx| Ok(plan_tx(tx, tx.try_recover().map_err(|e| e.to_string()))))
        .collect();
    let header = PlanHeader {
        number: header.number,
        gas_limit: header.gas_limit,
        base_fee: header.base_fee_per_gas,
        chain_id: spec.chain.id(),
        pq_limit: 0,
        amsterdam: header.timestamp >= spec.genesis.config.amsterdam_time.expect("amsterdamTime"),
    };
    deferred_tx_plan(header, &txs)
        .map(|_| ())
        .map_err(|refusal| refusal.to_string())
}

#[test]
fn v12_amsterdam_time_equals_gov5() {
    let vector = v12(
        "amsterdam_time.json",
        "9f9741d799f62bc2868e368ecbf2ff1f408509009fc2ba848c6376d8adaa3c17",
    );
    let _ = v10();
    let mut genesis = self::vector("V10/standard_genesis.json");
    for (key, value) in vector["configChanges"].as_object().expect("configChanges") {
        genesis["config"][key] = value.clone();
    }
    let (spec, config) = chain_on(genesis, &v5_builder_alloc(&vector));
    let blocks = vector["blocks"].as_array().expect("blocks");
    assert_eq!(blocks.len(), 4);
    assert_eq!(
        spec.genesis_hash(),
        b256(&blocks[0]["header"]["parentHash"])
    );
    let run = run_v11_format("V12", &vector, &spec, &config);
    assert!(run.differences.is_empty(), "{}", run.differences.join("\n"));

    let evm = N42EvmConfig::new(spec.clone());
    for block in blocks {
        let txs: Vec<_> = block["transactions"]
            .as_array()
            .expect("transactions")
            .iter()
            .map(|tx| decode(&hex(&tx["raw"])).expect("decodes"))
            .collect();
        assert_eq!(
            vote_gas_rules(&spec, &header(&v11_header_fields(&block["header"])), &txs),
            Ok(())
        );
    }
    let refusals = vector["refusals"].as_array().expect("refusals");
    assert_eq!(refusals.len(), 12);
    for refusal in refusals {
        let number = u64_of(&refusal["block"]) as usize;
        let what = format!("{} in block {number}", refusal["case"]);
        let fields = v11_header_fields(&blocks[number - 1]["header"]);
        assert_eq!(fields["timestamp"], refusal["timestamp"]);
        let tx = decode(&hex(&refusal["raw"])).expect("a refusal decodes");
        let vote = vote_gas_rules(&spec, &header(&fields), std::slice::from_ref(&tx));
        let state = run.pre_states.get(number).unwrap_or(&run.last).clone();
        let block = block_of(&config, &fields, vec![tx]).expect("a block");
        let import = BasicBlockExecutor::new(evm.clone(), state)
            .execute(&block)
            .map(|_| ());
        println!(
            "V12 refusal {what}: vote {vote:?}; import {import:?}; gov5 {}",
            refusal["gov5Error"]
        );
        assert!(vote.is_err(), "{what}: the vote check takes it");
        assert!(import.is_err(), "{what}: the import takes it");
    }
}

/// The signed chain over `amsterdamTime`: every block through the wire
/// decoder, the header gate (seal, leader, CommitQC, grid), the vote check's
/// gas rules and the execution; its fields are gov5's and the ones its child
/// carries.
#[test]
fn v12_signed_chain_over_amsterdam_time_equals_gov5() {
    let vector = v12(
        "fork_chain_t.json",
        "479e6355f6cd9294d4ad4a87fee01873a5530d0047ee06aefe9594d488159dc8",
    );
    let (spec, config, genesis_header) =
        profile1_chain_spec(&vector["genesis"]).expect("the genesis");
    assert_eq!(genesis_header.hash(), b256(&vector["genesisHash"]));
    let mut gate =
        n42_consensus_service::profile1_header::Profile1ImportGate::new(&config, genesis_header)
            .expect("the gate");
    let spec = Arc::new(spec);
    let evm = N42EvmConfig::new(spec.clone());
    let mut tree = gov5_qmdb_genesis_tree(&spec.genesis).expect("the genesis tree");
    let mut db = genesis_state(&spec);
    let mut parent: Option<n42_consensus::ExecutedFields> = None;
    let blocks = vector["blocks"].as_array().expect("blocks");
    assert_eq!(blocks.len(), 12);
    for row in blocks {
        let number = u64_of(&row["number"]);
        let block =
            n42_network::decode_profile1_block_rlp(&hex(&row["rlp"])).expect("the wire block");
        assert_eq!(block.block_hash, b256(&row["hash"]), "block {number}: hash");
        assert_eq!(
            (block.header.number, block.header.timestamp),
            (number, u64_of(&row["timestamp"]))
        );
        let header = n42_chainspec::profile1::Profile1Header {
            header: block.header.clone(),
            mobile_registry_root: block.mobile_registry_root.expect("Profile 1"),
        };
        assert_eq!(
            gate.admit(header).expect("the header gate"),
            block.block_hash
        );
        if let Some(parent) = &parent {
            assert_eq!(
                &n42_consensus::ExecutedFields::carried_by(&block.header),
                parent,
                "block {number}: carried"
            );
        }
        assert_eq!(
            vote_gas_rules(&spec, &block.header, &block.transactions),
            Ok(()),
            "block {number}"
        );

        let timestamp = block.header.timestamp;
        let senders = block
            .transactions
            .iter()
            .map(|tx| tx.try_recover().expect("a sender"))
            .collect();
        let withdrawals =
            n42_consensus::gov5_rewards_to_withdrawals(&block.rewards).expect("rewards");
        let body = BlockBody {
            transactions: block.transactions,
            ommers: Vec::new(),
            withdrawals: Some(withdrawals.into()),
        };
        let recovered = RecoveredBlock::new_unhashed(
            Block {
                header: block.header,
                body,
            },
            senders,
        );
        let env_key = n42_execution::restored_slots_env_key(
            &evm.evm_env(recovered.header()).expect("env").block,
        );
        let output = BasicBlockExecutor::new(evm.clone(), db.clone())
            .execute(&recovered)
            .unwrap_or_else(|e| panic!("block {number}: {e}"));
        let restored =
            restored_slots_for(gov5_restored_slots_key(recovered.sealed_block(), env_key))
                .map(|restored| restored.as_ref().clone())
                .unwrap_or_default();
        let operations = gov5_block_operations(&output.state, &restored, &spec, timestamp);
        apply(&mut db, &output.state);
        let receipts = &output.result.receipts;
        let rows = row["transactions"].as_array().expect("transactions");
        assert_eq!(receipts.len(), rows.len(), "block {number}");
        let mut previous = 0;
        for (receipt, row) in receipts.iter().zip(rows) {
            let ours = (
                u64::from(receipt.success),
                receipt.cumulative_gas_used - previous,
                receipt.logs.len() as u64,
            );
            previous = receipt.cumulative_gas_used;
            let theirs = (
                u64_of(&row["status"]),
                u64_of(&row["gasUsed"]),
                u64_of(&row["logs"]),
            );
            assert_eq!(ours, theirs, "block {number}: {}", row["name"]);
        }
        let fields = n42_consensus::ExecutedFields {
            state_root: B256::from(
                tree.apply_sorted_ops(operations)
                    .expect("the block applies"),
            ),
            receipts_root: n42_consensus::gov5_native_receipts_root(receipts),
            logs_bloom: alloy_primitives::logs_bloom(
                receipts.iter().flat_map(|receipt| &receipt.logs),
            ),
            gas_used: output.result.gas_used,
            requests_hash: output.result.requests.requests_hash(),
        };
        assert_eq!(
            fields.state_root,
            b256(&row["stateRootAfter"]),
            "block {number}: stateRootAfter"
        );
        assert_eq!(
            fields.receipts_root,
            b256(&row["receiptsRoot"]),
            "block {number}: receiptsRoot"
        );
        assert_eq!(
            fields.gas_used,
            u64_of(&row["gasUsed"]),
            "block {number}: gasUsed"
        );
        parent = Some(fields);
    }
}

/// `osakaTime` later than genesis: the genesis is taken, a block before that
/// time is refused, one at it isn't for its time.
#[test]
fn v12_a_chain_with_a_later_osaka_time() {
    use reth_consensus::HeaderValidator;
    let vector = v12(
        "fork_chain_s.json",
        "107e427465ea6251f9a2ac0a3f1df190bc0b1aad13b68c3ac8122be8230cf73f",
    );
    let (spec, _, genesis_header) = profile1_chain_spec(&vector["genesis"]).expect("the genesis");
    assert_eq!(genesis_header.hash(), b256(&vector["genesisHash"]));
    let consensus = n42_consensus::N42Consensus::new(Arc::new(spec))
        .with_header_profile(n42_consensus::N42HeaderProfile::Gov5H2);
    for (row, before) in vector["blocks"]
        .as_array()
        .expect("blocks")
        .iter()
        .zip([true, true, true, false])
    {
        let block =
            n42_network::decode_profile1_block_rlp(&hex(&row["rlp"])).expect("the wire block");
        assert_eq!(block.block_hash, b256(&row["hash"]));
        let header = reth_primitives_traits::SealedHeader::new(block.header, block.block_hash);
        let verdict = consensus
            .validate_header(&header)
            .map_err(|e| e.to_string());
        assert_eq!(verdict.is_err(), before, "{verdict:?}");
        if let Err(error) = verdict {
            assert!(error.contains("is before config.osakaTime"), "{error}");
        }
    }
}
