//! n42-rs's v1.4 spec draft vectors (`docs/V14_SPEC_DRAFT.md`), checked
//! with this node's own H2 codec, H2-v4 domains and BLS. Written for schema
//! `n42-v14-draft-vectors-1` (rs f9a59cc6e); since ruling A it reads the
//! current file, `fixtures/v14-jc/v14_draft_vectors.json` (schema 5, rs
//! feat/view-cert c8e518694), whose items 2 and 3, keys and set id equal
//! schema 1's. Its JC entries (kind 4) and the JC caps are checked by
//! `v14_jc_vectors`.
//!
//! V14-1's view report runs through the node's own library
//! (`n42_network::view_report`: body layout, preimage and checks 1-5 through
//! the engine's certificate verification). The draft's other new pieces (the
//! ProposalV2 preimage and kind-8 payload, the failed-aggregate cache key) are
//! written here from the draft's text, and every vector's expected
//! accept/refuse is recomputed by them, so a mismatch shows where two readings
//! of the text differ.

use alloy_primitives::{B256, keccak256};
use n42_network::h2_bridge::quorum_certificate_from_h2;
use n42_network::h2_wire::{
    H2Message, H2QuorumCertificate, H2TimeoutCertificate, decode_h2_qc, decode_h2_tc,
    decode_message, encode_h2_qc, encode_h2_tc, encode_message,
};
use n42_network::view_report::{
    self, EnterRule, REPORT_CAP, REPORT_FIXED, REPORT_MAX_TC, ReportRefusal, ViewReport,
};
use n42_primitives::bls::AggregateSignature;
use n42_primitives::consensus::{
    H2V4ChainIdentity, h2_v4_commit_signing_message, h2_v4_proposal_signing_message,
    h2_v4_vote_signing_message,
};
use n42_primitives::{BlsPublicKey, BlsSecretKey, BlsSignature};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// SHA-256 of the vector file at rs c8e518694.
const VECTORS_SHA256: &str = "2619aac979419f89f918d56e6e6099863c81007a43c77b2363407219c53abeaf";
const VECTORS: &str = include_str!("fixtures/v14-jc/v14_draft_vectors.json");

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

fn signature(value: &Value) -> BlsSignature {
    BlsSignature::from_bytes(&bytes(value).try_into().unwrap()).unwrap()
}

fn secret(i: u8) -> BlsSecretKey {
    let mut ikm = b"n42-v14-vector-key".to_vec();
    ikm.push(i);
    BlsSecretKey::key_gen(&keccak256(&ikm).0).unwrap()
}

/// `base(phase, view)`, the 56-byte H2-v4 domain, for the draft's new phases.
fn base(identity: H2V4ChainIdentity, phase: u8, view: u64) -> Vec<u8> {
    let mut out = b"N42H2V4".to_vec();
    out.push(phase);
    out.extend_from_slice(&identity.chain_id.to_le_bytes());
    out.extend_from_slice(identity.genesis_hash.as_slice());
    out.extend_from_slice(&view.to_le_bytes());
    out
}

/// gov5 bitmap: u16 LE count, then LSB-first bits.
fn signers(bitmap: &[u8]) -> Vec<usize> {
    let count = u16::from_le_bytes([bitmap[0], bitmap[1]]) as usize;
    (0..count)
        .filter(|i| bitmap[2 + i / 8] >> (i % 8) & 1 == 1)
        .collect()
}

fn aggregate_verifies(
    keys: &[BlsPublicKey],
    message: &[u8],
    aggregate: &[u8],
    bitmap: &[u8],
) -> bool {
    let Ok(raw) = <[u8; 96]>::try_from(aggregate) else {
        return false;
    };
    let Ok(aggregate) = BlsSignature::from_bytes(&raw) else {
        return false;
    };
    if bitmap.is_empty() {
        return false;
    }
    let indices = signers(bitmap);
    if indices.iter().any(|&i| i >= keys.len()) {
        return false;
    }
    let signer_keys: Vec<&BlsPublicKey> = indices.into_iter().map(|i| &keys[i]).collect();
    AggregateSignature::verify_h2_v4_aggregate(message, &aggregate, &signer_keys).is_ok()
}

