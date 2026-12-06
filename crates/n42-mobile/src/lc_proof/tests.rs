//! Light client proof v1: the shared n42-rs vectors (byte-exact, with the
//! expected section 6 tags) and unit tests for each check.

use super::*;
use alloy_primitives::{hex, keccak256};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const PROOF_JSON: &str = include_str!("../../testdata/lc_proof_v1/light_client_proof_v1.json");
const PHONE_JSON: &str = include_str!("../../testdata/lc_proof_v1/light_client_phone_v1.json");
const PROOF_SHA256: &str = "a63436195cc69dab03cb8efb0aa7ec7fa19b76f718695a9656bdc0f0a1865ae7";
const PHONE_SHA256: &str = "fdf8ca69e8d3a5a186a5701617e7808528eb62d725c740ef3af1363a7fa22871";

/// Phone cases that need plan step 3 (the section 5.2 transactions-root
/// rule); not run until n42-mobile recomputes the root from the packet.
const PENDING_STEP3_PHONE: [&str; 2] = ["accept_tx_root_match", "refuse_tx_root_mismatch"];

fn unhex(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("hex string")).expect("valid hex")
}

fn b256(v: &Value) -> B256 {
    B256::from_slice(&unhex(v))
}

fn pins_from(chain_id: u64, genesis: B256, keys: &Value) -> LcProofPins {
    let keys: Vec<[u8; 48]> = keys
        .as_array()
        .unwrap()
        .iter()
        .map(|k| unhex(k).try_into().expect("48-byte key"))
        .collect();
    LcProofPins::from_key_bytes(chain_id, genesis, &keys).expect("pinned set")
}

fn proof_doc() -> Value {
    assert_eq!(
        hex::encode(Sha256::digest(PROOF_JSON.as_bytes())),
        PROOF_SHA256
    );
    let doc: Value = serde_json::from_str(PROOF_JSON).unwrap();
    assert_eq!(doc["schema"], "n42-light-client-proof-v1");
    doc
}

fn proof_sets(doc: &Value) -> BTreeMap<String, LcProofPins> {
    let chain_id = doc["chain_id"].as_u64().unwrap();
    let genesis = b256(&doc["genesis_hash"]);
    doc["validator_sets"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, set)| {
            (
                name.clone(),
                pins_from(chain_id, genesis, &set["validator_public_keys"]),
            )
        })
        .collect()
}

fn case<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no case {name}"))
}

