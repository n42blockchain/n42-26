//! n42-rs's v1.4 join-certificate amendment (`docs/V14_SPEC_DRAFT.md`, rs
//! branch `docs/v14-jc-amend` 958515a15, schema `n42-v14-draft-vectors-5`;
//! `fixtures/v14-jc/v14_draft_vectors.json` is a byte-exact copy of
//! `crates/n42/h2-wire/testdata/v14_draft_vectors.json` there, unchanged at
//! rs main 50dec4f0f).
//!
//! Every entry runs through the node's production requester check
//! (`n42_network::view_report::check_report`): kinds 1-4, the grouped
//! `jc_ssz` decode with its canonical rules, AggregateVerify over
//! `(pk_i, base(4, view_i))`, and check 5 as `enter(cert) >= v_m` under the
//! section's leader rule. A refusal must carry the entry's check id. Each
//! accepted JC is also decoded by an independent reading of the amendment's
//! text below and must re-encode byte for byte through both. The max-enter
//! responder choice is replayed, the view-after-timeout tables are checked
//! against the node's `view_after_tc`, and every entry the amendment did not
//! touch must equal schema 1 byte for byte.

use alloy_primitives::{B256, keccak256};
use n42_consensus::LeaderSchedule;
use n42_network::view_report::{
    self, EnterRule, REPORT_CAP, REPORT_FIXED, ReportRefusal, ViewReport, WireJoinCertificate,
};
use n42_primitives::BlsPublicKey;
use n42_primitives::consensus::H2V4ChainIdentity;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// SHA-256 of the vector file at 958515a15.
const VECTORS_SHA256: &str = "63afa7364cf3591a359bb06c34ef9bc218a63e0e5ef97fb467baee9db2498b20";
const VECTORS: &str = include_str!("fixtures/v14-jc/v14_draft_vectors.json");
/// Schema 1, which the amendment extends.
const SCHEMA1: &str = include_str!("fixtures/v14-draft/v14_draft_vectors.json");

/// The amendment's response cap at 4,096 validators.
const JC_REPORT_CAP: usize = 16_636;
const JC_KIND: u8 = 4;

fn vectors() -> Value {
    assert_eq!(
        hex::encode(Sha256::digest(VECTORS.as_bytes())),
        VECTORS_SHA256
    );
    let v: Value = serde_json::from_str(VECTORS).unwrap();
    assert_eq!(v["schema"], "n42-v14-draft-vectors-5");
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

/// The requester's checks 1-5, all in the node's library
/// (`view_report::check_report`, kinds 1-4, check 5 as `enter >= v_m` under
/// the section's rule). Returns `(cert_view, enter)` or the refusal's check
/// id.
fn check(
    id: H2V4ChainIdentity,
    keys: &[BlsPublicKey],
    nonce: B256,
    body: &[u8],
    schedule: Schedule,
) -> Result<(u64, u64), &'static str> {
    view_report::check_report(id, &validator_set(keys), None, nonce, body, schedule.rule())
        .map(|counted| (counted.cert_view, counted.enter))
        .map_err(ReportRefusal::check_id)
}

/// A refuse entry's `check`: one id, or the sorted set any of which is
/// right.
fn expected_check_ids(result: &Value) -> Vec<String> {
    match &result["check"] {
        Value::String(id) => vec![id.clone()],
        Value::Array(ids) => ids
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect(),
        other => panic!("refuse entry without check id: {other}"),
    }
}

/// Every check id of the spec's table.
const CHECK_IDS: &[&str] = &[
    "over_cap",
    "body_length",
    "version",
    "non_member",
    "signature",
    "unknown_kind",
    "changes_hash",
    "cert_encoding",
    "qc_aggregate",
    "tc_aggregate",
    "tc_high_qc",
    "jc_length",
    "jc_no_group",
    "jc_empty_group",
    "jc_view_order",
    "jc_signer_order",
    "jc_duplicate",
    "jc_count",
    "jc_non_member",
    "jc_view_zero",
    "jc_aggregate",
    "bound",
];

fn assert_refused_by(name: &str, got: Result<(u64, u64), &'static str>, result: &Value) {
    let want = expected_check_ids(result);
    for id in &want {
        assert!(CHECK_IDS.contains(&id.as_str()), "{name}: unknown id {id}");
    }
    match got {
        Err(id) => assert!(
            want.iter().any(|w| w == id),
            "{name}: refused by {id}, expected one of {want:?} ({})",
            result["reason"]
        ),
        Ok(accepted) => panic!("{name}: accepted {accepted:?}, expected one of {want:?}"),
    }
}

