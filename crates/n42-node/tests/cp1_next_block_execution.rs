//! The execution fields of gov5's CP1 next-block vectors v2 and v3
//! (`bin/n42-node/testdata`; the bundle itself is checked there): block P+1
//! executed on the bundle's state at P by this node's Profile-1 executor.
//!
//! - `parent_post_state_root`: the root recomputed from `qmdb.bin`, the root
//!   `state.jsonl` names and the one header P+1 carries;
//! - `expected_p1_execution`: the QMDB root over `qmdb.bin`, the receipts
//!   root, the logs bloom, the gas used and the requests hash of P+1;
//! - `block_p2_rlp`: block P+2 is on P+1 and carries those five.

use alloy_consensus::BlockBody;
use alloy_genesis::GenesisAccount;
use alloy_primitives::{Address, B256, U256, hex, keccak256, logs_bloom};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_consensus::ExecutedFields;
use n42_execution::N42EvmConfig;
use n42_twig_core::qmdb_leaf_tree::QmdbLeafTree;
use n42_tx_types::Block;
use reth_evm::execute::{BasicBlockExecutor, Executor};
use reth_primitives_traits::{RecoveredBlock, SignedTransaction};
use serde_json::Value;
use sha2::Digest;
use std::sync::Arc;

fn hash(value: &Value) -> B256 {
    value.as_str().expect("hex").parse().expect("32 bytes")
}

fn bytes(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().expect("hex")).expect("hex")
}

/// `state.jsonl`: the root of its first line, and the accounts.
fn state(raw: &[u8]) -> (B256, CacheDB<EmptyDB>) {
    let mut lines = raw
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice::<Value>(line).expect("a JSON line"));
    let root = hash(&lines.next().expect("the root line")["root"]);
    let mut state = CacheDB::new(EmptyDB::default());
    for mut line in lines {
        let who = line.as_object_mut().unwrap().remove("address").unwrap();
        let who: Address = who.as_str().unwrap().parse().unwrap();
        let account: GenesisAccount = serde_json::from_value(line).expect("an account");
        let mut info = AccountInfo {
            balance: account.balance,
            nonce: account.nonce.unwrap_or_default(),
            ..Default::default()
        };
        if let Some(code) = &account.code {
            info.code_hash = keccak256(code);
            info.code = Some(Bytecode::new_raw(code.clone()));
        }
        state.insert_account_info(&who, info);
        for (slot, value) in account.storage.iter().flatten() {
            state.insert_account_storage(
                &who,
                &U256::from_be_bytes(slot.0),
                &U256::from_be_bytes(value.0),
            );
        }
    }
    (root, state)
}

#[test]
fn cp1_next_block_executes_to_the_vectors_fields() {
    for (file, sha256) in [
        (
            "cp1_next_block_vector_v2.json",
            "86692c45ef570fc781303d2f0063f2f7f2a8eb91f88deae96864ff28a61d33df",
        ),
        (
            "cp1_next_block_vector_v3.json",
            "d39d234f468d3dabba6ae52012940079c702b8bf1650195f8d45917eae0c5015",
        ),
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../bin/n42-node/testdata")
            .join(file);
        let raw = std::fs::read(path).expect(file);
        assert_eq!(hex::encode(sha2::Sha256::digest(&raw)), sha256, "{file}");
        let vector: Value = serde_json::from_slice(&raw).expect("json");
        let bundle = &vector["bundle_files_hex"];

        let (spec, _, genesis_header) =
            n42_chainspec::profile1::profile1_chain_spec(&vector["genesis"]).expect("the genesis");
        assert_eq!(genesis_header.hash(), hash(&vector["genesis_hash"]));
        let spec = Arc::new(spec);
        let block = n42_network::decode_profile1_block_rlp(&bytes(&vector["next_block_file_hex"]))
            .expect("block P+1");
        assert_eq!(block.block_hash, hash(&vector["block_hash"]), "{file}");

        // The state at P.
        let parent_root = hash(&vector["parent_post_state_root"]);
        let (mut tree, header, _) =
            QmdbLeafTree::read_fmt03(bytes(&bundle["qmdb.bin"]).as_slice()).expect("qmdb.bin");
        assert_eq!(B256::from(header.block_hash), block.header.parent_hash);
        assert_eq!(B256::from(tree.root()), parent_root, "{file}: qmdb.bin");
        let (dump_root, state) = state(&bytes(&bundle["state.jsonl"]));
        assert_eq!(dump_root, parent_root, "{file}: state.jsonl");
        assert_eq!(block.header.state_root, parent_root, "{file}: header P+1");

        // Block P+1 as an import executes it.
        let timestamp = block.header.timestamp;
        let senders = block
            .transactions
            .iter()
            .map(|tx| tx.try_recover().expect("a sender"))
            .collect();
        let withdrawals =
            n42_consensus::gov5_rewards_to_withdrawals(&block.rewards).expect("rewards");
        let recovered = RecoveredBlock::new_unhashed(
            Block {
                header: block.header,
                body: BlockBody {
                    transactions: block.transactions,
                    ommers: Vec::new(),
                    withdrawals: Some(withdrawals.into()),
                },
            },
            senders,
        );
        let output = BasicBlockExecutor::new(N42EvmConfig::new(spec.clone()), state)
            .execute(&recovered)
            .expect("P+1 executes");
        let receipts = &output.result.receipts;
        let operations =
            n42_node::qmdb_state::gov5_block_operations(&output.state, &[], &*spec, timestamp);
        let got = ExecutedFields {
            state_root: B256::from(tree.apply_sorted_ops(operations).expect("ops apply")),
            receipts_root: n42_network::gov5_native_receipts_root(receipts),
            logs_bloom: logs_bloom(receipts.iter().flat_map(|receipt| &receipt.logs)),
            gas_used: output.result.gas_used,
            requests_hash: output.result.requests.requests_hash(),
        };
        let want = &vector["expected_p1_execution"];
        let want = ExecutedFields {
            state_root: hash(&want["state_root"]),
            receipts_root: hash(&want["receipts_root"]),
            logs_bloom: want["logs_bloom"].as_str().unwrap().parse().unwrap(),
            gas_used: want["gas_used"].as_u64().unwrap(),
            requests_hash: hash(&want["requests_hash"]),
        };
        assert_eq!(got, want, "{file}: expected_p1_execution");

        let next = n42_network::decode_profile1_block_rlp(&bytes(&vector["block_p2_rlp"]))
            .expect("block P+2");
        assert_eq!(next.block_hash, hash(&vector["header_p2_hash"]), "{file}");
        assert_eq!(next.header.parent_hash, block.block_hash, "{file}");
        assert_eq!(ExecutedFields::carried_by(&next.header), want, "{file}");
    }
}
