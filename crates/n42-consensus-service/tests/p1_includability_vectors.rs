//! n42-rs's Profile-1 includability vectors (`n42-p1-includability-vectors-1`,
//! `testdata/p1_includability/`) through this crate's check: each vector's
//! raw transactions are decoded and their senders recovered as the node's
//! `DeferredChecker` does (`envelope_refused`, `plan_tx`), then
//! `check_block` runs against the vector's parent state. Outcome and check id
//! are compared; every mismatch is printed before the assertion.

use std::collections::HashMap;

use alloy_consensus::transaction::SignerRecoverable as _;
use alloy_eips::Decodable2718 as _;
use alloy_primitives::{Address, Bytes, U256, keccak256};
use n42_consensus_service::deferred_check::{
    BlockTx, CheckId, PlanHeader, SenderState, check_block, envelope_refused, plan_tx,
};
use serde_json::Value;
use sha2::Digest as _;

const SHA256: &str = "33f7bec5ecc86989cce3cc5875e66993cb3d815bd3487b5bf12299a5391229ec";

fn vectors() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/p1_includability/p1_includability_vectors.json");
    let raw = std::fs::read(path).expect("the vector file");
    assert_eq!(
        hex::encode(sha2::Sha256::digest(&raw)),
        SHA256,
        "the pinned vector file"
    );
    serde_json::from_slice(&raw).expect("json")
}

fn u256(value: &Value) -> U256 {
    value.as_str().expect("hex").parse().expect("u256")
}

/// The block's transactions as the node's check sees them.
fn block_txs(raw: &[Value], chain_id: u64) -> Vec<BlockTx> {
    raw.iter()
        .map(|raw| {
            let bytes: Bytes = raw.as_str().expect("hex").parse().expect("bytes");
            let tx = n42_tx_types::N42TxEnvelope::decode_2718_exact(bytes.as_ref())
                .map_err(|error| error.to_string())?;
            let sender = if envelope_refused(&tx, chain_id) {
                Err("type or chain id refused".to_string())
            } else {
                tx.recover_signer().map_err(|error| error.to_string())
            };
            Ok(plan_tx(&tx, sender))
        })
        .collect()
}

/// The verdict of one vector: `None` for accept, the id otherwise.
fn run(vector: &Value, chain_id: u64) -> Option<(CheckId, Option<usize>)> {
    let header = PlanHeader {
        number: vector["header"]["number"].as_u64().expect("number"),
        gas_limit: vector["header"]["gasLimit"].as_u64().expect("gas limit"),
        base_fee: vector["header"]["baseFeePerGas"].as_u64(),
        chain_id,
    };
    let state: HashMap<Address, SenderState> = vector["parentState"]
        .as_object()
        .expect("state")
        .iter()
        .map(|(address, account)| {
            let code: Bytes = account["code"]
                .as_str()
                .unwrap_or("0x")
                .parse()
                .expect("code");
            (
                address.parse().expect("address"),
                SenderState {
                    nonce: u256(&account["nonce"]).to(),
                    balance: u256(&account["balance"]),
                    code_hash: (!code.is_empty()).then(|| keccak256(&code)),
                },
            )
        })
        .collect();
    let txs = block_txs(vector["transactions"].as_array().expect("txs"), chain_id);
    match check_block(header, &txs, |address| {
        Ok::<_, ()>(state.get(address).copied())
    }) {
        Ok(()) => None,
        Err(Err(refusal)) => Some((refusal.id, refusal.index)),
        Err(Ok(())) => unreachable!(),
    }
}

#[test]
fn every_vector_by_outcome_and_check_id() {
    let file = vectors();
    assert_eq!(file["schema"], "n42-p1-includability-vectors-1");
    let chain_id = file["chain"]["chainId"].as_u64().expect("chain id");
    let order: Vec<&str> = file["checkOrder"]
        .as_array()
        .expect("order")
        .iter()
        .map(|id| id.as_str().expect("id"))
        .collect();
    let ours: Vec<&str> = CheckId::ORDER
        .iter()
        .map(|id| id.as_str())
        .filter(|id| order.contains(id))
        .collect();
    assert_eq!(ours, order, "the vector file's order is ours");
    let vectors = file["vectors"].as_array().expect("vectors");
    assert_eq!(vectors.len(), 74);
    let mut passed = 0;
    let mut mismatches = Vec::new();
    for vector in vectors {
        let name = vector["name"].as_str().expect("name");
        let expected = &vector["expected"];
        let want = match expected["result"].as_str() {
            Some("accept") => None,
            Some("refuse") => Some(expected["check"].as_str().expect("check").to_string()),
            other => panic!("{name}: result {other:?}"),
        };
        let got = run(vector, chain_id);
        let got_id = got.map(|(id, _)| id.as_str().to_string());
        // The index is informative; it is reported, not compared.
        let index_note = match (got, expected["index"].as_u64()) {
            (Some((_, got)), want) if got.map(|index| index as u64) != want => {
                format!(" (index {got:?}, vector {want:?})")
            }
            _ => String::new(),
        };
        if got_id == want {
            passed += 1;
            if !index_note.is_empty() {
                println!("{name}: id agrees{index_note}");
            }
        } else {
            mismatches.push(format!(
                "{name}: vector {want:?}, n42-26 {got_id:?}{index_note}"
            ));
        }
    }
    println!(
        "p1 includability vectors: {passed} of {} agree",
        vectors.len()
    );
    for mismatch in &mismatches {
        println!("MISMATCH {mismatch}");
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}