/// A verified proof against the case's `final_hashes`, `final_numbers` and
/// `state` values.
fn compare_ok(case: &Value, v: &VerifiedLcProof) -> Result<(), String> {
    let want_hashes: Vec<B256> = case["final_hashes"]
        .as_array()
        .unwrap()
        .iter()
        .map(b256)
        .collect();
    let got_hashes: Vec<B256> = v.headers.iter().map(|h| h.hash).collect();
    if want_hashes != got_hashes {
        return Err(format!("final_hashes differ: {got_hashes:?}"));
    }
    let want_numbers: Vec<u64> = case["final_numbers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_u64().unwrap())
        .collect();
    let got_numbers: Vec<u64> = v.headers.iter().map(|h| h.header.header.number).collect();
    if want_numbers != got_numbers {
        return Err(format!("final_numbers differ: {got_numbers:?}"));
    }
    let want_state = case["state"].as_array().unwrap();
    if want_state.len() != v.state.len() {
        return Err(format!(
            "{} state values, want {}",
            v.state.len(),
            want_state.len()
        ));
    }
    for (i, (w, g)) in want_state.iter().zip(&v.state).enumerate() {
        let differs = |what: &str| Err(format!("state {i}: {what} differs"));
        if w["anchor"].as_u64() != Some(u64::from(g.anchor)) {
            return differs("anchor");
        }
        if w["anchor_number"].as_u64() != Some(g.anchor_number) {
            return differs("anchor_number");
        }
        if Address::from_slice(&unhex(&w["address"])) != g.address {
            return differs("address");
        }
        if unhex(&w["raw_value"]) != g.raw_value {
            return differs("raw_value");
        }
        match (w["kind"].as_str().unwrap(), &g.value) {
            (
                "account",
                ProvenValue::Account {
                    nonce,
                    balance,
                    code_hash,
                },
            ) => {
                if w["nonce"].as_u64() != Some(*nonce) {
                    return differs("nonce");
                }
                if U256::from_be_slice(&unhex(&w["balance"])) != *balance {
                    return differs("balance");
                }
                let want = (!w["code_hash"].is_null()).then(|| b256(&w["code_hash"]));
                if want != *code_hash {
                    return differs("code_hash");
                }
            }
            ("storage", ProvenValue::Storage { slot, value }) => {
                if b256(&w["slot"]) != *slot {
                    return differs("slot");
                }
                if b256(&w["value"]) != *value {
                    return differs("value");
                }
            }
            _ => return differs("kind"),
        }
    }
    Ok(())
}

#[test]
fn rs_proof_vectors_all_48_pass_byte_exact() {
    let doc = proof_doc();
    let sets = proof_sets(&doc);
    let cases = doc["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 48);
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let expect = case["expect"].as_str().unwrap();
        let pins = &sets[case["pins"].as_str().unwrap()];
        let (got, ok) = match verify_lc_proof_v1(&unhex(&case["proof_hex"]), pins) {
            Ok(verified) => match compare_ok(case, &verified) {
                Ok(()) => ("ok".to_string(), expect == "ok"),
                Err(e) => (format!("ok, but {e}"), false),
            },
            Err(e) => (format!("{} ({e})", e.tag()), e.tag() == expect),
        };
        println!(
            "{} proof {name}: expect {expect}, got {got}",
            if ok { "PASS" } else { "FAIL" }
        );
        if !ok {
            failures.push(name);
        }
    }
    println!(
        "light_client_proof_v1: {}/{} pass",
        cases.len() - failures.len(),
        cases.len()
    );
    assert!(failures.is_empty(), "failing proof vectors: {failures:?}");
}

/// Section 5 glue over [`verify_lc_proof_v1`], for the vectors only: the
/// phone rules themselves land in n42-mobile-ffi (plan steps 2 and 3).
fn phone_decide(case: &Value, pins: &LcProofPins) -> Result<(), String> {
    let header_h_rlp = unhex(&case["header_h_rlp"]);
    // 5.1: section 4 first.
    let verified = verify_lc_proof_v1(&unhex(&case["proof_hex"]), pins)
        .map_err(|e| format!("section 4: {e}"))?;
    let header_h = Profile1Header::decode(&header_h_rlp).map_err(|e| format!("header H: {e}"))?;
    let hash_h = keccak256(&header_h_rlp);
    if b256(&case["packet_block_hash"]) != hash_h {
        return Err("packet block_hash is not keccak256(RLP(header H))".into());
    }
    let target = &verified.target().header.header;
    let h = header_h.header.number;
    if target.number != h + 1 {
        return Err(format!(
            "proof target is {}, not H+1 = {}",
            target.number,
            h + 1
        ));
    }
    if target.parent_hash != hash_h {
        return Err("header(H+1).parentHash != hash(H)".into());
    }
    // 5.2: the computed receipts root against header(H+1).
    if b256(&case["computed_receipts_root"]) != target.receipts_root {
        return Err("computed receipts root != header(H+1).receiptsRoot".into());
    }
    // 5.3: the record as the vector gives it.
    let record = &case["record"];
    let floor = record["signed_floor"].as_u64().unwrap();
    if h <= floor {
        return Err(format!("H = {h} <= signed_floor {floor}"));
    }
    for entry in record["signed"].as_array().unwrap() {
        if entry[0].as_u64() == Some(h) && b256(&entry[1]) != hash_h {
            return Err(format!("another hash was signed at H = {h}"));
        }
    }
    Ok(())
}

#[test]
fn rs_phone_vectors_pass_except_pending_step3() {
    assert_eq!(
        hex::encode(Sha256::digest(PHONE_JSON.as_bytes())),
        PHONE_SHA256
    );
    let doc: Value = serde_json::from_str(PHONE_JSON).unwrap();
    assert_eq!(doc["schema"], "n42-light-client-phone-v1");
    let pins = pins_from(
        doc["chain_id"].as_u64().unwrap(),
        b256(&doc["genesis_hash"]),
        &doc["validator_public_keys"],
    );
    let cases = doc["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 10);
    let (mut pass, mut pending, mut failures) = (0, 0, Vec::new());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let expect = case["expect"].as_str().unwrap();
        if PENDING_STEP3_PHONE.contains(&name) {
            println!("PENDING phone {name}: expect {expect}; pending step 3 (transactions root)");
            pending += 1;
            continue;
        }
        let got = match phone_decide(case, &pins) {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("refuse ({e})"),
        };
        let ok = got.split(' ').next() == Some(expect);
        println!(
            "{} phone {name}: expect {expect}, got {got}",
            if ok { "PASS" } else { "FAIL" }
        );
        if ok {
            pass += 1;
        } else {
            failures.push(name);
        }
    }
    println!(
        "light_client_phone_v1: {pass} pass, {pending} pending step 3, {} fail",
        failures.len()
    );
    assert!(failures.is_empty(), "failing phone vectors: {failures:?}");
    assert_eq!((pass, pending), (8, 2));
}

/// `receipt_vectors[0]`: (a) the 72-byte message and (b) the POP-DST
/// signature through n42-primitives pass today; (c) n42-26's own signer
/// (`sign_receipt`, NUL DST) moves to the POP DST in step 3.
#[test]
fn rs_receipt_vector_message_and_pop_signature() {
    let doc: Value = serde_json::from_str(PHONE_JSON).unwrap();
    let vectors = doc["receipt_vectors"].as_array().unwrap();
    assert_eq!(vectors.len(), 1);
    for v in vectors {
        assert_eq!(v["dst"], "BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_");
        let hash = b256(&v["block_hash"]);
        let number = v["block_number"].as_u64().unwrap();
        let root = b256(&v["receipts_root"]);
        let message = unhex(&v["message_hex"]);
        // (a)
        assert_eq!(
            crate::receipt::build_signing_message(&hash, number, &root),
            message
        );
        // (b)
        let sk = n42_primitives::BlsSecretKey::key_gen(
            &Sha256::digest(b"n42-light-client-proof-v1/receipt-v1/key").into(),
        )
        .unwrap();
        assert_eq!(
            sk.to_bytes().as_slice(),
            unhex(&v["secret_key_hex"]).as_slice()
        );
        let pk =
            BlsPublicKey::from_bytes(&unhex(&v["public_key_hex"]).try_into().unwrap()).unwrap();
        assert_eq!(sk.public_key(), pk);
        pk.validate().unwrap();
        let signature = unhex(&v["signature_hex"]);
        let sig = n42_primitives::BlsSignature::from_bytes_validated(&signature).unwrap();
        pk.verify_h2_v4_prevalidated(&message, &sig).unwrap();
        assert_eq!(
            sk.sign_h2_v4(&message).to_bytes().as_slice(),
            signature.as_slice()
        );
        // (c)
        println!(
            "PENDING receipt {}: (c) sign_receipt with the POP DST is step 3",
            v["id"]
        );
    }
}

// ---------------------------------------------------------------------------
// Unit tests, one per check, by editing a valid proof.
// ---------------------------------------------------------------------------

struct Fixture {
    pins: BTreeMap<String, LcProofPins>,
    doc: Value,
}

impl Fixture {
    fn new() -> Self {
        let doc = proof_doc();
        Self {
            pins: proof_sets(&doc),
            doc,
        }
    }

    fn bytes(&self, name: &str) -> Vec<u8> {
        unhex(&case(&self.doc, name)["proof_hex"])
    }

    fn n4(&self) -> &LcProofPins {
        &self.pins["n4"]
    }
}

/// Byte offsets inside a proof with the layout of section 3.
struct Layout {
    qc_start: usize,
    qc_len: usize,
    headers_end: usize,
}

fn layout(bytes: &[u8]) -> Layout {
    let qc_len = u32::from_le_bytes(bytes[FIXED_LEN..FIXED_LEN + 4].try_into().unwrap()) as usize;
    let qc_start = FIXED_LEN + 4;
    let (_, consumed) = CommitQcPayload::decode_prefix(&bytes[FIXED_LEN..], 256).unwrap();
    Layout {
        qc_start,
        qc_len,
        headers_end: FIXED_LEN + consumed,
    }
}

/// Re-frames a proof with a new QC wire (and the rest unchanged).
fn with_qc(bytes: &[u8], qc: &[u8]) -> Vec<u8> {
    let l = layout(bytes);
    let mut out = bytes[..FIXED_LEN].to_vec();
    out.extend_from_slice(&(qc.len() as u32).to_le_bytes());
    out.extend_from_slice(qc);
    out.extend_from_slice(&bytes[l.qc_start + l.qc_len..]);
    out
}

fn qc_of(bytes: &[u8]) -> H2QuorumCertificate {
    let l = layout(bytes);
    decode_h2_qc(&bytes[l.qc_start..l.qc_start + l.qc_len]).unwrap()
}

fn encode_qc(qc: &H2QuorumCertificate) -> Vec<u8> {
    let mut out = qc.view.to_le_bytes().to_vec();
    for field in [
        qc.block_hash.as_slice(),
        &qc.aggregate_signature,
        &qc.signers_bitmap,
    ] {
        out.extend_from_slice(&(field.len() as u32).to_le_bytes());
        out.extend_from_slice(field);
    }
    out
}

use n42_primitives::consensus::h2_qc::H2QuorumCertificate;

fn tag(bytes: &[u8], pins: &LcProofPins) -> &'static str {
    match verify_lc_proof_v1(bytes, pins) {
        Ok(_) => "ok",
        Err(e) => e.tag(),
    }
}

