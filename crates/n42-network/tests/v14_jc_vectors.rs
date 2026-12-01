//! n42-rs's v1.4 join-certificate amendment (`docs/V14_SPEC_DRAFT.md`, rs
//! branch `docs/v14-jc-amend` fc80d6a48, schema `n42-v14-draft-vectors-3`;
//! `fixtures/v14-jc/v14_draft_vectors.json` is a byte-exact copy of
//! `crates/n42/h2-wire/testdata/v14_draft_vectors.json` there).
//!
//! The view report's kind 4, the JC, is written here from the amendment's
//! text: the grouped `jc_ssz` decode with its canonical rules, AggregateVerify
//! over `(pk_i, base(4, view_i))` with the keys of one view summed, and
//! check 5 as `min(view_i) >= v_m`. Kinds 1-3 still run through the node's
//! library. Every entry's expected accept/refuse is recomputed, and every
//! entry the amendment did not touch must equal schema 1 byte for byte.

use alloy_primitives::{B256, keccak256};
use n42_network::view_report::{self, REPORT_FIXED, ViewReport};
use n42_primitives::bls::AggregateSignature;
use n42_primitives::consensus::H2V4ChainIdentity;
use n42_primitives::{BlsPublicKey, BlsSignature};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// SHA-256 of the vector file at fc80d6a48.
const VECTORS_SHA256: &str = "fd29e27de6e815491b40eec1a6462df9766b6295948c4fbda016803b56fa2a01";
const VECTORS: &str = include_str!("fixtures/v14-jc/v14_draft_vectors.json");
/// Schema 1, which the amendment extends.
const SCHEMA1: &str = include_str!("fixtures/v14-draft/v14_draft_vectors.json");

/// The amendment's response cap at 4,096 validators.
const JC_REPORT_CAP: usize = 16_636;
const JC_KIND: u8 = 4;
/// The Timeout phase byte of `base(phase, view)`.
const TIMEOUT_PHASE: u8 = 4;

fn vectors() -> Value {
    assert_eq!(
        hex::encode(Sha256::digest(VECTORS.as_bytes())),
        VECTORS_SHA256
    );
    let v: Value = serde_json::from_str(VECTORS).unwrap();
    assert_eq!(v["schema"], "n42-v14-draft-vectors-3");
    v
}

fn bytes(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    hex::decode(text.strip_prefix("0x").unwrap_or(text)).unwrap()
}

fn hash(value: &Value) -> B256 {
    B256::from_slice(&bytes(value))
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
        genesis_hash: hash(&v["genesis_hash"]),
    }
}

fn pubkeys(v: &Value) -> Vec<BlsPublicKey> {
    v["pubkeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pk| BlsPublicKey::from_bytes(&bytes(pk).try_into().unwrap()).unwrap())
        .collect()
}

/// `base(phase, view)`, the 56-byte H2-v4 domain.
fn base(identity: H2V4ChainIdentity, phase: u8, view: u64) -> Vec<u8> {
    let mut out = b"N42H2V4".to_vec();
    out.push(phase);
    out.extend_from_slice(&identity.chain_id.to_le_bytes());
    out.extend_from_slice(identity.genesis_hash.as_slice());
    out.extend_from_slice(&view.to_le_bytes());
    out
}

fn validator_set(keys: &[BlsPublicKey]) -> n42_consensus::ValidatorSet {
    let infos: Vec<n42_chainspec::ValidatorInfo> = keys
        .iter()
        .map(|key| n42_chainspec::ValidatorInfo {
            address: Default::default(),
            bls_public_key: key.clone(),
            p2p_peer_id: None,
        })
        .collect();
    n42_consensus::ValidatorSet::new(&infos, 1)
}

/// A decoded JC: its groups `(view, signers)` and the aggregate.
#[derive(Debug)]
struct JoinCertificate {
    groups: Vec<(u64, Vec<u16>)>,
    aggregate: [u8; 96],
}

impl JoinCertificate {
    /// `JC.view = min(view_i) - 1`.
    fn view(&self) -> u64 {
        self.groups[0].0 - 1
    }
}

/// `jc_ssz`, canonical, against a set of `n` members.
fn decode_jc(cert: &[u8], n: usize) -> Result<JoinCertificate, &'static str> {
    let f = (n - 1) / 3;
    let mut at = 0usize;
    let mut take = |len: usize| -> Result<&[u8], &'static str> {
        let out = cert.get(at..at + len).ok_or("truncated")?;
        at += len;
        Ok(out)
    };
    let g = u16::from_le_bytes(take(2)?.try_into().unwrap());
    if g == 0 {
        return Err("no group");
    }
    let mut groups: Vec<(u64, Vec<u16>)> = Vec::with_capacity(g as usize);
    let mut seen = std::collections::BTreeSet::new();
    let mut entries = 0usize;
    for _ in 0..g {
        let view = u64::from_le_bytes(take(8)?.try_into().unwrap());
        if view == 0 {
            return Err("view zero");
        }
        if groups.last().is_some_and(|(last, _)| *last >= view) {
            return Err("views not ascending");
        }
        let count = u16::from_le_bytes(take(2)?.try_into().unwrap());
        if count == 0 {
            return Err("empty group");
        }
        let mut signers = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let signer = u16::from_le_bytes(take(2)?.try_into().unwrap());
            if signer as usize >= n {
                return Err("signer out of range");
            }
            if signers.last().is_some_and(|last| *last >= signer) {
                return Err("signers not ascending");
            }
            if !seen.insert(signer) {
                return Err("duplicate signer");
            }
            signers.push(signer);
        }
        entries += signers.len();
        groups.push((view, signers));
    }
    let aggregate: [u8; 96] = take(96)?.try_into().unwrap();
    if at != cert.len() {
        return Err("trailing bytes");
    }
    if entries != f + 1 {
        return Err("entry count is not f+1");
    }
    Ok(JoinCertificate { groups, aggregate })
}

