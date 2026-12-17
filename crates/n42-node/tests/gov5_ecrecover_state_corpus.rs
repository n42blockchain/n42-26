//! Cross-client check: gov5's ecrecover-state corpus (gov5 main aa17556c9,
//! `testdata/corpus/ecrecover-state/`) through this node's own Profile-1
//! executor and QMDB state root.
//!
//! The corpus is not committed here; point `N42_GOV5_ECRECOVER_CORPUS` at a
//! directory holding `vectors.json` and `block-fixture.json`. The test checks
//! their SHA-256 against the values gov5 announced and is skipped (passes
//! with a note) when the variable is unset.
//!
//! - `vectors.json`: each cell calls 0x01 directly (evm2's system-call entry,
//!   gas exactly 3000): the output and the gas spent.
//! - `block-fixture.json`: the genesis (hash and QMDB root), then block 1
//!   executed as a Profile-1 import does (pre-execution system calls, the
//!   transactions, the A8 rewards as withdrawals, block end): per receipt
//!   status and gas, block gas used, the native receipts root, the QMDB state
//!   root, and the storage of the named accounts.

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
use reth_chainspec::EthChainSpec;
use reth_evm::{
    ConfigureEvm,
    execute::{BasicBlockExecutor, Executor},
};
use reth_primitives_traits::{RecoveredBlock, SignedTransaction};
use serde_json::Value;
use sha2::Digest;
use std::{path::PathBuf, sync::Arc};

const VECTORS_SHA256: &str = "33e245b9c131c6e99ce59624be10fa10049e01db0bdc36162ccd022b9cf343af";
const BLOCK_SHA256: &str = "b558882d5ec2b725df4bd24f2f44b71f54ae178b2e9eb65f0405535d3678162a";

fn corpus(name: &str, sha256: &str) -> Option<Value> {
    let dir = std::env::var_os("N42_GOV5_ECRECOVER_CORPUS")?;
    let raw = std::fs::read(PathBuf::from(dir).join(name)).expect("corpus file");
    assert_eq!(hex::encode(sha2::Sha256::digest(&raw)), sha256, "{name} as gov5 shipped it");
    Some(serde_json::from_slice(&raw).expect("json"))
}

fn hash(value: &Value) -> B256 {
    value.as_str().expect("hex").parse().expect("32 bytes")
}

fn genesis_state(spec: &reth_chainspec::ChainSpec) -> CacheDB<EmptyDB> {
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
    state
}

struct Report(Vec<String>);

impl Report {
    fn check(&mut self, name: impl std::fmt::Display, want: impl std::fmt::Display, got: impl std::fmt::Display) {
        let (want, got) = (want.to_string(), got.to_string());
        let verdict = if want == got { "PASS" } else { "FAIL" };
        self.0.push(format!("{verdict} {name}: expected {want}, got {got}"));
    }

    fn finish(self) {
        for line in &self.0 {
            println!("{line}");
        }
        let failed = self.0.iter().filter(|l| l.starts_with("FAIL")).count();
        println!("{} checks, {failed} failed", self.0.len());
        assert_eq!(failed, 0, "differences from gov5's corpus");
    }
}