fn vote_qc_verifies(
    id: H2V4ChainIdentity,
    keys: &[BlsPublicKey],
    qc: &H2QuorumCertificate,
) -> bool {
    aggregate_verifies(
        keys,
        &h2_v4_vote_signing_message(id, qc.view, qc.block_hash),
        &qc.aggregate_signature,
        &qc.signers_bitmap,
    )
}

fn commit_qc_verifies(
    id: H2V4ChainIdentity,
    keys: &[BlsPublicKey],
    qc: &H2QuorumCertificate,
    changes: B256,
) -> bool {
    qc.view > 0
        && aggregate_verifies(
            keys,
            &h2_v4_commit_signing_message(id, qc.view, qc.block_hash, changes),
            &qc.aggregate_signature,
            &qc.signers_bitmap,
        )
}

/// Decodes a QC with the node's codec and checks it re-encodes to the same bytes.
fn qc(value: &Value) -> H2QuorumCertificate {
    let raw = bytes(value);
    let qc = decode_h2_qc(&raw).unwrap();
    assert_eq!(encode_h2_qc(&qc).unwrap(), raw);
    qc
}

// ---------------------------------------------------------------- V14-1

/// The validator set of the vectors (n = 4, f = 1), as the engine holds it.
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

/// The requester's checks 1-5 (library code). Returns the certificate's
/// view, or the class of the refusal. The vectors have no "own" index.
fn check_report(
    id: H2V4ChainIdentity,
    keys: &[BlsPublicKey],
    nonce: B256,
    body: &[u8],
) -> Result<u64, &'static str> {
    // Schema 1 predates the tenure amendment: every certificate enters
    // view + 1.
    view_report::check_report(
        id,
        &validator_set(keys),
        None,
        nonce,
        body,
        EnterRule::TENURE_1,
    )
    .map(|counted| counted.cert_view)
    .map_err(|refusal| match refusal {
        // Schema 1 names one class for every aggregate failure.
        ReportRefusal::QcAggregate | ReportRefusal::TcHighQc | ReportRefusal::TcAggregate => {
            "certificate"
        }
        ReportRefusal::Jc(_) => refusal.check_id(),
        other => other.as_str(),
    })
}

/// Maps the generator's refusal reason to the class `check_report` returns.
fn reason_class(reason: &str) -> &'static str {
    match reason {
        r if r.contains("above the cap") => "cap",
        r if r.starts_with("version") => "version",
        r if r.contains("truncated") => "truncated",
        r if r.contains("trailing") => "trailing",
        r if r.starts_with("cert_kind") => "kind",
        r if r.contains("changes_hash must be zero") => "changes",
        r if r.starts_with("cert:") => "cert decode",
        r if r.contains("certificate does not verify") || r == "TC HighQC" => "certificate",
        r if r.starts_with("bound") => "bound",
        r if r.contains("signature") => "signature",
        other => panic!("unmapped reason {other:?}"),
    }
}

#[test]
fn keys_set_id_and_caps() {
    let v = vectors();
    assert_eq!(
        identity(&v).genesis_hash,
        keccak256(b"n42-v14-vector-genesis")
    );
    let keys = pubkeys(&v);
    for (i, pk) in keys.iter().enumerate() {
        assert_eq!(
            secret(i as u8).public_key().to_bytes(),
            pk.to_bytes(),
            "pk_{i}"
        );
    }
    let concat: Vec<u8> = keys.iter().flat_map(|pk| pk.to_bytes()).collect();
    assert_eq!(keccak256(&concat), hash(&v["set_id"]));

    // The caps at 4,096 validators, from this node's encoder.
    let caps = &v["size_caps_4096_validators"];
    let mut bitmap = vec![0u8; 2 + 512];
    bitmap[..2].copy_from_slice(&4096u16.to_le_bytes());
    bitmap[2..].fill(0xff);
    let full_qc = H2QuorumCertificate {
        view: u64::MAX,
        block_hash: B256::repeat_byte(1),
        aggregate_signature: vec![0; 96],
        signers_bitmap: bitmap.clone(),
    };
    let qc_len = encode_h2_qc(&full_qc).unwrap().len();
    let tc_len = encode_h2_tc(&H2TimeoutCertificate {
        view: u64::MAX,
        aggregate_signature: vec![0; 96],
        signers_bitmap: bitmap,
        high_qc: full_qc,
    })
    .unwrap()
    .len();
    assert_eq!(qc_len as u64, number(&caps["qc_bytes"]));
    assert_eq!(tc_len as u64, number(&caps["tc_bytes"]));
    // Schema 1's cert and body caps were the TC's; the JC amendment raised
    // them to the JC's (`v14_jc_vectors::v14_jc_size_caps`).
    assert_eq!(REPORT_MAX_TC, tc_len);
    assert!(REPORT_CAP > REPORT_FIXED + tc_len);
    assert_eq!(number(&caps["request_body"]), 32);
}

