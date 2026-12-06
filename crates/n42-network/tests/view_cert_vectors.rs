//! The shared `/rpc/view_cert/1/ssz_snappy` vectors (TC-gap rule draft 3),
//! schema `n42-view-cert-vectors-1`. `fixtures/view-cert/view_cert_vectors.json`
//! is a byte-exact copy of n42-rs's
//! `crates/n42/h2-wire/testdata/view_cert_vectors.json` on rs feat/view-cert c8e518694
//! (generator `cargo run -p n42-h2-wire --example view_cert_vectors`).
//!
//! Every case runs through the node's codec (`n42_network::view_cert`):
//! request bodies and request wire (one uncompressed chunk: byte-exact),
//! response bodies (byte-exact: decode, re-encode, and our encoder from the
//! case's fields), rs's response wire decoded by our reader to the same body
//! (snappy output is not compared), the unavailable reply `0x03 0x00`, the
//! caps, every refusal with its check id, the certificate verification
//! (`changes_hash` first on H2-v4, ruling A, then `cert_signature`),
//! `enter()` under the vector rules, and R2's ranking.

use alloy_primitives::B256;
use futures::executor::block_on;
use n42_consensus::LeaderSchedule;
use n42_network::view_cert::{
    self, VIEW_CERT_CAP, VIEW_CERT_REQUEST_LEN, ViewCertBody, ViewCertRefusal, ViewCertRequest,
    ViewCertResponse, decode_request_body, decode_view_cert, encode_request, encode_request_body,
    encode_response, pick_view_cert, verify_view_cert,
};
use n42_network::view_report::{
    EnterRule, REPORT_MAX_QC, REPORT_MAX_TC, ReportCandidate, ReportCertKind,
};
use n42_primitives::BlsPublicKey;
use n42_primitives::consensus::H2V4ChainIdentity;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// SHA-256 of the vector file as published by rs (feat/view-cert c8e518694).
const VECTORS_SHA256: &str = "b66f3ee95130f6770765b68a7117d1549b298a40970e43158dffd444fed8a24e";
const VECTORS: &str = include_str!("fixtures/view-cert/view_cert_vectors.json");

fn vectors() -> Value {
    assert_eq!(
        hex::encode(Sha256::digest(VECTORS.as_bytes())),
        VECTORS_SHA256,
        "the vector file must be rs's bytes, unedited"
    );
    let v: Value = serde_json::from_str(VECTORS).unwrap();
    assert_eq!(v["schema"], "n42-view-cert-vectors-1");
    v
}

fn bytes(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    hex::decode(text.strip_prefix("0x").unwrap_or(text)).unwrap()
}

fn number(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        .unwrap()
}

fn identity(v: &Value) -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: number(&v["chain_id"]),
        genesis_hash: B256::from_slice(&bytes(&v["genesis_hash"])),
    }
}

fn validator_set(v: &Value) -> n42_consensus::ValidatorSet {
    let infos: Vec<n42_chainspec::ValidatorInfo> = v["pubkeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pk| n42_chainspec::ValidatorInfo {
            address: Default::default(),
            bls_public_key: BlsPublicKey::from_bytes(&bytes(pk).try_into().unwrap()).unwrap(),
            p2p_peer_id: None,
        })
        .collect();
    n42_consensus::ValidatorSet::new(&infos, 1)
}

/// `rules`: tenure 8 with rotation on timeout, epoch length 200.
fn rule(v: &Value) -> EnterRule {
    let rules = &v["rules"];
    assert_eq!(rules["rotate_on_timeout"], true);
    EnterRule {
        schedule: LeaderSchedule {
            tenure: number(&rules["leader_tenure"]),
            rotate_on_timeout_from: Some(0),
        },
        epoch_length: number(&rules["epoch_length"]),
    }
}

#[test]
fn caps_match() {
    let v = vectors();
    let caps = &v["caps"];
    assert_eq!(
        number(&caps["request_body"]) as usize,
        VIEW_CERT_REQUEST_LEN
    );
    assert_eq!(number(&caps["response_body"]) as usize, VIEW_CERT_CAP);
    assert_eq!(number(&caps["qc_bytes_4096"]) as usize, REPORT_MAX_QC);
    assert_eq!(number(&caps["tc_bytes_4096"]) as usize, REPORT_MAX_TC);
}