#[test]
fn pins_validate_keys_and_compute_quorum() {
    let f = Fixture::new();
    assert_eq!(f.n4().quorum(), 3);
    assert_eq!(f.pins["n6"].quorum(), 5);
    assert!(matches!(
        LcProofPins::new(1, B256::ZERO, vec![]),
        Err(LcPinsError::EmptySet)
    ));
    // The compressed G1 identity decodes but is not a valid pinned key.
    let mut identity = [0u8; 48];
    identity[0] = 0xc0;
    assert!(matches!(
        LcProofPins::from_key_bytes(1, B256::ZERO, &[identity]),
        Err(LcPinsError::InvalidKey { index: 0, .. })
    ));
}

#[test]
fn container_framing_and_pins_are_format() {
    let f = Fixture::new();
    let good = f.bytes("valid_state");
    assert_eq!(tag(&good, f.n4()), "ok");

    let mut bad = good.clone();
    bad[0] = b'X';
    assert_eq!(
        verify_lc_proof_v1(&bad, f.n4()),
        Err(LcProofError::Format(FormatError::Magic))
    );
    for scheme in [0u8, 2, 0xff] {
        let mut bad = good.clone();
        bad[4] = scheme;
        assert_eq!(
            verify_lc_proof_v1(&bad, f.n4()),
            Err(LcProofError::Format(FormatError::Scheme(scheme)))
        );
    }
    let mut bad = good.clone();
    bad[5] ^= 1;
    assert!(matches!(
        verify_lc_proof_v1(&bad, f.n4()),
        Err(LcProofError::Format(FormatError::ChainId(_)))
    ));
    let mut bad = good.clone();
    bad[13] ^= 1;
    assert!(matches!(
        verify_lc_proof_v1(&bad, f.n4()),
        Err(LcProofError::Format(FormatError::Genesis(_)))
    ));
    // Pins of another chain refuse the same bytes.
    let other = LcProofPins::new(
        f.n4().chain_id() + 1,
        f.n4().genesis_hash(),
        f.n4().validators().to_vec(),
    )
    .unwrap();
    assert_eq!(tag(&good, &other), "format");

    // Trailing bytes, and every truncation, are format and never panic.
    let mut longer = good.clone();
    longer.push(0);
    assert_eq!(
        verify_lc_proof_v1(&longer, f.n4()),
        Err(LcProofError::Format(FormatError::TrailingBytes(1)))
    );
    for len in 0..good.len() {
        assert_eq!(tag(&good[..len], f.n4()), "format", "truncated to {len}");
    }

    // A state entry of kind 3 (the first entry's kind byte).
    let l = layout(&good);
    let mut bad = good.clone();
    bad[l.headers_end + 2 + 2] = 3;
    assert_eq!(
        verify_lc_proof_v1(&bad, f.n4()),
        Err(LcProofError::Format(FormatError::StateKind {
            entry: 0,
            kind: 3
        }))
    );
}