#[test]
fn v14_1_every_view_report_entry() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let r = &v["item1_view_report"];
    let nonce = hash(&r["nonce"]);
    assert_eq!(nonce, keccak256(b"n42-v14-vector-nonce"));
    assert_eq!(
        hash(&r["wrong_nonce"]),
        keccak256(b"n42-v14-vector-other-nonce")
    );
    let (mut checked, mut non_jc) = (0, 0);
    for (name, entry) in r.as_object().unwrap() {
        let Some(result) = entry.get("result") else {
            continue;
        };
        checked += 1;
        let body = bytes(&entry["response_body"]);
        let round_nonce = entry.get("checked_against_nonce").map_or(nonce, hash);
        let got = check_report(id, &keys, round_nonce, &body);
        // Kind 4 is the JC since the amendment: those entries (and
        // `refuse_unknown_kind`, schema 1's kind-4 body, now a JC that
        // fails its decode) are checked by `v14_jc_vectors`.
        if body.get(13) == Some(&4) {
            if name == "refuse_unknown_kind" {
                assert_eq!(got, Err("jc_empty_group"), "{name}");
            }
            continue;
        }
        non_jc += 1;
        if result["accept"].as_bool().unwrap() {
            assert_eq!(got, Ok(number(&result["cert_view"])), "{name}");
            // The body's fields and the preimage equal the entry's.
            let report = ViewReport::decode(&body).unwrap();
            assert_eq!(u64::from(report.member), number(&entry["member"]), "{name}");
            assert_eq!(report.v_m, number(&entry["v_m"]), "{name}");
            assert_eq!(
                u64::from(report.kind),
                number(&entry["cert_kind"]),
                "{name}"
            );
            assert_eq!(report.changes_hash, hash(&entry["changes_hash"]), "{name}");
            assert_eq!(report.cert, bytes(&entry["cert"]), "{name}");
            assert_eq!(
                report.signature.to_vec(),
                bytes(&entry["signature"]),
                "{name}"
            );
            let preimage = report.preimage(id, nonce).to_vec();
            assert_eq!(preimage.len(), 130, "{name}");
            // The body re-encodes byte for byte.
            assert_eq!(report.encode(), body, "{name}");
            assert_eq!(preimage, bytes(&entry["preimage"]), "{name}");
            // Certificates re-encode byte for byte.
            match report.kind {
                3 => assert_eq!(
                    encode_h2_tc(&decode_h2_tc(&report.cert).unwrap()).unwrap(),
                    report.cert
                ),
                _ => {
                    qc(&entry["cert"]);
                }
            }
        } else {
            let want = reason_class(result["reason"].as_str().unwrap());
            assert_eq!(got, Err(want), "{name}: {}", result["reason"]);
        }
    }
    assert_eq!(checked, 34);
    // Schema 1's twenty, less `accept_commit_qc_with_changes_hash` (gone
    // with ruling A) and `refuse_unknown_kind` (now kind 4), plus
    // `refuse_unknown_kind_5`, `refuse_tc_view_0` and ruling A's
    // `refuse_commit_qc_nonzero_changes_hash_v4` and
    // `refuse_tc_vote_high_qc_nonzero_changes_hash_v4`.
    assert_eq!(non_jc, 22);
}

// ---------------------------------------------------------------- V14-2

/// Splits a kind-8 message into its kind-1 proposal (decoded with this node's
/// codec) and `justify_changes_hash`. A v1.3 decoder refuses kind 8.
fn decode_kind8(wire: &[u8]) -> (n42_network::h2_wire::H2Proposal, B256) {
    assert!(
        decode_message(wire).is_err(),
        "a v1.3 decoder must refuse kind 8"
    );
    assert_eq!(wire[0], 8);
    let len = u32::from_le_bytes(wire[1..5].try_into().unwrap()) as usize;
    let payload = &wire[5..];
    assert_eq!(payload.len(), len);
    let (kind1, tail) = payload.split_at(payload.len() - 36);
    assert_eq!(u32::from_le_bytes(tail[..4].try_into().unwrap()), 32);
    let mut envelope = vec![1u8];
    envelope.extend_from_slice(&(kind1.len() as u32).to_le_bytes());
    envelope.extend_from_slice(kind1);
    let H2Message::Proposal(proposal) = decode_message(&envelope).unwrap() else {
        panic!("not a proposal");
    };
    assert_eq!(
        encode_message(&H2Message::Proposal(proposal.clone())).unwrap(),
        envelope
    );
    (proposal, B256::from_slice(&tail[4..]))
}

