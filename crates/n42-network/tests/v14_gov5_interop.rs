//! V14-1 wire interop with gov5, both directions.
//!
//! - `fixtures/v14-gov5-interop/gov5_view_reports.json` holds replies built by
//!   gov5's own responder (`ConsensusEngine.BuildViewReport`) and framed by
//!   gov5's writers (`p2p.WriteViewReportRequest` / `WriteViewReportResponse`)
//!   at gov5 b7bce74f: one per kind (1-4) and a tenure-8 TC chosen by
//!   maximal `enter()`. n42-26 reads each frame with its own codec, runs its
//!   requester checks 1-5 on it, and re-encodes the body byte for byte.
//! - `fixtures/v14-gov5-interop/n42_26_view_reports.json` holds n42-26's
//!   replies of the same kinds, built by its responder path and framed by its
//!   codec (deterministic: the spec's vector keys and BLS signing).
//!   `n42_26_fixture_is_reproduced` checks that this node still produces those
//!   exact bytes; gov5's `VerifyViewReport` accepted every one of them (the
//!   generator `gov5_view_report_interop_test.go.txt`, `TestN42_26InteropVerify`,
//!   run against gov5 b7bce74f). Set `N42_26_INTEROP_WRITE=1` to rewrite it.

use alloy_primitives::{B256, keccak256};
use futures::executor::block_on;
use n42_chainspec::ValidatorInfo;
use n42_consensus::{JoinCertificate, LeaderSchedule, ValidatorSet};
use n42_network::h2_bridge::{quorum_certificate_to_h2, timeout_certificate_to_h2};
use n42_network::view_report::{
    EnterRule, ReportCandidate, ReportCertKind, ReportRefusal, ViewReport, ViewReportRequest,
    ViewReportResponse, WireJoinCertificate, build_report, check_report, encode_request,
    encode_response, read_request, read_response,
};
use n42_primitives::bls::AggregateSignature;
use n42_primitives::consensus::{
    H2V4ChainIdentity, QuorumCertificate, TimeoutCertificate, h2_v4_commit_signing_message,
    h2_v4_timeout_signing_message, h2_v4_view_report_signing_message, h2_v4_vote_signing_message,
};
use n42_primitives::{BlsPublicKey, BlsSecretKey, BlsSignature};
use serde_json::{Value, json};

const GOV5: &str = include_str!("fixtures/v14-gov5-interop/gov5_view_reports.json");
const N42_26: &str = include_str!("fixtures/v14-gov5-interop/n42_26_view_reports.json");

fn bytes(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    hex::decode(text.strip_prefix("0x").unwrap_or(text)).unwrap()
}

fn hex0x(data: &[u8]) -> String {
    format!("0x{}", hex::encode(data))
}

