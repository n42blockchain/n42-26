//! n42-rs's Profile-1 includability vectors (`n42-p1-includability-vectors-1`,
//! `testdata/p1_includability/`) through this crate's check: each vector's
//! raw transactions are decoded and their senders recovered as the node's
//! `DeferredChecker` does (`envelope_refused`, `plan_tx`), then
//! `check_block` runs against the vector's parent state. Outcome and check id
//! are compared; every mismatch is printed before the assertion.
//!
//! Round 3 (`n42-p1-includability-vectors-3`, n42-rs `b24284521`, r3.1): stage H
//! first (`r3_stage_h`, this crate's functions in the draft's order), then
//! the same per-transaction stages. The outcome binds; a refusal's id must
//! be in the vector's set.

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

/// A quantity: a hex (or decimal) string, or a JSON number.
fn u256(value: &Value) -> U256 {
    match value.as_u64() {
        Some(number) => U256::from(number),
        None => value.as_str().expect("hex").parse().expect("u256"),
    }
}

/// A header quantity: a number (round 1) or a hex string (round 2's
/// alloy JSON names).
fn quantity(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().map(|hex| u256(&Value::from(hex)).to()))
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
    run_txs(vector, &vector["transactions"], chain_id)
}

/// The per-transaction stages of `vector` over the transactions `raw`.
fn run_txs(vector: &Value, raw: &Value, chain_id: u64) -> Option<(CheckId, Option<usize>)> {
    let header = PlanHeader {
        number: quantity(&vector["header"]["number"]).expect("number"),
        gas_limit: quantity(&vector["header"]["gasLimit"]).expect("gas limit"),
        base_fee: quantity(&vector["header"]["baseFeePerGas"]),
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
    let txs = block_txs(raw.as_array().expect("txs"), chain_id);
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

// ------------------------------------------------------------- rounds 3 and 4

/// Round 4 (schema 4): round 3.1's 169 vectors unchanged, each with its
/// IMPORT outcome (`import.result`), plus two open vectors.
const SHA256_R4: &str = "e8f60b12b54a06c5e65dbfb99de5b2ec95b4d6a31a9948c48a9f6ed4c9e972fa";

/// `hotstuff.devFaucetAddress` of the vectors' chain (gov5's standard
/// genesis, `n42-node/testdata/profile1/gov5/V10`); the file names the
/// reward, not the faucet.
const DEV_FAUCET: Address = alloy_primitives::address!("42e9819036f61bF665D5f727E8C03121f12f586e");

fn vectors_r4() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/p1_includability/p1_includability_vectors_r4.json");
    let raw = std::fs::read(path).expect("the r4 vector file");
    assert_eq!(
        hex::encode(sha2::Sha256::digest(&raw)),
        SHA256_R4,
        "the pinned r4 file"
    );
    serde_json::from_slice(&raw).expect("json")
}

fn bytes(value: &Value) -> Bytes {
    value.as_str().expect("hex").parse().expect("bytes")
}

fn b256(value: &Value) -> alloy_primitives::B256 {
    value.as_str().expect("hex").parse().expect("b256")
}

fn rewards(value: &Value) -> Vec<n42_consensus::Gov5Reward> {
    value
        .as_array()
        .expect("rewards")
        .iter()
        .map(|reward| n42_consensus::Gov5Reward {
            address: reward["address"]
                .as_str()
                .expect("address")
                .parse()
                .expect("address"),
            amount: u256(&reward["amount"]),
        })
        .collect()
}

/// The body's transactions: the raw list, or the expansion of its
/// `transactionTemplate` (transaction `i` is the EIP-1559 transaction of the
/// template's fields with nonce `nonceStart + i`, signed by `keys[from]`
/// with RFC 6979 ECDSA, low s), checked against the template's `first` and
/// `last`.
fn r3_transactions(file: &Value, vector: &Value) -> Vec<Bytes> {
    use alloy_consensus::{SignableTransaction as _, TxEip1559, TxEnvelope};
    use alloy_eips::Encodable2718 as _;
    let body = &vector["body"];
    if let Some(raw) = body["transactions"].as_array() {
        return raw.iter().map(bytes).collect();
    }
    let template = &body["transactionTemplate"];
    assert_eq!(template["type"], "0x2", "an EIP-1559 template");
    assert_eq!(template["accessList"], Value::Array(Vec::new()));
    let secret = b256(&file["keys"][template["from"].as_str().expect("from")]["secret"]);
    let key = secp256k1::SecretKey::from_secret_bytes(secret.0).expect("key");
    let quantity = |field: &str| u256(&template[field]);
    let count: usize = quantity("count").to();
    let nonce_start: u64 = quantity("nonceStart").to();
    let transactions: Vec<Bytes> = (0..count)
        .map(|i| {
            let tx = TxEip1559 {
                chain_id: quantity("chainId").to(),
                nonce: nonce_start + i as u64,
                gas_limit: quantity("gas").to(),
                max_fee_per_gas: quantity("maxFeePerGas").to(),
                max_priority_fee_per_gas: quantity("maxPriorityFeePerGas").to(),
                to: alloy_primitives::TxKind::Call(
                    template["to"].as_str().expect("to").parse().expect("to"),
                ),
                value: quantity("value"),
                access_list: Default::default(),
                input: bytes(&template["input"]),
            };
            let digest = secp256k1::Message::from_digest(tx.signature_hash().0);
            let (id, compact) =
                secp256k1::ecdsa::RecoverableSignature::sign_ecdsa_recoverable(digest, &key)
                    .serialize_compact();
            let signature = alloy_primitives::Signature::new(
                U256::from_be_slice(&compact[..32]),
                U256::from_be_slice(&compact[32..]),
                id == secp256k1::ecdsa::RecoveryId::One,
            );
            TxEnvelope::from(tx.into_signed(signature))
                .encoded_2718()
                .into()
        })
        .collect();
    assert_eq!(
        transactions.first(),
        Some(&bytes(&template["first"])),
        "first"
    );
    assert_eq!(transactions.last(), Some(&bytes(&template["last"])), "last");
    transactions
}

/// The wire block `[header, transactions, verifiers, rewards(, zkproof)]`:
/// the verifiers as the raw RLP items they are, slot 5 when `zkproof` is
/// not null (`"0x"` is the explicit empty encoding).
fn wire_block(vector: &Value, transactions: &[Bytes]) -> Vec<u8> {
    fn list(items: &[Vec<u8>]) -> Vec<u8> {
        let payload = items.concat();
        let mut out = Vec::new();
        alloy_rlp::Header {
            list: true,
            payload_length: payload.len(),
        }
        .encode(&mut out);
        out.extend_from_slice(&payload);
        out
    }
    let body = &vector["body"];
    let verifiers: Vec<Vec<u8>> = body["verifiers"]
        .as_array()
        .expect("verifiers")
        .iter()
        .map(|item| bytes(item).to_vec())
        .collect();
    let transactions: Vec<Vec<u8>> = transactions.iter().map(alloy_rlp::encode).collect();
    let rewards: Vec<Vec<u8>> = rewards(&body["rewards"])
        .iter()
        .map(|reward| {
            list(&[
                alloy_rlp::encode(reward.address),
                alloy_rlp::encode(reward.amount),
            ])
        })
        .collect();
    let mut items = vec![
        bytes(&vector["header"]["rlp"]).to_vec(),
        list(&transactions),
        list(&verifiers),
        list(&rewards),
    ];
    if !body["zkproof"].is_null() {
        items.push(alloy_rlp::encode(bytes(&body["zkproof"])));
    }
    list(&items)
}

/// Stage H through this crate's functions, in the draft's order. The
/// committee link is compared with the vector's (the node's pool cannot
/// derive a synthetic parent's; `r4_vectors_through_the_vote_path` in
/// n42-node runs the `DeferredChecker`, which owns it).
fn r3_stage_h(file: &Value, vector: &Value, raw: &[Bytes]) -> Result<(), String> {
    use n42_chainspec::profile1::Profile1Header;
    use n42_consensus_service::deferred_check::{check_rewards, profile1_block_rewards};
    use n42_consensus_service::profile1_header::{
        Profile1ParentLink, Profile1SlotGrid, check_profile1_gas_used, check_profile1_header_form,
        check_profile1_header_link,
    };
    let id = |id: CheckId| Err(id.as_str().to_string());
    let header_rlp = bytes(&vector["header"]["rlp"]);
    let body = &vector["body"];
    let body_rewards = rewards(&body["rewards"]);
    // block_size: the wire block, every element counted.
    let max = vector["maxBlockBytes"].as_u64().expect("maxBlockBytes");
    let wire = wire_block(vector, raw);
    if body["verifiers"].as_array().expect("verifiers").is_empty() && body["zkproof"].is_null() {
        assert_eq!(
            n42_network::profile1_block_wire_length(header_rlp.len(), raw, &body_rewards),
            wire.len(),
            "the node's wire measure"
        );
    }
    if wire.len() as u64 > max {
        return id(CheckId::BlockSize);
    }
    // payload_header: the proposal's hash is the header's.
    if keccak256(&header_rlp) != b256(&vector["votedBlockHash"]) {
        return id(CheckId::PayloadHeader);
    }
    // header_form (the layout, then the fields), header_link.
    let Ok(header) = Profile1Header::decode(&header_rlp) else {
        return id(CheckId::HeaderForm);
    };
    let parent = &vector["parent"];
    let link = Profile1ParentLink {
        hash: b256(&parent["hash"]),
        number: parent["number"].as_u64().expect("number"),
        timestamp: parent["timestamp"].as_u64().expect("timestamp"),
        gas_limit: parent["gasLimit"].as_u64().expect("gasLimit"),
        gas_used: parent["gasUsed"].as_u64().expect("gasUsed"),
        base_fee: parent["baseFeePerGas"].as_u64(),
    };
    let chain = &file["chain"];
    let grid = Profile1SlotGrid::new(
        chain["genesisTimestamp"].as_u64().expect("G"),
        chain["blockIntervalMs"].as_u64().expect("I"),
    );
    check_profile1_header_form(&header, chain["gasLimit"].as_u64().expect("gas limit"))
        .and_then(|()| check_profile1_header_link(&header, &link, grid))
        .map_err(|error| {
            error
                .check_id()
                .map_or_else(|| error.to_string(), |id| id.as_str().into())
        })?;
    // committee_evidence.
    let h = &header.header;
    if h.parent_beacon_block_root != Some(b256(&parent["committeeLink"])) {
        return id(CheckId::CommitteeEvidence);
    }
    // deferred_fields: the carried fields and B13.
    let executed = &parent["executed"];
    let expected = n42_consensus::ExecutedFields {
        state_root: b256(&executed["stateRoot"]),
        receipts_root: b256(&executed["receiptsRoot"]),
        logs_bloom: executed["logsBloom"]
            .as_str()
            .expect("bloom")
            .parse()
            .expect("bloom"),
        gas_used: executed["gasUsed"].as_u64().expect("gas"),
        requests_hash: b256(&executed["requestsHash"]),
    };
    if n42_consensus::ExecutedFields::carried_by(h)
        .first_difference(&expected)
        .is_some()
        || check_profile1_gas_used(&header, &link).is_err()
    {
        return id(CheckId::DeferredFields);
    }
    // tx_root.
    let root = alloy_consensus::proofs::ordered_trie_root_with_encoder(raw, |tx, buf| {
        buf.extend_from_slice(tx)
    });
    if root != h.transactions_root {
        return id(CheckId::TxRoot);
    }
    // rewards_root, rewards_body: against the rewards the block pays.
    let paid = profile1_block_rewards(h.beneficiary, u256(&chain["devBlockReward"]), DEV_FAUCET);
    check_rewards(h.number, h.withdrawals_root, &body_rewards, &paid)
        .map_err(|refusal| refusal.id.as_str().to_string())?;
    // body_verifiers, body_zkproof, tx_decode: the wire decode.
    if let Err(error) = n42_network::decode_profile1_block_rlp(&wire) {
        return Err(error
            .check_id()
            .map_or_else(|| error.to_string(), str::to_string));
    }
    Ok(())
}

/// Every r4 vector through this crate's check: the vote outcome binds, and a
/// refusal's id must be in the vector's set. An `open` vector (`expected`
/// and `import` both `open`) binds nothing; its outcome is printed.
#[test]
fn r4_every_vector_by_outcome_and_check_set() {
    let file = vectors_r4();
    assert_eq!(file["schema"], "n42-p1-includability-vectors-4");
    let chain_id = file["chain"]["chainId"].as_u64().expect("chain id");
    let order: Vec<&str> = file["checkOrder"]
        .as_array()
        .expect("order")
        .iter()
        .map(|id| id.as_str().expect("id"))
        .collect();
    let ours: Vec<&str> = CheckId::ORDER.iter().map(|id| id.as_str()).collect();
    assert_eq!(ours, order, "the r4 file's order is ours, every id");
    let vectors = file["vectors"].as_array().expect("vectors");
    assert_eq!(vectors.len(), 171);
    let (mut passed, mut open, mut mismatches) = (0, 0, Vec::new());
    for vector in vectors {
        let name = vector["name"].as_str().expect("name");
        let outcome = vector["expected"]["result"].as_str();
        let import = vector["import"]["result"].as_str();
        assert!(
            matches!(import, Some("accept" | "refuse" | "open")),
            "{name}: import {import:?}"
        );
        assert_eq!(outcome == Some("open"), import == Some("open"), "{name}");
        let want: Option<Vec<String>> = match outcome {
            Some("accept" | "open") => None,
            _ => Some(match &vector["expected"]["check"] {
                Value::String(id) => vec![id.clone()],
                Value::Array(ids) => ids
                    .iter()
                    .map(|id| id.as_str().expect("id").to_string())
                    .collect(),
                other => panic!("{name}: check {other}"),
            }),
        };
        let raw = r3_transactions(&file, vector);
        let got = match r3_stage_h(&file, vector, &raw) {
            Err(id) => Some(id),
            Ok(()) => {
                let raw = Value::Array(raw.iter().map(|tx| Value::from(tx.to_string())).collect());
                run_txs(vector, &raw, chain_id).map(|(id, _)| id.as_str().to_string())
            }
        };
        if outcome == Some("open") {
            open += 1;
            println!("OPEN {name}: n42-26 vote {got:?}");
            continue;
        }
        let agrees = match (&want, &got) {
            (None, None) => true,
            (Some(set), Some(id)) => set.contains(id),
            _ => false,
        };
        if agrees {
            passed += 1;
        } else {
            mismatches.push(format!("{name}: vector {want:?}, n42-26 {got:?}"));
        }
    }
    println!(
        "p1 includability r4: {passed} of {} agree, {open} open",
        vectors.len()
    );
    assert_eq!(open, 2);
    for mismatch in &mismatches {
        println!("MISMATCH {mismatch}");
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}
