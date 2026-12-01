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

/// The ids acceptable for a signature whose y-parity is outside 0/1.
const PARITY_IDS: [&str; 2] = ["tx_decode", "signature"];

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
        // A y-parity outside 0/1 does not decode in alloy, so n42-26
        // reports `tx_decode` where the draft lists `signature`; the
        // coordinator accepts either id for that case.
        let parity_case = format!("{name} {}", vector["description"].as_str().unwrap_or(""))
            .to_lowercase()
            .contains("parity");
        let want = match (want, got_id.as_deref()) {
            (Some(want), Some(got))
                if parity_case
                    && PARITY_IDS.contains(&want.as_str())
                    && PARITY_IDS.contains(&got) =>
            {
                Some(got.to_string())
            }
            (want, _) => want,
        };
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

/// `raw` with the RLP item at `index` of its list replaced by `item`
/// (`raw` is a typed envelope when its first byte is below 0xc0).
fn with_item(raw: &[u8], index: usize, item: &[u8]) -> Vec<u8> {
    let (prefix, list) = if raw[0] < 0xc0 {
        (&raw[..1], &raw[1..])
    } else {
        (&raw[..0], raw)
    };
    let mut body = list;
    let header = alloy_rlp::Header::decode(&mut body).expect("list");
    assert!(header.list);
    let mut items: Vec<&[u8]> = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let mut after = rest;
        let item = alloy_rlp::Header::decode(&mut after).expect("item");
        let total = rest.len() - after.len() + item.payload_length;
        // A single byte below 0x80 is its own encoding.
        let total = if rest[0] < 0x80 { 1 } else { total };
        items.push(&rest[..total]);
        rest = &rest[total..];
    }
    items[index] = item;
    let payload: Vec<u8> = items.concat();
    let mut out = prefix.to_vec();
    alloy_rlp::Header {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut out);
    out.extend_from_slice(&payload);
    out
}

/// The coordinator's ruling for the draft's "y-parity not 0/1" case
/// (rs adds a vector at the schema bump): refused, as `tx_decode` or as
/// `signature`. A typed transaction's y-parity is the third item from the
/// end; a legacy one's `v` is 27/28 or EIP-155 `chain_id * 2 + 35 + y`, and
/// `v` = 29..34 is neither.
#[test]
fn y_parity_outside_zero_or_one_is_refused_as_decode_or_signature() {
    let file = vectors();
    let chain_id = file["chain"]["chainId"].as_u64().expect("chain id");
    let vectors = file["vectors"].as_array().expect("vectors");
    let by_name = |name: &str| {
        vectors
            .iter()
            .find(|vector| vector["name"] == name)
            .expect("vector")
            .clone()
    };
    let mut cases = Vec::new();
    for name in [
        "accept_one_transfer",
        "accept_intrinsic_access_list_exact",
        "accept_intrinsic_authorization_exact",
    ] {
        let vector = by_name(name);
        let raw: Bytes = vector["transactions"][0]
            .as_str()
            .expect("hex")
            .parse()
            .expect("bytes");
        let mut list = &raw[1..];
        let items = {
            let header = alloy_rlp::Header::decode(&mut list).expect("list");
            let mut body = &list[..header.payload_length];
            let mut count = 0;
            while !body.is_empty() {
                let mut after = body;
                let item = alloy_rlp::Header::decode(&mut after).expect("item");
                let total = if body[0] < 0x80 {
                    1
                } else {
                    body.len() - after.len() + item.payload_length
                };
                body = &body[total..];
                count += 1;
            }
            count
        };
        // Control: the rewrite keeps the transaction intact at its own
        // parity, and at the other valid parity it still decodes (it then
        // recovers another sender).
        for parity in [&[0x80u8][..], &[0x01]] {
            let same = with_item(&raw, items - 3, parity);
            let mut control = vector.clone();
            control["transactions"] = serde_json::json!([format!("0x{}", hex::encode(&same))]);
            let got = run(&control, chain_id);
            assert!(
                (same == raw.as_ref() && got.is_none())
                    || (same != raw.as_ref() && got.is_none_or(|(id, _)| id != CheckId::TxDecode)),
                "{name}: control {got:?}"
            );
        }
        for parity in [&[0x02u8][..], &[0x1b], &[0x81, 0xff]] {
            cases.push((
                format!("{name} y-parity {parity:02x?}"),
                vector.clone(),
                with_item(&raw, items - 3, parity),
            ));
        }
    }
    let legacy = by_name("accept_legacy_eip155");
    let raw: Bytes = legacy["transactions"][0]
        .as_str()
        .expect("hex")
        .parse()
        .expect("bytes");
    for v in [29u8, 30, 34] {
        cases.push((
            format!("accept_legacy_eip155 v {v}"),
            legacy.clone(),
            with_item(&raw, 6, &[v]),
        ));
    }
    for (case, mut vector, raw) in cases {
        vector["transactions"] = serde_json::json!([format!("0x{}", hex::encode(&raw))]);
        let got = run(&vector, chain_id);
        let id = got.map(|(id, _)| id.as_str());
        assert!(
            id.is_some_and(|id| PARITY_IDS.contains(&id)),
            "{case}: {got:?}"
        );
        println!("{case}: {}", id.unwrap_or("accept"));
    }
}