fn set_of(keys: &[BlsPublicKey]) -> ValidatorSet {
    let infos: Vec<ValidatorInfo> = keys
        .iter()
        .map(|key| ValidatorInfo {
            address: Default::default(),
            bls_public_key: key.clone(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&infos, ((keys.len() - 1) / 3) as u32)
}

fn rule(tenure: u64) -> EnterRule {
    EnterRule {
        schedule: LeaderSchedule {
            tenure,
            rotate_on_timeout_from: (tenure > 1).then_some(0),
        },
        epoch_length: 0,
    }
}

struct Fixture {
    identity: H2V4ChainIdentity,
    set: ValidatorSet,
    nonce: B256,
    v: Value,
}

fn fixture(text: &str) -> Fixture {
    let v: Value = serde_json::from_str(text).unwrap();
    let keys: Vec<BlsPublicKey> = v["pubkeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pk| BlsPublicKey::from_bytes(&bytes(pk).try_into().unwrap()).unwrap())
        .collect();
    Fixture {
        identity: H2V4ChainIdentity {
            chain_id: v["chain_id"].as_u64().unwrap(),
            genesis_hash: B256::from_slice(&bytes(&v["genesis_hash"])),
        },
        set: set_of(&keys),
        nonce: B256::from_slice(&bytes(&v["nonce"])),
        v,
    }
}

#[test]
fn gov5_replies_decode_and_pass_checks_1_to_5() {
    let fx = fixture(GOV5);
    assert!(fx.v["source"].as_str().unwrap().contains("b7bce74f"));
    // gov5's framed request carries the nonce.
    let request = bytes(&fx.v["framed_request"]);
    let read = block_on(read_request(&mut futures::io::Cursor::new(request))).unwrap();
    assert_eq!(read.0, fx.nonce);

    let mut kinds = Vec::new();
    for entry in fx.v["entries"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let body = bytes(&entry["response_body"]);
        // gov5's frame, read by this node's codec, gives gov5's body.
        let framed = bytes(&entry["framed_response"]);
        let read = block_on(read_response(&mut futures::io::Cursor::new(framed))).unwrap();
        assert_eq!(read.0, body, "{name}: frame");
        // Checks 1-5 (this node is member 3, never a responder here).
        let tenure = entry["leader_tenure"].as_u64().unwrap();
        let counted = check_report(fx.identity, &fx.set, Some(3), fx.nonce, &body, rule(tenure))
            .unwrap_or_else(|refusal| panic!("{name}: refused: {refusal}"));
        assert_eq!(
            (
                counted.member,
                counted.kind as u8,
                counted.cert_view,
                counted.enter,
                counted.v_m
            ),
            (
                entry["member"].as_u64().unwrap() as u32,
                entry["cert_kind"].as_u64().unwrap() as u8,
                entry["cert_view"].as_u64().unwrap(),
                entry["enter"].as_u64().unwrap(),
                entry["v_m"].as_u64().unwrap(),
            ),
            "{name}"
        );
        // The body and its certificate re-encode byte for byte.
        let report = ViewReport::decode(&body).unwrap();
        assert_eq!(report.encode(), body, "{name}");
        if counted.kind == ReportCertKind::Jc {
            let jc = WireJoinCertificate::decode(&report.cert, fx.set.len() as usize).unwrap();
            assert_eq!(jc.encode(), report.cert, "{name}");
        }
        // Under another round's nonce the same reply does not count.
        assert_eq!(
            check_report(
                fx.identity,
                &fx.set,
                Some(3),
                B256::repeat_byte(9),
                &body,
                rule(tenure)
            )
            .unwrap_err(),
            ReportRefusal::Signature,
            "{name}"
        );
        kinds.push(counted.kind);
    }
    for kind in [
        ReportCertKind::VoteQc,
        ReportCertKind::CommitQc,
        ReportCertKind::Tc,
        ReportCertKind::Jc,
    ] {
        assert!(kinds.contains(&kind), "gov5 fixture lacks {kind:?}");
    }
    // The tenure-8 TC is refused under tenure 1 (its enter is VAT, not +1).
    let t8 = fx.v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["leader_tenure"] == 8)
        .unwrap();
    assert_eq!(
        check_report(
            fx.identity,
            &fx.set,
            Some(3),
            fx.nonce,
            &bytes(&t8["response_body"]),
            rule(1)
        )
        .unwrap_err(),
        ReportRefusal::Bound
    );
}

// ---------------------------------------------------------------- n42-26 -> gov5

fn secret(i: u8) -> BlsSecretKey {
    let mut ikm = b"n42-v14-vector-key".to_vec();
    ikm.push(i);
    BlsSecretKey::key_gen(&keccak256(&ikm).0).unwrap()
}

fn identity() -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: keccak256(b"n42-v14-vector-genesis"),
    }
}

fn aggregate(message: &[u8], signers: &[u8]) -> BlsSignature {
    let signatures: Vec<BlsSignature> = signers
        .iter()
        .map(|i| secret(*i).sign_h2_v4(message))
        .collect();
    let refs: Vec<&BlsSignature> = signatures.iter().collect();
    AggregateSignature::aggregate(&refs).unwrap()
}

fn bits(signers: &[u8]) -> bitvec::vec::BitVec<u8, bitvec::order::Msb0> {
    (0..4u8).map(|i| signers.contains(&i)).collect()
}

fn vote_qc(view: u64) -> QuorumCertificate {
    let block = keccak256(view.to_le_bytes());
    QuorumCertificate {
        view,
        block_hash: block,
        aggregate_signature: aggregate(
            &h2_v4_vote_signing_message(identity(), view, block),
            &[0, 1, 2],
        ),
        signers: bits(&[0, 1, 2]),
    }
}

fn commit_qc(view: u64) -> QuorumCertificate {
    let block = keccak256(view.to_le_bytes());
    QuorumCertificate {
        view,
        block_hash: block,
        aggregate_signature: aggregate(
            &h2_v4_commit_signing_message(identity(), view, block, B256::ZERO),
            &[1, 2, 3],
        ),
        signers: bits(&[1, 2, 3]),
    }
}

fn tc(view: u64) -> TimeoutCertificate {
    TimeoutCertificate {
        view,
        aggregate_signature: aggregate(
            &h2_v4_timeout_signing_message(identity(), view),
            &[1, 2, 3],
        ),
        signers: bits(&[1, 2, 3]),
        high_qc: vote_qc(view - 1),
    }
}