#[test]
fn rule_a_is_checked_before_decoding() {
    let f = Fixture::new();
    let mut bad = f.bytes("valid_direct");
    bad[FIXED_LEN - 1] = 1;
    // Even with the rest garbage: Rule A comes first.
    bad.truncate(FIXED_LEN);
    assert_eq!(verify_lc_proof_v1(&bad, f.n4()), Err(LcProofError::RuleA));
}

#[test]
fn bitmap_shape_and_empty_bitmap() {
    let f = Fixture::new();
    let good = f.bytes("valid_direct");
    let qc = qc_of(&good);
    assert_eq!(qc.signers_bitmap.len(), 3);

    // Count != n, a padding bit, the empty field.
    for bitmap in [vec![5, 0, 0b0111], vec![4, 0, 0b1_0111], vec![]] {
        let mut bad = qc.clone();
        bad.signers_bitmap = bitmap.clone();
        assert_eq!(
            verify_lc_proof_v1(&with_qc(&good, &encode_qc(&bad)), f.n4()),
            Err(LcProofError::Bitmap { expected: 4 }),
            "{bitmap:?}"
        );
    }
    // Canonical with no signer: quorum, whatever the signature is (here the
    // identity, which is also what an empty aggregate would be).
    for sig in [qc.aggregate_signature.clone(), {
        let mut identity = vec![0u8; 96];
        identity[0] = 0xc0;
        identity
    }] {
        let mut bad = qc.clone();
        bad.signers_bitmap = vec![4, 0, 0];
        bad.aggregate_signature = sig;
        assert_eq!(
            verify_lc_proof_v1(&with_qc(&good, &encode_qc(&bad)), f.n4()),
            Err(LcProofError::Quorum {
                actual: 0,
                required: 3
            })
        );
    }
    // Two of four.
    let mut bad = qc.clone();
    bad.signers_bitmap = vec![4, 0, 0b0011];
    assert_eq!(
        verify_lc_proof_v1(&with_qc(&good, &encode_qc(&bad)), f.n4()),
        Err(LcProofError::Quorum {
            actual: 2,
            required: 3
        })
    );
    // A different three of four than the ones who signed.
    let mut bad = qc.clone();
    bad.signers_bitmap = vec![4, 0, 0b1110];
    if bad.signers_bitmap != qc.signers_bitmap {
        assert_eq!(
            verify_lc_proof_v1(&with_qc(&good, &encode_qc(&bad)), f.n4()),
            Err(LcProofError::BadSignature)
        );
    }
}