#[test]
fn gov5_ecrecover_state_corpus() {
    let (Some(vectors), Some(fixture)) = (
        corpus("vectors.json", VECTORS_SHA256),
        corpus("block-fixture.json", BLOCK_SHA256),
    ) else {
        println!("N42_GOV5_ECRECOVER_CORPUS unset: corpus not run");
        return;
    };
    assert_eq!(vectors["schema"], "n42-ecrecover-state-2");
    assert_eq!(fixture["schema"], "n42-ecrecover-block-1");
    let mut report = Report(Vec::new());

    let (spec, config, genesis_header) =
        profile1_chain_spec(&fixture["genesis"]).expect("a Profile-1 genesis");
    let spec = Arc::new(spec);
    report.check("genesis hash", hash(&fixture["genesisHash"]), genesis_header.hash());
    assert_eq!(spec.genesis_hash(), genesis_header.hash());
    let mut tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis).expect("tree");
    report.check(
        "genesis QMDB root",
        hash(&fixture["genesisStateRoot"]),
        B256::from(tree.root()),
    );

    let evm_config = N42EvmConfig::new(spec.clone());
    let want = &fixture["header"];
    let coinbase: Address = want["coinbase"].as_str().unwrap().parse().unwrap();
    let rewards = [coinbase, config.dev_faucet_address]
        .map(|address| n42_consensus::Gov5Reward { address, amount: config.dev_block_reward })
        .to_vec();
    let withdrawals = n42_consensus::gov5_rewards_to_withdrawals(&rewards).expect("rewards");
    let transactions: Vec<N42TxEnvelope> = fixture["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tx| {
            let raw = hex::decode(tx["raw"].as_str().unwrap()).unwrap();
            let mut buf = raw.as_slice();
            let decoded = N42TxEnvelope::decode_2718(&mut buf).expect("decodes");
            assert!(buf.is_empty());
            assert_eq!(*decoded.hash(), hash(&tx["hash"]), "{}", tx["name"]);
            decoded
        })
        .collect();
    let senders = transactions.iter().map(|tx| tx.try_recover().unwrap()).collect();
    let header = Header {
        parent_hash: hash(&want["parentHash"]),
        beneficiary: coinbase,
        number: want["number"].as_u64().unwrap(),
        timestamp: want["timestamp"].as_u64().unwrap(),
        gas_limit: want["gasLimit"].as_u64().unwrap(),
        base_fee_per_gas: Some(want["baseFeePerGas"].as_u64().unwrap()),
        parent_beacon_block_root: Some(hash(&want["parentBeaconBlockRoot"])),
        mix_hash: hash(&want["prevRandao"]),
        transactions_root: proofs::calculate_transaction_root(&transactions),
        withdrawals_root: Some(proofs::calculate_withdrawals_root(&withdrawals)),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        requests_hash: Some(PROFILE1_REQUESTS_HASH),
        ..Default::default()
    };
    report.check("block parent = genesis", genesis_header.hash(), header.parent_hash);

    // (1) Direct 0x01 calls.
    let env = evm_config.evm_env(&header).expect("env");
    let mut evm = evm_config.evm_with_env(genesis_state(&spec), env);
    let precompile: Address = vectors["precompile"].as_str().unwrap().parse().unwrap();
    for cell in vectors["cells"].as_array().unwrap() {
        let gas = cell["gas"].as_u64().unwrap();
        let input = Bytes::from(hex::decode(cell["input"].as_str().unwrap()).unwrap());
        let tx = evm2::evm::SystemTx::new(precompile, input)
            .with_caller(Address::repeat_byte(0x77))
            .with_gas_limit(gas);
        let executed = evm.system_call(tx).expect("a direct call executes");
        let result = executed.result();
        let id = cell["id"].as_str().unwrap();
        report.check(format!("cell {id} output"), cell["output"].as_str().unwrap(), hex::encode(&result.output));
        report.check(format!("cell {id} gas"), gas, result.total_gas_spent - result.state_gas_spent);
    }

    // (2) Block 1 as a Profile-1 import executes it.
    let block = RecoveredBlock::new_unhashed(
        Block {
            header,
            body: BlockBody {
                transactions,
                ommers: Vec::new(),
                withdrawals: Some(Withdrawals::new(withdrawals)),
            },
        },
        senders,
    );
    let output = BasicBlockExecutor::new(evm_config.clone(), genesis_state(&spec))
        .execute(&block)
        .expect("block 1 executes");
    let mut previous = 0;
    for (receipt, want) in output.result.receipts.iter().zip(fixture["expectedReceipts"].as_array().unwrap()) {
        let name = want["name"].as_str().unwrap();
        report.check(format!("{name} status"), want["status"].as_u64().unwrap(), u64::from(receipt.success));
        report.check(format!("{name} gasUsed"), want["gasUsed"].as_u64().unwrap(), receipt.cumulative_gas_used - previous);
        report.check(format!("{name} cumulativeGasUsed"), want["cumulativeGasUsed"].as_u64().unwrap(), receipt.cumulative_gas_used);
        report.check(format!("{name} logs"), want["logs"].as_u64().unwrap(), receipt.logs.len());
        previous = receipt.cumulative_gas_used;
    }
    report.check("receipt count", fixture["expectedReceipts"].as_array().unwrap().len(), output.result.receipts.len());
    report.check("block gasUsed", fixture["expectedBlockGasUsed"].as_u64().unwrap(), output.result.gas_used);
    report.check(
        "receiptsRoot",
        hash(&fixture["expectedReceiptsRoot"]),
        n42_network::gov5_native_receipts_root(&output.result.receipts),
    );
    let operations =
        n42_node::qmdb_state::gov5_block_operations(&output.state, &[], &*spec, block.header().timestamp);
    let root = B256::from(tree.apply_sorted_ops(operations).expect("ops apply"));
    report.check("stateRoot (QMDB)", hash(&fixture["expectedStateRoot"]), root);
    for (who, slots) in fixture["expectedStorage"].as_object().unwrap() {
        let who: Address = who.parse().unwrap();
        let account = output.state.state.get(&who);
        let changed: usize = account.map_or(0, |a| a.storage.values().filter(|s| s.present_value != s.original_value()).count());
        report.check(format!("{who} storage slots written"), slots.as_object().unwrap().len(), changed);
        for (slot, value) in slots.as_object().unwrap() {
            let slot = U256::from_be_bytes(hash(&Value::String(slot.clone())).0);
            let got = account
                .and_then(|a| a.storage.get(&slot))
                .map(|s| s.present_value)
                .unwrap_or_default();
            report.check(
                format!("{who} slot {slot:#x}"),
                U256::from_be_bytes(hash(value).0),
                got,
            );
        }
    }
    report.finish();
}