fn jc(entries: &[(u32, u64)]) -> WireJoinCertificate {
    let signatures: Vec<BlsSignature> = entries
        .iter()
        .map(|(signer, view)| {
            secret(*signer as u8).sign_h2_v4(&h2_v4_timeout_signing_message(identity(), *view))
        })
        .collect();
    let refs: Vec<&BlsSignature> = signatures.iter().collect();
    WireJoinCertificate::from_engine(&JoinCertificate {
        entries: entries.to_vec(),
        aggregate_signature: AggregateSignature::aggregate(&refs).unwrap(),
    })
    .unwrap()
}

/// n42-26's replies: `(name, member, current view, tenure, held candidates)`;
/// the responder picks by maximal `enter()` as in production.
fn n42_26_fixture() -> Value {
    let nonce = keccak256(b"n42-26-v14-interop-nonce");
    let qc = |q: &QuorumCertificate, commit: bool| {
        ReportCandidate::qc(&quorum_certificate_to_h2(q).unwrap(), commit, B256::ZERO).unwrap()
    };
    let tcc = |t: &TimeoutCertificate, tenure: u64| {
        ReportCandidate::tc(
            &timeout_certificate_to_h2(t).unwrap(),
            B256::ZERO,
            rule(tenure),
        )
        .unwrap()
    };
    let cases: Vec<(&str, u32, u64, u64, Vec<ReportCandidate>)> = vec![
        (
            "genesis_qc",
            1,
            0,
            1,
            vec![qc(&QuorumCertificate::genesis(), false)],
        ),
        ("vote_qc", 2, 30, 1, vec![qc(&vote_qc(20), false)]),
        ("commit_qc", 3, 21, 1, vec![qc(&commit_qc(20), true)]),
        (
            "tc",
            1,
            26,
            1,
            vec![qc(&vote_qc(20), false), tcc(&tc(25), 1)],
        ),
        (
            "tc_tenure8_max_enter",
            2,
            48,
            8,
            vec![qc(&vote_qc(41), false), tcc(&tc(40), 8)],
        ),
        (
            "jc",
            3,
            31,
            1,
            vec![
                qc(&vote_qc(20), false),
                ReportCandidate::jc(&jc(&[(1, 31), (3, 33)])),
            ],
        ),
    ];
    let mut entries = Vec::new();
    for (name, member, view, tenure, candidates) in cases {
        let chosen =
            n42_network::view_report::pick_report_certificate(candidates).expect("a certificate");
        let (kind, cert_view, enter) = (chosen.kind, chosen.view, chosen.enter);
        let body = build_report(member, view, chosen, nonce, |v_m, nonce, digest| {
            Some(
                secret(member as u8).sign_h2_v4(&h2_v4_view_report_signing_message(
                    identity(),
                    v_m,
                    nonce,
                    digest,
                )),
            )
        })
        .unwrap();
        let framed = encode_response(&ViewReportResponse(body.clone())).unwrap();
        entries.push(json!({
            "name": name,
            "member": member,
            "cert_kind": kind as u8,
            "cert_view": cert_view,
            "enter": enter,
            "v_m": view.min(enter),
            "leader_tenure": tenure,
            "response_body": hex0x(&body),
            "framed_response": hex0x(&framed),
        }));
    }
    let pubkeys: Vec<String> = (0..4)
        .map(|i| hex0x(&secret(i).public_key().to_bytes()))
        .collect();
    json!({
        "source": "n42-26 build_report + view_report::encode_{request,response}",
        "chain_id": identity().chain_id,
        "genesis_hash": hex0x(identity().genesis_hash.as_slice()),
        "pubkeys": pubkeys,
        "nonce": hex0x(nonce.as_slice()),
        "framed_request": hex0x(&encode_request(&ViewReportRequest(nonce)).unwrap()),
        "entries": entries,
    })
}

#[test]
fn n42_26_fixture_is_reproduced() {
    let built = n42_26_fixture();
    if std::env::var_os("N42_26_INTEROP_WRITE").is_some() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/v14-gov5-interop/n42_26_view_reports.json"
        );
        std::fs::write(path, serde_json::to_string_pretty(&built).unwrap() + "\n").unwrap();
    }
    let committed: Value = serde_json::from_str(N42_26).unwrap();
    assert_eq!(
        built, committed,
        "n42-26's encoder no longer gives the fixture's bytes"
    );
    // And this node accepts its own replies.
    let fx = fixture(N42_26);
    for entry in fx.v["entries"].as_array().unwrap() {
        let tenure = entry["leader_tenure"].as_u64().unwrap();
        let counted = check_report(
            fx.identity,
            &fx.set,
            Some(0),
            fx.nonce,
            &bytes(&entry["response_body"]),
            rule(tenure),
        )
        .unwrap();
        assert_eq!(counted.enter, entry["enter"].as_u64().unwrap());
    }
}