#[allow(clippy::too_many_arguments)]
fn v2_preimage(
    id: H2V4ChainIdentity,
    view: u64,
    epoch: u64,
    block: B256,
    changes: B256,
    justify: &H2QuorumCertificate,
    justify_changes: B256,
    prepare: Option<&H2QuorumCertificate>,
    tx_root: B256,
) -> Vec<u8> {
    let mut out = base(id, 6, view);
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(block.as_slice());
    out.extend_from_slice(changes.as_slice());
    out.extend_from_slice(&justify.view.to_le_bytes());
    out.extend_from_slice(justify.block_hash.as_slice());
    out.extend_from_slice(justify_changes.as_slice());
    out.extend_from_slice(keccak256(encode_h2_qc(justify).unwrap()).as_slice());
    out.extend_from_slice(
        prepare
            .map_or(B256::ZERO, |qc| keccak256(encode_h2_qc(qc).unwrap()))
            .as_slice(),
    );
    out.extend_from_slice(tx_root.as_slice());
    assert_eq!(out.len(), 296);
    out
}

#[test]
fn v14_2_proposal_v2() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let p = &v["item2_proposal_v2"];
    let view = number(&p["view"]);
    let block = hash(&p["block_hash"]);
    let changes = hash(&p["changes_hash"]);
    let epoch = number(&p["epoch"]);
    assert_eq!(block, keccak256(b"n42-v14-vector-block-12"));
    let a = qc(&p["justify_a"]["ssz"]);
    let b = qc(&p["justify_b"]["ssz"]);
    assert_eq!(a.block_hash, keccak256(b"n42-v14-vector-block-11"));
    assert_eq!(
        (signers(&a.signers_bitmap), signers(&b.signers_bitmap)),
        (vec![0, 1, 2], vec![1, 2, 3])
    );
    assert!(vote_qc_verifies(id, &keys, &a) && vote_qc_verifies(id, &keys, &b));

    let (proposal, justify_changes) = decode_kind8(&bytes(&p["proposal_v2_wire_kind8"]));
    assert_eq!(
        (proposal.view, proposal.block_hash, proposal.proposer),
        (view, block, 3)
    );
    assert_eq!(proposal.justify_qc, a);
    assert_eq!(proposal.prepare_qc, None);
    assert_eq!(
        proposal.tx_root_hash,
        keccak256(b"n42-v14-vector-txroot-12")
    );
    assert_eq!(justify_changes, hash(&p["justify_changes_hash"]));
    assert_eq!(
        proposal.signature.to_bytes().to_vec(),
        bytes(&p["v2_signature"])
    );

    let pre = |justify: &H2QuorumCertificate| {
        v2_preimage(
            id,
            view,
            epoch,
            block,
            changes,
            justify,
            justify_changes,
            None,
            proposal.tx_root_hash,
        )
    };
    assert_eq!(pre(&a), bytes(&p["v2_preimage"]));
    assert_eq!(pre(&b), bytes(&p["swapped_v2_preimage"]));
    let leader = &keys[3];
    assert!(
        leader
            .verify_h2_v4_prevalidated(&pre(&a), &proposal.signature)
            .is_ok()
    );
    assert!(
        leader
            .verify_h2_v4_prevalidated(&pre(&b), &proposal.signature)
            .is_err()
    );

    // v1.3: the node's own proposal_signing_message. The justify is not in it,
    // so the preimage rebuilt from the swapped proposal is the same and the
    // v1.3 signature survives the swap; it does not verify under V2.
    let v13 = h2_v4_proposal_signing_message(id, view, block, changes);
    assert_eq!(v13.to_vec(), bytes(&p["v13_preimage"]));
    assert_eq!(
        v13.to_vec(),
        bytes(&p["v13_preimage_rebuilt_from_swapped_proposal"])
    );
    let v13_sig = signature(&p["v13_signature"]);
    assert_eq!(secret(3).sign_h2_v4(&v13).to_bytes(), v13_sig.to_bytes());
    assert!(leader.verify_h2_v4_prevalidated(&v13, &v13_sig).is_ok());
    assert!(
        leader
            .verify_h2_v4_prevalidated(&pre(&a), &v13_sig)
            .is_err()
    );

    // Profile-2 case: a Commit-domain justify with its changes_hash, epoch 1.
    let c = &p["profile2_commit_justify"];
    let justify = qc(&c["justify"]["ssz"]);
    let c_changes = hash(&c["changes_hash"]);
    let c_justify_changes = hash(&c["justify_changes_hash"]);
    assert_eq!(c_changes, keccak256(b"n42-v14-vector-changes-12"));
    assert_eq!(c_justify_changes, keccak256(b"n42-v14-vector-changes-11"));
    assert!(!vote_qc_verifies(id, &keys, &justify));
    assert!(commit_qc_verifies(id, &keys, &justify, c_justify_changes));
    assert!(!commit_qc_verifies(id, &keys, &justify, B256::ZERO));
    let (proposal2, got_changes) = decode_kind8(&bytes(&c["proposal_v2_wire_kind8"]));
    assert_eq!(got_changes, c_justify_changes);
    assert_eq!(proposal2.justify_qc, justify);
    let pre2 = |jc: B256| {
        v2_preimage(
            id,
            proposal2.view,
            number(&c["epoch"]),
            proposal2.block_hash,
            c_changes,
            &justify,
            jc,
            proposal2.prepare_qc.as_ref(),
            proposal2.tx_root_hash,
        )
    };
    assert_eq!(pre2(c_justify_changes), bytes(&c["v2_preimage"]));
    let sig2 = signature(&c["v2_signature"]);
    assert_eq!(proposal2.signature.to_bytes(), sig2.to_bytes());
    let leader2 = &keys[proposal2.proposer as usize];
    assert!(
        leader2
            .verify_h2_v4_prevalidated(&pre2(c_justify_changes), &sig2)
            .is_ok()
    );
    assert!(
        leader2
            .verify_h2_v4_prevalidated(&pre2(B256::ZERO), &sig2)
            .is_err()
    );
    for (flag, want) in [
        ("justify_vote_domain_ok", false),
        ("justify_commit_domain_ok", true),
        ("justify_commit_domain_wrong_changes_ok", false),
        ("v2_accept", true),
        ("v2_refuse_other_justify_changes_hash", true),
    ] {
        assert_eq!(c[flag].as_bool(), Some(want), "{flag}");
    }
}

