//! n42-rs's v1.4 spec draft vectors (`docs/V14_SPEC_DRAFT.md`, rs branch
//! `docs/v14-spec-draft` d8592225d; `fixtures/v14-draft/v14_draft_vectors.json`
//! is a byte-exact copy of `crates/n42/h2-wire/testdata/v14_draft_vectors.json`),
//! decoded and checked with this node's own H2 codec, H2-v4 domains and BLS.
//!
//! Nothing here is implemented in the node yet: the draft's new preimages
//! (phase 6 ProposalV2, phase 7 ViewReport) and the failed-aggregate cache key
//! are built in this file from the draft's tables, so a mismatch shows where the
//! two readings of the text differ.

use alloy_primitives::{B256, keccak256};
use n42_network::h2_wire::{
    H2Message, H2QuorumCertificate, decode_h2_qc, decode_message, encode_h2_qc, encode_message,
};
use n42_primitives::bls::AggregateSignature;
use n42_primitives::consensus::{
    H2V4ChainIdentity, h2_v4_proposal_signing_message, h2_v4_vote_signing_message,
};
use n42_primitives::{BlsPublicKey, BlsSecretKey, BlsSignature};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// SHA-256 of the vector file at d8592225d.
const VECTORS_SHA256: &str = "e9aedf465780686c45dca8b1c647a6de489a6b9cf7571763c43d479c1cdfa71f";
const VECTORS: &str = include_str!("fixtures/v14-draft/v14_draft_vectors.json");

fn vectors() -> Value {
    assert_eq!(
        hex::encode(Sha256::digest(VECTORS.as_bytes())),
        VECTORS_SHA256
    );
    serde_json::from_str(VECTORS).unwrap()
}

fn bytes(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap();
    hex::decode(text.strip_prefix("0x").unwrap_or(text)).unwrap()
}

fn hash(value: &Value) -> B256 {
    B256::from_slice(&bytes(value))
}

fn identity(v: &Value) -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: v["chain_id"].as_u64().unwrap(),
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

/// A Round-1 QC's aggregate check (Vote domain), as the node runs it.
fn qc_verifies(
    identity: H2V4ChainIdentity,
    keys: &[BlsPublicKey],
    qc: &H2QuorumCertificate,
) -> bool {
    let message = h2_v4_vote_signing_message(identity, qc.view, qc.block_hash);
    let Ok(aggregate) =
        BlsSignature::from_bytes(&qc.aggregate_signature.clone().try_into().unwrap())
    else {
        return false;
    };
    let signer_keys: Vec<&BlsPublicKey> = signers(&qc.signers_bitmap)
        .into_iter()
        .map(|i| &keys[i])
        .collect();
    AggregateSignature::verify_h2_v4_aggregate(&message, &aggregate, &signer_keys).is_ok()
}

/// Decodes a QC with the node's codec and checks it re-encodes to the same bytes.
fn qc(value: &Value) -> H2QuorumCertificate {
    let raw = bytes(value);
    let qc = decode_h2_qc(&raw).unwrap();
    assert_eq!(encode_h2_qc(&qc).unwrap(), raw);
    qc
}

#[test]
fn keys_and_set_id() {
    let v = vectors();
    assert_eq!(
        identity(&v).genesis_hash,
        keccak256(b"n42-v14-vector-genesis")
    );
    let keys = pubkeys(&v);
    for (i, pk) in keys.iter().enumerate() {
        let mut ikm = b"n42-v14-vector-key".to_vec();
        ikm.push(i as u8);
        let sk = BlsSecretKey::key_gen(&keccak256(&ikm).0).unwrap();
        assert_eq!(sk.public_key().to_bytes(), pk.to_bytes(), "pk_{i}");
    }
    let concat: Vec<u8> = keys.iter().flat_map(|pk| pk.to_bytes()).collect();
    assert_eq!(keccak256(&concat), hash(&v["set_id"]));
}

#[test]
fn v14_1_view_report() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let r = &v["item1_view_report"];
    let member = r["member"].as_u64().unwrap() as u32;
    let v_m = r["v_m"].as_u64().unwrap();
    let nonce = hash(&r["nonce"]);
    assert_eq!(nonce, keccak256(b"n42-v14-vector-nonce"));
    let cert_ssz = bytes(&r["cert_ssz"]);
    let cert = qc(&r["cert_ssz"]);
    assert_eq!(
        (cert.view, cert.block_hash),
        (40, keccak256(b"n42-v14-vector-block-40"))
    );
    assert_eq!(signers(&cert.signers_bitmap), vec![0, 1, 2]);
    assert!(qc_verifies(id, &keys, &cert));

    // Preimage: base(7, v_m) || "N42P1VIEW" || nonce || keccak256(cert_kind || cert).
    let mut kind_and_cert = vec![1u8];
    kind_and_cert.extend_from_slice(&cert_ssz);
    let mut preimage = base(id, 7, v_m);
    preimage.extend_from_slice(b"N42P1VIEW");
    preimage.extend_from_slice(nonce.as_slice());
    preimage.extend_from_slice(keccak256(&kind_and_cert).as_slice());
    assert_eq!(preimage.len(), 129);
    assert_eq!(preimage, bytes(&r["preimage"]));
    let sig = signature(&r["signature"]);
    assert!(
        keys[member as usize]
            .verify_h2_v4_prevalidated(&preimage, &sig)
            .is_ok()
    );

    // Response body per the draft's table, decoded field by field.
    let body = bytes(&r["response_body"]);
    assert_eq!(body.len(), 265);
    assert_eq!(body[0], 1);
    assert_eq!(u32::from_le_bytes(body[1..5].try_into().unwrap()), member);
    assert_eq!(u64::from_le_bytes(body[5..13].try_into().unwrap()), v_m);
    assert_eq!(body[13], 1);
    let cert_len = u32::from_le_bytes(body[14..18].try_into().unwrap()) as usize;
    assert_eq!(&body[18..18 + cert_len], cert_ssz.as_slice());
    assert_eq!(&body[18 + cert_len..], sig.to_bytes().as_slice());
    assert_eq!(18 + cert_len + 96, body.len());

    // Refusals the draft lists.
    let mut other_nonce = preimage.clone();
    other_nonce[65..97].copy_from_slice(keccak256(b"n42-v14-vector-other-nonce").as_slice());
    assert!(
        keys[member as usize]
            .verify_h2_v4_prevalidated(&other_nonce, &sig)
            .is_err()
    );
    assert!(keys[1].verify_h2_v4_prevalidated(&preimage, &sig).is_err());
    assert!(cert.view + 1 >= v_m, "accept: cert.view >= v_m - 1");
    assert!(39 + 1 < v_m, "low certificate: 39 < v_m - 1");
    for flag in [
        "accept",
        "refuse_wrong_nonce",
        "refuse_other_members_signature",
        "refuse_swapped_certificate",
    ] {
        assert_eq!(r[flag], true, "{flag}");
    }
}