#[test]
fn requests() {
    let v = vectors();
    let cases = v["requests"].as_object().unwrap();
    assert!(cases.len() >= 6);
    for (name, case) in cases {
        let result = &case["result"];
        let accept = result["accept"].as_bool().unwrap();
        if let Some(body) = case.get("body") {
            let body = bytes(body);
            match decode_request_body(&body) {
                Ok(request) => {
                    assert!(accept, "{name}: we accept, the file refuses");
                    let view = number(&case["view"]);
                    assert_eq!(request, ViewCertRequest(view), "{name}");
                    assert_eq!(encode_request_body(&request).as_slice(), body, "{name}");
                }
                Err(refusal) => {
                    assert!(!accept, "{name}: we refuse ({refusal}), the file accepts");
                    assert_eq!(refusal.check_id(), result["check"], "{name}");
                }
            }
        }
        if let Some(wire) = case.get("wire") {
            let wire = bytes(wire);
            let read = block_on(view_cert::read_request(&mut futures::io::Cursor::new(
                wire.clone(),
            )));
            if accept {
                let request = read.unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(request, ViewCertRequest(number(&case["view"])), "{name}");
                // A request is one uncompressed chunk: the same everywhere.
                assert_eq!(
                    encode_request(&request).unwrap(),
                    wire,
                    "{name}: request wire"
                );
            } else {
                let error = read.expect_err(name);
                assert_eq!(result["check"], "over_cap", "{name}");
                assert!(
                    error.to_string().contains("exceeds decoded size limit"),
                    "{name}: refused on the declared length, got {error}"
                );
            }
        }
    }
}

#[test]
fn responses() {
    let v = vectors();
    let identity = identity(&v);
    let set = validator_set(&v);
    let rule = rule(&v);
    let cases = v["responses"].as_object().unwrap();
    let mut checked = 0;
    for (name, case) in cases {
        let result = &case["result"];
        if result.get("unavailable").is_some() {
            assert_eq!(result["unavailable"], true);
            let wire = bytes(&case["wire"]);
            assert_eq!(
                encode_response(&ViewCertResponse::Unavailable).unwrap(),
                wire,
                "{name}: unavailable wire"
            );
            let read = block_on(view_cert::read_response(&mut futures::io::Cursor::new(
                wire,
            )));
            assert_eq!(read.unwrap(), ViewCertResponse::Unavailable, "{name}");
            // The reader decides on the code byte alone.
            let read = block_on(view_cert::read_response(&mut futures::io::Cursor::new(
                vec![0x03],
            )));
            assert_eq!(
                read.unwrap(),
                ViewCertResponse::Unavailable,
                "{name}: code only"
            );
            checked += 1;
            continue;
        }
        let Some(body) = case.get("body").map(bytes) else {
            // A wire-only case: refused on the declared length.
            let wire = bytes(&case["wire"]);
            assert_eq!(result["decode"], false, "{name}");
            assert_eq!(result["check"], "over_cap", "{name}");
            let error = block_on(view_cert::read_response(&mut futures::io::Cursor::new(
                wire,
            )))
            .expect_err(name);
            assert!(
                error.to_string().contains("exceeds decoded size limit"),
                "{name}: refused on the declared length, got {error}"
            );
            checked += 1;
            continue;
        };
        let decode = result["decode"].as_bool().unwrap();
        let decoded = ViewCertBody::decode(&body).and_then(|parsed| {
            let cert = decode_view_cert(&parsed)?;
            Ok((parsed, cert))
        });
        let (parsed, cert) = match decoded {
            Ok(ok) => ok,
            Err(refusal) => {
                assert!(
                    !decode,
                    "{name}: we refuse ({}), the file decodes",
                    refusal.check_id()
                );
                assert_eq!(refusal.check_id(), result["check"], "{name}");
                checked += 1;
                continue;
            }
        };
        assert!(
            decode,
            "{name}: we decode, the file refuses ({})",
            result["check"]
        );
        // The body is the byte-exact contract.
        assert_eq!(parsed.encode(), body, "{name}: re-encoded body");
        let fields = ViewCertBody {
            kind: number(&case["cert_kind"]) as u8,
            changes_hash: B256::from_slice(&bytes(&case["changes_hash"])),
            cert: bytes(&case["cert"]),
        };
        assert_eq!(fields.encode(), body, "{name}: body from the case's fields");
        assert_eq!(cert.view(), number(&case["cert_view"]), "{name}");
        // rs's wire decodes to the same body (its snappy bytes are not
        // compared); ours decodes to it too.
        for wire in [
            case.get("wire").map(bytes),
            Some(encode_response(&ViewCertResponse::Cert(parsed.clone())).unwrap()),
        ]
        .into_iter()
        .flatten()
        {
            let read = block_on(view_cert::read_response(&mut futures::io::Cursor::new(
                wire,
            )));
            assert_eq!(
                read.unwrap_or_else(|e| panic!("{name}: {e}")),
                ViewCertResponse::Cert(parsed.clone()),
                "{name}: wire"
            );
        }
        let verify = result["verify"].as_bool().unwrap();
        match verify_view_cert(identity, &set, &cert) {
            Ok(()) => assert!(verify, "{name}: we verify, the file refuses"),
            Err(refusal) => {
                assert!(
                    !verify,
                    "{name}: we refuse ({}), the file verifies",
                    refusal.check_id()
                );
                assert!(
                    matches!(
                        refusal,
                        ViewCertRefusal::Signature | ViewCertRefusal::Changes
                    ),
                    "{name}: {refusal:?}"
                );
                assert_eq!(refusal.check_id(), result["check"], "{name}");
            }
        }
        if let Some(enter) = result.get("enter") {
            assert_eq!(cert.enter(rule), number(enter), "{name}: enter");
        }
        checked += 1;
    }
    assert_eq!(checked, cases.len());
    assert!(checked >= 19);
}