/// The ruled Profile-1 body shape is refused where the wire body is decoded
/// (`n42_network::decode_profile1_block_rlp`: the gossip proposal before the
/// vote; `decode_block_rlp_for`: range sync and import), and the refusal
/// reads as the draft's id.
#[test]
fn body_shape_refusals_carry_the_draft_ids() {
    let v1: Value = serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json"),
        )
        .expect("header vectors"),
    )
    .expect("json");
    let raw: Bytes = v1["headers"][0]["rlp"]
        .as_str()
        .expect("rlp")
        .parse()
        .expect("hex");
    let mut header = n42_chainspec::profile1::Profile1Header::decode(&raw).expect("header");
    header.header.transactions_root = alloy_consensus::EMPTY_ROOT_HASH;
    header.header.withdrawals_root = Some(n42_consensus::gov5_native_rewards_root(&[]));
    let good = n42_network::encode_profile1_block_rlp(&header, &[], &[]);
    assert!(n42_network::decode_profile1_block_rlp(&good).is_ok());
    // `[header, transactions, verifiers, rewards]` -> another body.
    let rebuild = |verifiers: &[u8], fifth: Option<&[u8]>| {
        let mut payload = good.as_slice();
        alloy_rlp::Header::decode(&mut payload).expect("outer");
        let mut items: Vec<Vec<u8>> = Vec::new();
        while !payload.is_empty() {
            let mut after = payload;
            let item = alloy_rlp::Header::decode(&mut after).expect("item");
            let total = payload.len() - after.len() + item.payload_length;
            items.push(payload[..total].to_vec());
            payload = &payload[total..];
        }
        items[2] = verifiers.to_vec();
        items.extend(fifth.map(<[u8]>::to_vec));
        let body = items.concat();
        let mut out = Vec::new();
        alloy_rlp::Header {
            list: true,
            payload_length: body.len(),
        }
        .encode(&mut out);
        out.extend_from_slice(&body);
        out
    };
    assert_eq!(rebuild(&[0xc0], None), good);
    for (verifiers, fifth, id) in [
        (&[0xc0][..], Some(&[0x80][..]), CheckId::BodyZkproof),
        (&[0xc0][..], Some(&[0xc0][..]), CheckId::BodyZkproof),
        (
            &[0xc0][..],
            Some(&[0x82, 0x01, 0x02][..]),
            CheckId::BodyZkproof,
        ),
        (&[0xc1, 0x80][..], None, CheckId::BodyVerifiers),
        (&[0xc1, 0xc0][..], None, CheckId::BodyVerifiers),
    ] {
        let encoded = rebuild(verifiers, fifth);
        for error in [
            n42_network::decode_profile1_block_rlp(&encoded).expect_err("refused"),
            n42_network::decode_block_rlp_for(&encoded, true).expect_err("refused"),
        ] {
            assert_eq!(
                CheckId::of_reason(&error.to_string()),
                Some(id),
                "{verifiers:02x?} {fifth:02x?}: {error}"
            );
        }
    }
}