// ---------------------------------------------------------------- V14-3

#[test]
fn v14_3_failed_aggregate_cache_keys() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let set_id = hash(&v["set_id"]);
    let key = |qc: &H2QuorumCertificate| {
        let msg = h2_v4_vote_signing_message(id, qc.view, qc.block_hash);
        let mut pre = b"N42V14QCFAIL".to_vec();
        pre.extend_from_slice(set_id.as_slice());
        pre.extend_from_slice(&(msg.len() as u32).to_le_bytes());
        pre.extend_from_slice(&msg);
        pre.extend_from_slice(&qc.aggregate_signature);
        pre.extend_from_slice(&qc.signers_bitmap);
        keccak256(pre)
    };
    let c = &v["item3_failed_aggregate_cache"];
    for name in ["bad", "good_other_bitmap", "good_same_bitmap"] {
        let entry = &c[name];
        let q = qc(&entry["ssz"]);
        assert_eq!(q.view, 20, "{name}");
        assert_eq!(
            q.block_hash,
            keccak256(b"n42-v14-vector-block-20"),
            "{name}"
        );
        assert_eq!(q.signers_bitmap, bytes(&entry["signers_bitmap"]), "{name}");
        assert_eq!(
            vote_qc_verifies(id, &keys, &q),
            entry["aggregate_ok"].as_bool().unwrap(),
            "{name}"
        );
        assert_eq!(key(&q), hash(&entry["cache_key"]), "{name}");
    }
    let p = &v["item2_proposal_v2"];
    for name in ["justify_a", "justify_b"] {
        assert_eq!(
            key(&qc(&p[name]["ssz"])),
            hash(&p[name]["cache_key"]),
            "{name}"
        );
    }
}