fn jc_verifies(id: H2V4ChainIdentity, keys: &[BlsPublicKey], jc: &JoinCertificate) -> bool {
    let Ok(aggregate) = BlsSignature::from_bytes(&jc.aggregate) else {
        return false;
    };
    let messages: Vec<Vec<u8>> = jc
        .groups
        .iter()
        .map(|(view, _)| base(id, TIMEOUT_PHASE, *view))
        .collect();
    let groups: Vec<(&[u8], Vec<&BlsPublicKey>)> = jc
        .groups
        .iter()
        .zip(&messages)
        .map(|((_, signers), message)| {
            (
                message.as_slice(),
                signers.iter().map(|s| &keys[*s as usize]).collect(),
            )
        })
        .collect();
    AggregateSignature::verify_h2_v4_multi_message(&groups, &aggregate).is_ok()
}

/// The amendment's view-report check: kind 4 from the text above, kinds 1-3
/// through the node's library. Returns the certificate view or the refusal
/// class.
fn check(
    id: H2V4ChainIdentity,
    keys: &[BlsPublicKey],
    nonce: B256,
    body: &[u8],
) -> Result<u64, String> {
    if body.len() > JC_REPORT_CAP {
        return Err("cap".into());
    }
    if body.len() < REPORT_FIXED || body.get(13) != Some(&JC_KIND) {
        return view_report::check_report(id, &validator_set(keys), None, nonce, body)
            .map(|counted| counted.cert_view)
            .map_err(|refusal| refusal.as_str().into());
    }
    // Check 1: the library's layout rules, under the amendment's cap.
    let cert_len = u32::from_le_bytes(body[46..50].try_into().unwrap()) as usize;
    match body.len().cmp(&(REPORT_FIXED + cert_len)) {
        std::cmp::Ordering::Less => return Err("truncated".into()),
        std::cmp::Ordering::Greater => return Err("trailing".into()),
        std::cmp::Ordering::Equal => {}
    }
    if body[0] != 1 {
        return Err("version".into());
    }
    let report = ViewReport {
        member: u32::from_le_bytes(body[1..5].try_into().unwrap()),
        v_m: u64::from_le_bytes(body[5..13].try_into().unwrap()),
        kind: body[13],
        changes_hash: B256::from_slice(&body[14..46]),
        cert: body[50..50 + cert_len].to_vec(),
        signature: body[50 + cert_len..].try_into().unwrap(),
    };
    // Check 2.
    let key = keys
        .get(report.member as usize)
        .ok_or_else(|| "member".to_owned())?;
    // Check 3.
    let signature = BlsSignature::from_bytes(&report.signature).map_err(|_| "signature")?;
    key.verify_h2_v4_prevalidated(&report.preimage(id, nonce), &signature)
        .map_err(|_| "signature")?;
    // Check 4.
    if report.changes_hash != B256::ZERO {
        return Err("changes".into());
    }
    let jc = decode_jc(&report.cert, keys.len()).map_err(|e| format!("cert decode: {e}"))?;
    if !jc_verifies(id, keys, &jc) {
        return Err("certificate".into());
    }
    // Check 5: cert.view + 1 >= v_m.
    if jc.view() + 1 < report.v_m {
        return Err("bound".into());
    }
    Ok(jc.view())
}