#[test]
fn v14_2_proposal_v2() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let p = &v["item2_proposal_v2"];
    let view = p["view"].as_u64().unwrap();
    let block = hash(&p["block_hash"]);
    let changes = hash(&p["changes_hash"]);
    assert_eq!(block, keccak256(b"n42-v14-vector-block-12"));
    let a = qc(&p["justify_a"]["ssz"]);
    let b = qc(&p["justify_b"]["ssz"]);
    assert_eq!(a.block_hash, keccak256(b"n42-v14-vector-block-11"));
    assert_eq!(
        (signers(&a.signers_bitmap), signers(&b.signers_bitmap)),
        (vec![0, 1, 2], vec![1, 2, 3])
    );
    assert!(qc_verifies(id, &keys, &a) && qc_verifies(id, &keys, &b));

    // The full kind-1 message decodes with the node's codec and round-trips.
    let wire = bytes(&p["proposal_wire_kind1"]);
    let H2Message::Proposal(proposal) = decode_message(&wire).unwrap() else {
        panic!("not a proposal")
    };
    assert_eq!(
        encode_message(&H2Message::Proposal(proposal.clone())).unwrap(),
        wire
    );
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
    assert_eq!(
        proposal.signature.to_bytes().to_vec(),
        bytes(&p["v2_signature"])
    );

    // v1.3 preimage: the node's own proposal_signing_message.
    let v13 = h2_v4_proposal_signing_message(id, view, block, changes);
    assert_eq!(v13.to_vec(), bytes(&p["v13_preimage"]));

    // ProposalV2 preimage, from the draft's table.
    let v2 = |justify: &H2QuorumCertificate| {
        let mut out = base(id, 6, view);
        out.extend_from_slice(&p["epoch"].as_u64().unwrap().to_le_bytes());
        out.extend_from_slice(block.as_slice());
        out.extend_from_slice(changes.as_slice());
        out.extend_from_slice(&justify.view.to_le_bytes());
        out.extend_from_slice(justify.block_hash.as_slice());
        out.extend_from_slice(keccak256(encode_h2_qc(justify).unwrap()).as_slice());
        out.extend_from_slice(&[0u8; 32]);
        out.extend_from_slice(proposal.tx_root_hash.as_slice());
        out
    };
    let with_a = v2(&a);
    assert_eq!(with_a.len(), 264);
    assert_eq!(with_a, bytes(&p["v2_preimage"]));
    assert_eq!(v2(&b), bytes(&p["swapped_v2_preimage"]));
    assert_eq!(
        keccak256(encode_h2_qc(&a).unwrap()),
        keccak256(bytes(&p["justify_a"]["ssz"]))
    );

    let leader = &keys[3];
    assert!(
        leader
            .verify_h2_v4_prevalidated(&with_a, &proposal.signature)
            .is_ok()
    );
    assert!(
        leader
            .verify_h2_v4_prevalidated(&v2(&b), &proposal.signature)
            .is_err()
    );
    // A v1.3 signature does not verify under V2.
    let sk3 = {
        let mut ikm = b"n42-v14-vector-key".to_vec();
        ikm.push(3);
        BlsSecretKey::key_gen(&keccak256(&ikm).0).unwrap()
    };
    let v13_sig = sk3.sign_h2_v4(&v13);
    assert!(leader.verify_h2_v4_prevalidated(&v13, &v13_sig).is_ok());
    assert!(leader.verify_h2_v4_prevalidated(&with_a, &v13_sig).is_err());
}

#[test]
fn v14_3_failed_aggregate_cache_keys() {
    let v = vectors();
    let id = identity(&v);
    let keys = pubkeys(&v);
    let set_id = hash(&v["set_id"]);
    let c = &v["item3_failed_aggregate_cache"];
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
            qc_verifies(id, &keys, &q),
            entry["aggregate_ok"].as_bool().unwrap(),
            "{name}"
        );
        assert_eq!(key(&q), hash(&entry["cache_key"]), "{name}");
    }
    // The same key rule applied to the item-2 justifies.
    let p = &v["item2_proposal_v2"];
    for name in ["justify_a", "justify_b"] {
        assert_eq!(
            key(&qc(&p[name]["ssz"])),
            hash(&p[name]["cache_key"]),
            "{name}"
        );
    }
}