/// V14-3 through the node's own verification path: the engine's QC check
/// (`verify_qc_with_profile`, H2-v4 domain) keys a failed check exactly as
/// the vector says, caches only the failure, and a good QC sharing view,
/// block and bitmap with the bad one is not hit.
#[test]
fn v14_3_engine_path_caches_only_the_failure() {
    use n42_consensus::ValidatorSet;
    use n42_consensus::protocol::failed_aggregate_cache::{
        cache_key, canonical_bitmap, process_cache_contains, set_id as node_set_id,
    };
    use n42_consensus::protocol::quorum::{ConsensusSigningProfile, verify_qc_with_profile};

    let v = vectors();
    let id = identity(&v);
    let infos: Vec<n42_chainspec::ValidatorInfo> = pubkeys(&v)
        .into_iter()
        .map(|bls_public_key| n42_chainspec::ValidatorInfo {
            address: Default::default(),
            bls_public_key,
            p2p_peer_id: None,
        })
        .collect();
    let set = ValidatorSet::new(&infos, 1);
    let keys: Vec<[u8; 48]> = infos
        .iter()
        .map(|info| info.bls_public_key.to_bytes())
        .collect();
    let sid = node_set_id(keys.iter().map(|key| key.as_slice()));
    assert_eq!(sid, hash(&v["set_id"]));
    let profile = ConsensusSigningProfile::H2V4(id);
    let c = &v["item3_failed_aggregate_cache"];
    for name in ["bad", "good_other_bitmap", "good_same_bitmap"] {
        let entry = &c[name];
        let wire = qc(&entry["ssz"]);
        let native = quorum_certificate_from_h2(wire.clone()).unwrap();
        let bitmap = canonical_bitmap(native.signers.len(), |i| native.signers[i]);
        assert_eq!(bitmap, wire.signers_bitmap, "{name}");
        let msg = h2_v4_vote_signing_message(id, wire.view, wire.block_hash);
        let key = cache_key(&sid, &msg, &wire.aggregate_signature, &bitmap);
        assert_eq!(key, hash(&entry["cache_key"]), "{name}");
        let ok = entry["aggregate_ok"].as_bool().unwrap();
        for _ in 0..2 {
            assert_eq!(
                verify_qc_with_profile(&native, &set, profile).is_ok(),
                ok,
                "{name}"
            );
        }
        assert_eq!(process_cache_contains(&key), !ok, "{name}");
    }
}

/// V14-3: the bitmap is part of the key. The aggregate of the valid
/// `good_other_bitmap` QC (signers {1,2,3}) presented with bitmap {0,1,2}
/// fails and is cached; the genuine QC, which has the same message and the
/// same aggregate, must still verify on its first and every later check.
/// A key without the bitmap would refuse it from the cache.
#[test]
fn v14_3_a_failure_does_not_refuse_the_same_aggregate_under_another_bitmap() {
    use n42_consensus::ValidatorSet;
    use n42_consensus::protocol::quorum::{ConsensusSigningProfile, verify_qc_with_profile};

    let v = vectors();
    let id = identity(&v);
    let infos: Vec<n42_chainspec::ValidatorInfo> = pubkeys(&v)
        .into_iter()
        .map(|bls_public_key| n42_chainspec::ValidatorInfo {
            address: Default::default(),
            bls_public_key,
            p2p_peer_id: None,
        })
        .collect();
    let set = ValidatorSet::new(&infos, 1);
    let profile = ConsensusSigningProfile::H2V4(id);
    let entry = &v["item3_failed_aggregate_cache"]["good_other_bitmap"];
    let genuine = quorum_certificate_from_h2(qc(&entry["ssz"])).unwrap();
    assert!(genuine.signers[1] && genuine.signers[2] && genuine.signers[3]);
    assert!(!genuine.signers[0]);

    let mut moved = genuine.clone();
    moved.signers.set(0, true);
    moved.signers.set(3, false);
    for _ in 0..2 {
        assert!(verify_qc_with_profile(&moved, &set, profile).is_err());
    }
    for _ in 0..2 {
        assert!(
            verify_qc_with_profile(&genuine, &set, profile).is_ok(),
            "the genuine bitmap is not refused by the other bitmap's failure"
        );
    }
}