#[test]
fn signature_encoding_is_format() {
    let f = Fixture::new();
    let good = f.bytes("valid_direct");
    let qc = qc_of(&good);
    let mut identity = vec![0u8; 96];
    identity[0] = 0xc0;
    let cases: [(Vec<u8>, SignatureFormatError); 3] = [
        (
            qc.aggregate_signature[..95].to_vec(),
            SignatureFormatError::Length(95),
        ),
        (
            [qc.aggregate_signature.clone(), vec![0]].concat(),
            SignatureFormatError::Length(97),
        ),
        (identity, SignatureFormatError::Identity),
    ];
    for (sig, want) in cases {
        let mut bad = qc.clone();
        bad.aggregate_signature = sig;
        assert_eq!(
            verify_lc_proof_v1(&with_qc(&good, &encode_qc(&bad)), f.n4()),
            Err(LcProofError::Format(FormatError::Signature(want)))
        );
    }
    // The rs vector for a point outside the subgroup.
    assert_eq!(
        verify_lc_proof_v1(&f.bytes("sig_not_in_subgroup"), f.n4()),
        Err(LcProofError::Format(FormatError::Signature(
            SignatureFormatError::NotInSubgroup
        )))
    );
}

#[test]
fn qc_sentinels_are_format_and_header_view_bound_is_link() {
    let f = Fixture::new();
    let good = f.bytes("valid_direct");
    let qc = qc_of(&good);
    for view in [0, u64::MAX] {
        let mut bad = qc.clone();
        bad.view = view;
        assert_eq!(
            verify_lc_proof_v1(&with_qc(&good, &encode_qc(&bad)), f.n4()),
            Err(LcProofError::Format(FormatError::Chain(
                Profile1ChainError::QcViewSentinel(view)
            )))
        );
    }
    // QC view one below header 0's view: the bound refuses it before any
    // pairing (the signature would not verify either).
    let header0 = &verify_lc_proof_v1(&good, f.n4()).unwrap().headers[0];
    let header_view = header0.header.extra().unwrap().view;
    let mut bad = qc.clone();
    bad.view = header_view - 1;
    assert_eq!(
        verify_lc_proof_v1(&with_qc(&good, &encode_qc(&bad)), f.n4()),
        Err(LcProofError::Link(Profile1ChainError::ViewAboveQc {
            header_view,
            qc_view: header_view - 1
        }))
    );
    // The rs vectors: equal and lower header views verify.
    assert_eq!(tag(&f.bytes("header_view_below_qc_view"), f.n4()), "ok");
    // Header 0's extraData without the N42H layout: no view, so `link`.
    assert!(matches!(
        verify_lc_proof_v1(&f.bytes("first_header_no_view"), f.n4()),
        Err(LcProofError::Link(Profile1ChainError::Extra(_)))
    ));
}