fn reason_class(reason: &str) -> String {
    match reason {
        r if r.contains("above the cap") => "cap".into(),
        r if r.starts_with("version") => "version".into(),
        r if r.contains("truncated") => "truncated".into(),
        r if r.contains("trailing") => "trailing".into(),
        r if r.starts_with("cert_kind") => "kind".into(),
        r if r.contains("changes_hash must be zero") => "changes".into(),
        "JC aggregate" => "certificate".into(),
        r if r.starts_with("JC: ") => {
            let what = &r[4..];
            let what = if what.contains("needs f+1") {
                "entry count is not f+1"
            } else {
                what
            };
            format!("cert decode: {what}")
        }
        r if r.starts_with("cert:") => "cert decode".into(),
        r if r.contains("certificate does not verify") => "certificate".into(),
        r if r.starts_with("bound") => "bound".into(),
        r if r.contains("signature") => "signature".into(),
        other => panic!("unmapped reason {other:?}"),
    }
}

#[test]
fn v14_jc_every_view_report_entry() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let r = &v["item1_view_report"];
    let nonce = hash(&r["nonce"]);
    assert_eq!(nonce, keccak256(b"n42-v14-vector-nonce"));
    let (mut checked, mut jc_entries) = (0, 0);
    for (name, entry) in r.as_object().unwrap() {
        let Some(result) = entry.get("result") else {
            continue;
        };
        checked += 1;
        let body = bytes(&entry["response_body"]);
        let round_nonce = entry.get("checked_against_nonce").map_or(nonce, hash);
        let got = check(id, &keys, round_nonce, &body);
        if body.get(13) == Some(&JC_KIND) {
            jc_entries += 1;
        }
        if result["accept"].as_bool().unwrap() {
            assert_eq!(got, Ok(number(&result["cert_view"])), "{name}");
            if body[13] == JC_KIND {
                // One JC has one encoding: re-encoding the decoded groups
                // gives the same bytes.
                let cert = bytes(&entry["cert"]);
                let jc = decode_jc(&cert, keys.len()).unwrap();
                let mut again = (jc.groups.len() as u16).to_le_bytes().to_vec();
                for (view, signers) in &jc.groups {
                    again.extend_from_slice(&view.to_le_bytes());
                    again.extend_from_slice(&(signers.len() as u16).to_le_bytes());
                    for s in signers {
                        again.extend_from_slice(&s.to_le_bytes());
                    }
                }
                again.extend_from_slice(&jc.aggregate);
                assert_eq!(again, cert, "{name}");
                assert_eq!(cert.len(), 2 + 10 * jc.groups.len() + 2 * 2 + 96);
            }
        } else {
            let want = reason_class(result["reason"].as_str().unwrap());
            assert_eq!(got, Err(want), "{name}: {}", result["reason"]);
        }
    }
    assert_eq!(checked, 30);
    // The nine JC vectors plus `refuse_unknown_kind`, now a kind-4 body.
    assert_eq!(jc_entries, 10);
}

#[test]
fn v14_jc_untouched_entries_equal_schema_1() {
    let new = vectors();
    let old: Value = serde_json::from_str(SCHEMA1).unwrap();
    for key in [
        "chain_id",
        "generator",
        "genesis_hash",
        "item2_proposal_v2",
        "item3_failed_aggregate_cache",
        "key_derivation",
        "pubkeys",
        "set_id",
    ] {
        assert_eq!(new[key], old[key], "{key}");
    }
    let (new1, old1) = (&new["item1_view_report"], &old["item1_view_report"]);
    for (name, entry) in old1.as_object().unwrap() {
        if name == "refuse_unknown_kind" {
            // Same body bytes; only the expected reason moved.
            assert_eq!(
                new1[name]["response_body"], entry["response_body"],
                "{name}"
            );
            continue;
        }
        if name == "refuse_over_cap" {
            // One byte above each schema's cap.
            assert_eq!(bytes(&entry["response_body"]).len(), 1_439);
            assert_eq!(bytes(&new1[name]["response_body"]).len(), JC_REPORT_CAP + 1);
            continue;
        }
        assert_eq!(&new1[name], entry, "{name}");
    }
    assert_eq!(
        new1["refuse_unknown_kind"]["result"]["reason"],
        "JC: empty group"
    );
}

#[test]
fn v14_jc_size_caps() {
    let v = vectors();
    let caps = &v["size_caps_4096_validators"];
    let n = 4096usize;
    let f1 = (n - 1) / 3 + 1;
    assert_eq!(f1, 1366);
    // The largest JC: every entry in its own view.
    let largest = 2 + 10 * f1 + 2 * f1 + 96;
    assert_eq!(largest as u64, number(&caps["jc_bytes"]));
    assert_eq!(largest as u64, number(&caps["cert_cap"]));
    assert_eq!(
        (REPORT_FIXED + largest) as u64,
        number(&caps["response_body_cap"])
    );
    assert_eq!(REPORT_FIXED + largest, JC_REPORT_CAP);
    // A one-view JC at n = 4 is 112 bytes, a two-view one 122.
    assert_eq!(2 + 10 + 2 * 2 + 96, 112);
    assert_eq!(2 + 20 + 2 * 2 + 96, 122);
}