/// The leader rules a vector section runs under.
#[derive(Clone, Copy, Debug)]
struct Schedule {
    tenure: u64,
    epoch_length: u64,
    rotate_from: Option<u64>,
}

impl Schedule {
    /// Schema 1's rules: no rotation, so a TC enters view + 1.
    const PLAIN: Self = Self {
        tenure: 1,
        epoch_length: 0,
        rotate_from: None,
    };

    /// The library's rule for this schedule.
    fn rule(&self) -> EnterRule {
        EnterRule {
            schedule: LeaderSchedule {
                tenure: self.tenure,
                rotate_on_timeout_from: self.rotate_from,
            },
            epoch_length: self.epoch_length,
        }
    }

    fn vat(&self, view: u64) -> u64 {
        n42_consensus::view_after_tc(
            view,
            self.tenure,
            self.epoch_length,
            self.rotate_from.is_some_and(|from| view >= from),
        )
    }

    /// `enter(cert)`: QC view + 1, TC view_after_tc(view), JC min(view_i).
    fn enter(&self, kind: u8, view: u64, jc_min: u64) -> u64 {
        match kind {
            1 | 2 => view + 1,
            3 => self.vat(view),
            JC_KIND => jc_min,
            other => panic!("kind {other}"),
        }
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
        let Some(result) = entry.get("result").map(result_of) else {
            continue;
        };
        checked += 1;
        let body = bytes(&entry["response_body"]);
        let round_nonce = entry.get("checked_against_nonce").map_or(nonce, hash);
        let got = check(id, &keys, round_nonce, &body, Schedule::PLAIN);
        if body.get(13) == Some(&JC_KIND) {
            jc_entries += 1;
        }
        if result["accept"].as_bool().unwrap() {
            assert_eq!(
                got.map(|(view, _)| view),
                Ok(number(&result["cert_view"])),
                "{name}"
            );
            assert_eq!(
                ViewReport::decode(&body).unwrap().v_m,
                number(&entry["v_m"]),
                "{name}"
            );
            if body[13] == JC_KIND {
                // One JC has one encoding: re-encoding the decoded groups
                // gives the same bytes.
                let cert = bytes(&entry["cert"]);
                let jc = decode_jc(&cert, keys.len()).unwrap();
                // The library reads the same groups and re-encodes the same
                // bytes.
                let wire = WireJoinCertificate::decode(&cert, keys.len()).unwrap();
                assert_eq!(wire.groups, jc.groups, "{name}");
                assert_eq!(wire.encode(), cert, "{name}");
                assert_eq!(wire.view(), jc.view(), "{name}");
                assert_eq!(jc.view(), number(&result["cert_view"]), "{name}");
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
            assert_refused_by(name, got, &result);
        }
    }
    assert_eq!(checked, 33);
    // The eleven JC vectors plus `refuse_unknown_kind`, now a kind-4 body.
    assert_eq!(jc_entries, 12);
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
        // Schema 5 adds `check` to every refuse result; nothing else moves.
        let mut stripped = new1[name].clone();
        if let Some(result) = stripped.get_mut("result").and_then(Value::as_object_mut) {
            result.remove("check");
        }
        assert_eq!(&stripped, entry, "{name}");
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
    assert_eq!(REPORT_CAP, JC_REPORT_CAP, "the production cap");
    // A one-view JC at n = 4 is 112 bytes, a two-view one 122.
    assert_eq!(2 + 10 + 2 * 2 + 96, 112);
    assert_eq!(2 + 20 + 2 * 2 + 96, 122);
}

/// The tenure-8 section's rules.
fn tenure8(section: &Value) -> Schedule {
    Schedule {
        tenure: number(&section["leader_tenure"]),
        epoch_length: number(&section["epoch_length"]),
        rotate_from: Some(number(&section["rotate_on_timeout_view"])),
    }
}

fn result_of(value: &Value) -> Value {
    // The generator writes some results as Python-style strings.
    match value {
        Value::String(text) => serde_json::from_str(
            &text
                .replace('\'', "\"")
                .replace("True", "true")
                .replace("False", "false"),
        )
        .unwrap(),
        other => other.clone(),
    }
}

#[test]
fn v14_enter_tenure8_view_report_entries() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let section = &v["item1_view_report_tenure8"];
    let schedule = tenure8(section);
    assert_eq!((schedule.tenure, schedule.epoch_length), (8, 200));
    let nonce = hash(&section["nonce"]);
    let mut checked = 0;
    for (name, entry) in section.as_object().unwrap() {
        let Some(result) = entry.get("result").map(result_of) else {
            continue;
        };
        checked += 1;
        let body = bytes(&entry["response_body"]);
        let got = check(id, &keys, nonce, &body, schedule);
        if result["accept"].as_bool().unwrap() {
            assert_eq!(
                got,
                Ok((number(&result["cert_view"]), number(&result["enter"]))),
                "{name}"
            );
            assert_eq!(
                ViewReport::decode(&body).unwrap().v_m,
                number(&entry["v_m"]),
                "{name}"
            );
        } else {
            assert_refused_by(name, got, &result);
        }
    }
    assert_eq!(checked, 7);
    // Under schema 1's rules (no rotation) the rotated TC would be refused:
    // the bound reads view + 1 there.
    let rotated = bytes(&section["accept_tc_rotated"]["response_body"]);
    assert_eq!(
        check(id, &keys, nonce, &rotated, Schedule::PLAIN),
        Err("bound")
    );
}