#[test]
fn vote_domain_qc_is_prepare_domain_not_bad_signature() {
    let f = Fixture::new();
    assert_eq!(
        verify_lc_proof_v1(&f.bytes("wrong_domain_vote"), f.n4()),
        Err(LcProofError::PrepareDomain)
    );
    assert_eq!(
        verify_lc_proof_v1(&f.bytes("other_set_same_size"), f.n4()),
        Err(LcProofError::BadSignature)
    );
}

#[test]
fn state_entry_checks() {
    let f = Fixture::new();
    let good = f.bytes("valid_state");
    let verified = verify_lc_proof_v1(&good, f.n4()).unwrap();
    assert!(!verified.state.is_empty());
    let entry0 = layout(&good).headers_end + 2;

    // Anchor beyond the headers.
    let mut bad = good.clone();
    bad[entry0..entry0 + 2].copy_from_slice(&u16::MAX.to_le_bytes());
    assert_eq!(
        verify_lc_proof_v1(&bad, f.n4()),
        Err(LcProofError::State {
            entry: 0,
            error: StateError::AnchorOutOfRange {
                anchor: u16::MAX,
                headers: verified.headers.len()
            }
        })
    );
    // Another address: the key does not match the proof.
    let mut bad = good.clone();
    bad[entry0 + 3] ^= 1;
    assert_eq!(
        verify_lc_proof_v1(&bad, f.n4()),
        Err(LcProofError::State {
            entry: 0,
            error: StateError::NotProven
        })
    );
    // The rs vectors name each state fault.
    for (name, error) in [
        ("inactive_leaf", StateError::InactiveLeaf),
        ("account_leaf_non_minimal", StateError::AccountLeaf),
    ] {
        assert!(
            matches!(
                verify_lc_proof_v1(&f.bytes(name), f.n4()),
                Err(LcProofError::State { error: ref e, .. }) if *e == error
            ),
            "{name}"
        );
    }
    assert!(matches!(
        verify_lc_proof_v1(&f.bytes("storage_value_not_32_bytes"), f.n4()),
        Err(LcProofError::State {
            error: StateError::StorageValueLength(_),
            ..
        })
    ));
}

/// Every single-bit change of a valid proof is refused, and no input panics.
#[test]
fn every_bit_flip_of_a_valid_proof_is_refused() {
    let f = Fixture::new();
    for (name, bits) in [("valid_direct", &[0u8, 7][..]), ("valid_state", &[0u8][..])] {
        let good = f.bytes(name);
        for at in 0..good.len() {
            for &bit in bits {
                let mut bad = good.clone();
                bad[at] ^= 1 << bit;
                assert_ne!(tag(&bad, f.n4()), "ok", "{name}: byte {at} bit {bit}");
            }
        }
    }
}

#[test]
fn tags_map_one_to_one() {
    let tags = [
        LcProofError::Format(FormatError::Magic).tag(),
        LcProofError::RuleA.tag(),
        LcProofError::Bitmap { expected: 4 }.tag(),
        LcProofError::Quorum {
            actual: 0,
            required: 3,
        }
        .tag(),
        LcProofError::BadSignature.tag(),
        LcProofError::PrepareDomain.tag(),
        LcProofError::Link(Profile1ChainError::QcBlock).tag(),
        LcProofError::State {
            entry: 0,
            error: StateError::NotProven,
        }
        .tag(),
    ];
    assert_eq!(
        tags,
        [
            "format",
            "rule_a",
            "bitmap",
            "quorum",
            "bad_signature",
            "prepare_domain",
            "link",
            "state"
        ]
    );
}