fn kind(value: &Value) -> ReportCertKind {
    ReportCertKind::from_u8(number(value) as u8).unwrap()
}

/// Stand-in certificate bytes naming the kind and view.
fn tag(kind: ReportCertKind, view: u64) -> Vec<u8> {
    let mut out = vec![kind as u8];
    out.extend_from_slice(&view.to_le_bytes());
    out
}

#[test]
fn enter_ranking() {
    let v = vectors();
    let rule = rule(&v);
    let cases = v["enter_ranking"].as_array().unwrap();
    assert!(cases.len() >= 8);
    for case in cases {
        let note = case["note"].as_str().unwrap();
        let held: Vec<ReportCandidate> = case["held"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cert| {
                let kind = kind(&cert["cert_kind"]);
                let view = number(&cert["cert_view"]);
                let enter = rule.enter(kind, view);
                assert_eq!(enter, number(&cert["enter"]), "{note}: enter");
                ReportCandidate {
                    kind,
                    view,
                    enter,
                    changes_hash: B256::ZERO,
                    // Any certificate bytes: the ranking does not read them.
                    cert: tag(kind, view),
                }
            })
            .collect();
        let request_view = number(&case["request_view"]);
        let answer = view_cert::answer_view_cert(request_view, pick_view_cert(held));
        match (&case["answer"], answer) {
            (Value::String(text), ViewCertResponse::Unavailable) => {
                assert_eq!(text, "RESOURCE_UNAVAILABLE", "{note}");
            }
            (Value::Object(expected), ViewCertResponse::Cert(body)) => {
                let expected_kind = kind(&expected["cert_kind"]);
                assert_eq!(body.kind, expected_kind as u8, "{note}");
                assert_eq!(
                    body.cert,
                    tag(expected_kind, number(&expected["cert_view"])),
                    "{note}"
                );
            }
            (expected, got) => panic!("{note}: expected {expected}, got {got:?}"),
        }
    }
}