/// QC > TC > JC on an enter and view tie: fewest pairings first.
fn kind_rank(kind: u64) -> u8 {
    match kind {
        1 | 2 => 3,
        3 => 2,
        4 => 1,
        other => panic!("kind {other}"),
    }
}

#[test]
fn v14_enter_responder_reports_the_max_enter_certificate() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let section = &v["item1_view_report_tenure8"];
    let schedule = tenure8(section);
    let nonce = hash(&section["nonce"]);
    let cases = section["responder"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let name = case["case"].as_str().unwrap();
        let held: Vec<(u64, u64, u64)> = case["held"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let (kind, view) = (number(&c["cert_kind"]), number(&c["view"]));
                // A JC's min(view_i) is view + 1.
                let enter = schedule.enter(kind as u8, view, view + 1);
                assert_eq!(enter, number(&c["enter"]), "{name}: enter of {c}");
                (kind, view, enter)
            })
            .collect();
        let best = *held
            .iter()
            .max_by_key(|(kind, view, enter)| (*enter, *view, kind_rank(*kind)))
            .unwrap();
        let chosen = &case["chosen"];
        assert_eq!(
            best,
            (
                number(&chosen["cert_kind"]),
                number(&chosen["view"]),
                number(&chosen["enter"])
            ),
            "{name}"
        );
        let v_m = number(&case["current_view"]).min(best.2);
        assert_eq!(v_m, number(&case["v_m"]), "{name}");
        assert_eq!(
            schedule.vat(best.2),
            number(&case["floor_if_highest"]),
            "{name}"
        );
        // What the highest-view rule would have picked, and its lower floor.
        let by_view = *held
            .iter()
            .max_by_key(|(kind, view, _)| (*view, kind_rank(*kind)))
            .unwrap();
        let hv = &case["highest_view_choice"];
        assert_eq!(
            (by_view.0, by_view.1),
            (number(&hv["cert_kind"]), number(&hv["view"])),
            "{name}"
        );
        assert_eq!(schedule.vat(by_view.2), number(&hv["floor_if_highest"]));
        // The report the responder sends is accepted with that enter.
        let report = &case["report"];
        let body = bytes(&report["response_body"]);
        assert_eq!(
            check(id, &keys, nonce, &body, schedule),
            Ok((best.1, best.2)),
            "{name}"
        );
        let decoded = ViewReport::decode(&body).unwrap();
        assert_eq!(decoded.v_m, v_m, "{name}");
        assert_eq!(u64::from(decoded.kind), best.0, "{name}");
    }
}

#[test]
fn v14_view_after_timeout_tables_match_this_node() {
    let v = vectors();
    let vat = &v["view_after_timeout"];
    let mut rows = 0;
    for row in vat["standard_10_4"].as_array().unwrap() {
        let r = row.as_array().unwrap();
        let (t, tenure, epoch) = (number(&r[0]), number(&r[1]), number(&r[2]));
        let rotate = r[3].as_bool().unwrap();
        assert_eq!(
            n42_consensus::view_after_tc(t, tenure, epoch, rotate),
            number(&r[4]),
            "{row}"
        );
        rows += 1;
    }
    for (table, tenure, epoch) in [("tenure1", 1, 0), ("tenure8_epoch200", 8, 200)] {
        for row in vat[table].as_array().unwrap() {
            let r = row.as_array().unwrap();
            assert_eq!(
                n42_consensus::view_after_tc(number(&r[0]), tenure, epoch, true),
                number(&r[1]),
                "{table} {row}"
            );
            rows += 1;
        }
    }
    assert_eq!(rows, 16 + 10 + 50);
}
