//! gov5's Profile-1 vector V6 (consensus messages,
//! `crates/n42-chainspec/testdata/profile1/V6`, a byte-exact copy of n42-rs
//! `crates/n42/h2-consensus/testdata/profile1/gov5/V6`) against this node's
//! codecs, signing domains and engine. Ported from n42-rs
//! `crates/n42/h2-consensus/tests/profile1_v6.rs` with n42-26's names:
//!
//! - `n42_h2_wire::{h2_wire, h2_v4}` -> `n42_network::{h2_wire, h2_v4}`;
//! - `wire_bridge::to_engine` / `to_wire` -> `n42_network::consensus_from_h2_v4`
//!   / `consensus_to_h2_v4`;
//! - `header_known` + `BlockChecked` + `BlockImported` (n42-rs: checked, then
//!   executed) -> `BlockImportedWithParent` (n42-26: the block executed and
//!   valid, its parent named); a refused block gets no import event at all;
//! - `set_leader_tenure(1)` -> `set_leader_schedule` with Profile 1's rules;
//! - `set_vote_rules(VoteRules::PROFILE1)` as in n42-rs.
//!
//! - Bytes: every message's H2-v4 preimage, signature (signed here with the
//!   vector's test keys and verified), SSZ wire, envelope and snappy gossip
//!   form equal gov5's; every certificate verifies against the genesis set.
//! - Sizes: QC, Decide, NewView at n = 4, 100 (gov5's full Decide and NewView
//!   verified against its 100 keys) and 512.
//! - Verdicts: each of gov5's 19 cases replayed on a Profile-1 engine built
//!   from the vector's four validators, with the file's `input`, `steps`,
//!   `error` and `outcome` ([`V6::case`], [`V6::refused_as_written`]). The
//!   four cases with import and check steps run on the engine as the node
//!   sets it up (the deferred check required).
//!
//! One allowed difference: this client casts the Round-1 vote only after its
//! own import of the block as well. Where the file has "1 vote" at the check
//! or at the parent's import, the vote is here at the latest after the own
//! import, and never before the file's.

use alloy_primitives::B256;
use n42_chainspec::ValidatorInfo;
use n42_consensus::protocol::quorum::{
    ConsensusSigningProfile, verify_commit_qc_with_profile, verify_qc_with_profile,
    verify_tc_with_profile,
};
use n42_consensus::{
    ConsensusEngine, ConsensusEvent, EngineOutput, LeaderSchedule, ValidatorSet, VoteRules,
};
use n42_network::h2_v4::{self, H2V4Envelope};
use n42_network::h2_wire::{self, H2Message, H2QuorumCertificate};
use n42_network::{H2BridgeError, consensus_from_h2_v4, consensus_to_h2_v4};
use n42_primitives::bls::AggregateSignature;
use n42_primitives::consensus::{
    ConsensusMessage, H2V4ChainIdentity, QuorumCertificate, TimeoutCertificate,
    h2_v4_commit_signing_message, h2_v4_new_view_signing_message, h2_v4_proposal_signing_message,
    h2_v4_timeout_signing_message, h2_v4_vote_signing_message,
};
use n42_primitives::{BlsPublicKey, BlsSecretKey, BlsSignature};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

const V6_DIR: &str = "../n42-chainspec/testdata/profile1/V6";

/// n42-rs origin/main `crates/n42/h2-consensus/testdata/profile1/gov5/README.md`
/// (the regenerated vectors, AM24).
const MANIFEST: &[(&str, &str)] = &[
    (
        "consensus_messages_v6.json",
        "9267eb25ba6c8123a3b7825cb00fe9cc5c828da21f0b5ad725c3c60aa502504a",
    ),
    (
        "README.md",
        "5d558cb00fafb82be0854d339d1d0a19de3f6bc15afada705b8ab180c075af38",
    ),
];

fn v6_path(file: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(V6_DIR)
        .join(file)
}

fn vector() -> Value {
    serde_json::from_slice(&std::fs::read(v6_path("consensus_messages_v6.json")).expect("V6"))
        .expect("json")
}

fn hex(value: &Value) -> Vec<u8> {
    alloy_primitives::hex::decode(value.as_str().expect("hex string")).expect("hex")
}

fn number(value: &Value) -> u64 {
    value
        .as_u64()
        .unwrap_or_else(|| value.as_str().expect("a number").parse().expect("decimal"))
}

struct V6 {
    json: Value,
    identity: H2V4ChainIdentity,
    profile: ConsensusSigningProfile,
    sks: Vec<BlsSecretKey>,
    set: ValidatorSet,
}

fn load() -> V6 {
    let json = vector();
    let identity = H2V4ChainIdentity {
        chain_id: number(&json["chainId"]),
        genesis_hash: B256::from_slice(&hex(&json["genesisHash"])),
    };
    let mut sks = Vec::new();
    let mut infos = Vec::new();
    for v in json["validators"].as_array().expect("validators") {
        let sk = BlsSecretKey::from_bytes(&hex(&v["blsSecretKey"]).try_into().expect("32 bytes"))
            .expect("a key");
        let pk = BlsPublicKey::from_bytes(&hex(&v["blsPublicKey"]).try_into().expect("48 bytes"))
            .expect("a key");
        assert_eq!(
            sk.public_key().to_bytes(),
            pk.to_bytes(),
            "the secret key is the public key's"
        );
        infos.push(ValidatorInfo {
            address: v["address"]
                .as_str()
                .expect("address")
                .parse()
                .expect("address"),
            bls_public_key: pk,
            p2p_peer_id: None,
        });
        sks.push(sk);
    }
    // f = 1 of 4, quorum 3 (the genesis set, AM5).
    let set = ValidatorSet::new(&infos, 1);
    V6 {
        json,
        identity,
        profile: ConsensusSigningProfile::H2V4(identity),
        sks,
        set,
    }
}

impl V6 {
    fn message(&self, name: &str) -> &Value {
        self.json["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|m| m["name"] == name)
            .expect(name)
    }

    fn envelope(&self, name: &str) -> H2V4Envelope {
        h2_v4::decode_gossip(&hex(&self.message(name)["gossipSnappy"]), self.identity)
            .expect("gov5's gossip decodes")
    }

    fn wire(&self, name: &str) -> H2Message {
        self.envelope(name).message
    }

    fn engine_message(&self, message: H2Message) -> Result<ConsensusMessage, H2BridgeError> {
        consensus_from_h2_v4(H2V4Envelope {
            identity: self.identity,
            changes_hash: B256::ZERO,
            message,
        })
    }

    /// A Profile-1 engine for validator `me`: H2-v4 signing, Profile 1's
    /// vote rules and leader schedule (tenure 1, rotate on timeout from view
    /// zero).
    fn engine(&self, me: u32) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let (tx, rx) = mpsc::channel(4096);
        let mut engine = ConsensusEngine::new(
            me,
            self.sks[me as usize].clone(),
            self.set.clone(),
            24_000,
            96_000,
            tx,
        );
        engine.enable_h2_v4_signing(self.identity);
        engine.set_vote_rules(VoteRules::PROFILE1);
        engine.set_leader_schedule(LeaderSchedule {
            tenure: number(&self.json["leaderTenure"]),
            rotate_on_timeout_from: Some(0),
        });
        (engine, rx)
    }

    /// An aggregate over `preimage` by `keys`.
    fn aggregate(&self, keys: &[BlsSecretKey], preimage: &[u8]) -> Vec<u8> {
        let sigs: Vec<BlsSignature> = keys
            .iter()
            .map(|sk| self.profile.sign(sk, preimage))
            .collect();
        let refs: Vec<&BlsSignature> = sigs.iter().collect();
        AggregateSignature::aggregate(&refs)
            .expect("an aggregate")
            .to_bytes()
            .to_vec()
    }

    fn quorum_keys(&self) -> Vec<BlsSecretKey> {
        self.sks[..3].to_vec()
    }

    /// [`Self::engine`] as the running node sets it up: the Round-1 vote
    /// waits for the deferred check.
    fn node_engine(&self, me: u32) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let (mut engine, rx) = self.engine(me);
        engine.set_round1_check_required(true);
        (engine, rx)
    }

    fn verdict(&self, case: &str) -> &Value {
        self.json["verdicts"]
            .as_array()
            .expect("verdicts")
            .iter()
            .find(|v| v["case"] == case)
            .expect(case)
    }

    /// The file's case is the one the test replays: its input, its steps in
    /// order and its outcome.
    fn case(&self, case: &str, input: &str, steps: &[&str], outcome: &str) {
        let v = self.verdict(case);
        assert_eq!(v["input"], input, "{case}: input");
        assert_eq!(v["steps"], steps.join("; "), "{case}: steps");
        assert_eq!(v["outcome"], outcome, "{case}: outcome");
    }

    /// `got` is the file's `error` for a refused case, or this node's wording
    /// of it ([`OUR_ERRORS`]).
    fn refused_as_written(&self, case: &str, got: &str) {
        let v = self.verdict(case);
        assert_eq!(v["verdict"], "refused", "{case}");
        let theirs = v["error"].as_str().expect("error");
        let want = match OUR_ERRORS.iter().find(|(name, ..)| *name == case) {
            Some((_, text, ours)) => {
                assert_eq!(theirs, *text, "{case}: the file's error");
                *ours
            }
            None => theirs,
        };
        assert_eq!(got, want, "{case}");
    }
}

/// The refused cases whose error this node words differently: the case, the
/// file's `error`, this node's.
const OUR_ERRORS: &[(&str, &str, &str)] = &[
    (
        "proposal_justify_foreign_set",
        "invalid quorum certificate for view 1: CommitQC aggregated signature verification failed",
        "invalid quorum certificate for view 1: aggregated signature verification failed (tried both prepare and commit domains)",
    ),
    (
        "prepare_qc_foreign_set",
        "invalid quorum certificate for view 2: QC aggregated signature verification failed",
        "invalid quorum certificate for view 2: aggregated signature verification failed",
    ),
    (
        "prepare_qc_legacy_domain",
        "invalid quorum certificate for view 2: QC aggregated signature verification failed",
        "invalid quorum certificate for view 2: aggregated signature verification failed",
    ),
    (
        "prepare_qc_commit_domain",
        "invalid quorum certificate for view 2: QC aggregated signature verification failed",
        "invalid quorum certificate for view 2: aggregated signature verification failed",
    ),
    (
        "decide_prepare_domain",
        "invalid quorum certificate for view 2: CommitQC aggregated signature verification failed",
        "invalid quorum certificate for view 2: commit QC aggregated signature verification failed",
    ),
    (
        "decide_foreign_set",
        "invalid quorum certificate for view 2: CommitQC aggregated signature verification failed",
        "invalid quorum certificate for view 2: commit QC aggregated signature verification failed",
    ),
    (
        "decide_wrong_width",
        "profile 1: certificate does not match the genesis validator set: view 2 bitmap 5, set 4",
        "invalid quorum certificate for view 2: signer bitmap length 5 does not match authorized validator set length 4",
    ),
    (
        "tc_wrong_next_view",
        "invalid timeout certificate for view 10800: TC view does not precede the NewView view",
        "invalid timeout certificate for view 10800: NewView for view 10802 carries a TC for view 10800, which leads to view 10801",
    ),
];

/// Three keys of a set that is not the genesis set.
fn foreign_keys() -> Vec<BlsSecretKey> {
    (0..3u8)
        .map(|i| BlsSecretKey::key_gen(&[0xf0 + i; 32]).expect("a key"))
        .collect()
}

fn signature_bytes(sig: &BlsSignature) -> Vec<u8> {
    sig.to_bytes().to_vec()
}

fn outputs(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<EngineOutput> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// The single signature, signer and preimage a message carries, or the
/// certificate's aggregate with its preimage.
fn signed_part(v6: &V6, message: &H2Message) -> (Vec<u8>, Vec<u8>, Option<u32>) {
    let id = v6.identity;
    match message {
        H2Message::Proposal(p) => (
            h2_v4_proposal_signing_message(id, p.view, p.block_hash, B256::ZERO).to_vec(),
            signature_bytes(&p.signature),
            Some(p.proposer),
        ),
        H2Message::Vote(v) => (
            h2_v4_vote_signing_message(id, v.view, v.block_hash).to_vec(),
            signature_bytes(&v.signature),
            Some(v.voter),
        ),
        H2Message::CommitVote(v) => (
            h2_v4_commit_signing_message(id, v.view, v.block_hash, B256::ZERO).to_vec(),
            signature_bytes(&v.signature),
            Some(v.voter),
        ),
        H2Message::PrepareQc(q) => (
            h2_v4_vote_signing_message(id, q.qc.view, q.qc.block_hash).to_vec(),
            q.qc.aggregate_signature.clone(),
            None,
        ),
        H2Message::Decide(d) => (
            h2_v4_commit_signing_message(id, d.commit_qc.view, d.commit_qc.block_hash, B256::ZERO)
                .to_vec(),
            d.commit_qc.aggregate_signature.clone(),
            None,
        ),
        H2Message::Timeout(t) => (
            h2_v4_timeout_signing_message(id, t.view).to_vec(),
            signature_bytes(&t.signature),
            Some(t.sender),
        ),
        H2Message::NewView(n) => (
            h2_v4_new_view_signing_message(id, n.view).to_vec(),
            signature_bytes(&n.signature),
            Some(n.leader),
        ),
    }
}

fn engine_qc(qc: &H2QuorumCertificate) -> QuorumCertificate {
    n42_network::quorum_certificate_from_h2(qc.clone()).expect("a canonical QC")
}

/// The TC of a wire NewView in the engine's form (the bridge converts TCs
/// only as part of a NewView).
fn engine_tc(v6: &V6, nv: &h2_wire::H2NewView) -> TimeoutCertificate {
    match v6
        .engine_message(H2Message::NewView(nv.clone()))
        .expect("a canonical NewView")
    {
        ConsensusMessage::NewView(nv) => nv.timeout_cert,
        other => panic!("a NewView, got {other:?}"),
    }
}

fn message_view(message: &H2Message) -> u64 {
    match message {
        H2Message::Proposal(p) => p.view,
        H2Message::Vote(v) | H2Message::CommitVote(v) => v.view,
        H2Message::PrepareQc(q) => q.view,
        H2Message::Timeout(t) => t.view,
        H2Message::NewView(n) => n.view,
        H2Message::Decide(d) => d.view,
    }
}

/// The vector files are n42-rs's (gov5's) bytes, unchanged.
#[test]
fn v6_files_equal_the_manifest() {
    for (file, want) in MANIFEST {
        let bytes = std::fs::read(v6_path(file)).expect(file);
        let got = alloy_primitives::hex::encode(Sha256::digest(&bytes));
        assert_eq!(&got, want, "{file}: SHA-256");
    }
}

/// Every message: preimage, signature, wire, envelope and gossip bytes equal
/// gov5's; the bridge's engine form converts back to the same wire; the
/// signature is what this node signs with the same key; every certificate
/// inside verifies against the genesis set.
#[test]
fn v6_message_bytes_equal_gov5() {
    let v6 = load();
    let messages = v6.json["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 8);
    for m in messages {
        let name = m["name"].as_str().expect("name");
        let gossip = hex(&m["gossipSnappy"]);
        let envelope =
            h2_v4::decode_gossip(&gossip, v6.identity).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(envelope.changes_hash, B256::ZERO, "{name}");
        assert_eq!(
            h2_v4::decode_envelope(&hex(&m["h2v4Envelope"]), v6.identity).expect("envelope"),
            envelope,
            "{name}: raw envelope"
        );
        assert_eq!(
            h2_wire::encode_message(&envelope.message).expect("encodes"),
            hex(&m["wire"]),
            "{name}: wire"
        );
        assert_eq!(
            h2_wire::decode_message(&hex(&m["wire"])).expect("wire decodes"),
            envelope.message,
            "{name}: wire decode"
        );
        assert_eq!(
            h2_v4::encode_envelope(&envelope).expect("encodes"),
            hex(&m["h2v4Envelope"]),
            "{name}: envelope"
        );
        assert_eq!(
            h2_v4::encode_gossip(&envelope).expect("encodes"),
            gossip,
            "{name}: snappy"
        );
        assert_eq!(
            number(&m["view"]),
            message_view(&envelope.message),
            "{name}: view"
        );

        // Through the engine's types and back: the same bytes.
        let engine = v6
            .engine_message(envelope.message.clone())
            .unwrap_or_else(|e| panic!("{name}: bridge {e}"));
        let back = consensus_to_h2_v4(v6.identity, &engine).expect("to wire");
        assert_eq!(back, envelope, "{name}: engine form round-trips");

        let (preimage, signature, signer) = signed_part(&v6, &envelope.message);
        assert_eq!(preimage, hex(&m["signingPreimage"]), "{name}: preimage");
        assert_eq!(signature, hex(&m["signature"]), "{name}: signature");
        match signer {
            Some(i) => {
                let ours = v6.profile.sign(&v6.sks[i as usize], &preimage);
                assert_eq!(
                    signature_bytes(&ours),
                    signature,
                    "{name}: this node signs the same bytes"
                );
                assert!(
                    v6.profile
                        .verify_single(&v6.sks[i as usize].public_key(), &preimage, &ours),
                    "{name}"
                );
            }
            None => assert_eq!(
                v6.aggregate(&v6.quorum_keys(), &preimage),
                signature,
                "{name}: the same aggregate"
            ),
        }

        // The engine's own preimage for the message equals gov5's.
        let engine_preimage = match &envelope.message {
            H2Message::Proposal(p) => v6.profile.proposal_message(p.view, p.block_hash, &None),
            H2Message::Vote(v) => v6.profile.vote_message(v.view, v.block_hash),
            H2Message::CommitVote(v) => v6.profile.commit_message(v.view, v.block_hash, B256::ZERO),
            H2Message::PrepareQc(q) => v6.profile.vote_message(q.qc.view, q.qc.block_hash),
            H2Message::Decide(d) => {
                v6.profile
                    .commit_message(d.commit_qc.view, d.commit_qc.block_hash, B256::ZERO)
            }
            H2Message::Timeout(t) => v6.profile.timeout_message(t.view),
            H2Message::NewView(n) => v6.profile.new_view_message(n.view),
        };
        assert_eq!(engine_preimage, preimage, "{name}: the engine's preimage");

        // Every certificate the message carries, in its domain.
        match &envelope.message {
            H2Message::Proposal(p) => {
                verify_qc_with_profile(&engine_qc(&p.justify_qc), &v6.set, v6.profile)
                    .or_else(|_| {
                        verify_commit_qc_with_profile(
                            &engine_qc(&p.justify_qc),
                            &v6.set,
                            &B256::ZERO,
                            v6.profile,
                        )
                    })
                    .unwrap_or_else(|e| panic!("{name}: justify {e}"))
            }
            H2Message::PrepareQc(q) => {
                verify_qc_with_profile(&engine_qc(&q.qc), &v6.set, v6.profile).expect("PrepareQC")
            }
            H2Message::Decide(d) => verify_commit_qc_with_profile(
                &engine_qc(&d.commit_qc),
                &v6.set,
                &B256::ZERO,
                v6.profile,
            )
            .expect("CommitQC"),
            H2Message::Timeout(t) => {
                verify_qc_with_profile(&engine_qc(&t.high_qc), &v6.set, v6.profile).expect("highQC")
            }
            H2Message::NewView(n) => {
                let tc = engine_tc(&v6, n);
                verify_tc_with_profile(&tc, &v6.set, v6.profile).expect("TC");
                verify_qc_with_profile(&tc.high_qc, &v6.set, v6.profile).expect("TC highQC");
            }
            H2Message::Vote(_) | H2Message::CommitVote(_) => {}
        }
    }
}

fn bitmap(n: usize, signers: usize) -> Vec<u8> {
    let mut out = (n as u16).to_le_bytes().to_vec();
    let mut bits = vec![0u8; n.div_ceil(8)];
    for i in 0..signers {
        bits[i / 8] |= 1 << (i % 8);
    }
    out.extend(bits);
    out
}

/// QC, Decide and NewView sizes at n = 4, 100 and 512; gov5's n = 100 Decide
/// and NewView decode, re-encode byte for byte and verify against its 100
/// keys.
#[test]
fn v6_sizes_and_the_100_member_certificates() {
    let v6 = load();
    for size in v6.json["sizes"].as_array().expect("sizes") {
        let n = number(&size["n"]) as usize;
        let quorum = number(&size["quorum"]) as usize;
        assert_eq!(quorum, n - (n - 1) / 3, "n = {n}: quorum 2f + 1");
        let (decide, new_view) = if n == 4 {
            (v6.wire("decide_v2"), v6.wire("newview_tc_epoch_boundary"))
        } else if n == 100 {
            let decide =
                h2_wire::decode_message(&hex(&size["decideWire"])).expect("gov5's Decide decodes");
            let new_view = h2_wire::decode_message(&hex(&size["newViewWire"]))
                .expect("gov5's NewView decodes");
            assert_eq!(
                h2_wire::encode_message(&decide).expect("encodes"),
                hex(&size["decideWire"])
            );
            assert_eq!(
                h2_wire::encode_message(&new_view).expect("encodes"),
                hex(&size["newViewWire"])
            );
            let infos: Vec<ValidatorInfo> = size["blsPublicKeys"]
                .as_array()
                .expect("keys")
                .iter()
                .enumerate()
                .map(|(i, key)| ValidatorInfo {
                    address: alloy_primitives::Address::with_last_byte(i as u8),
                    bls_public_key: BlsPublicKey::from_bytes(&hex(key).try_into().expect("48"))
                        .expect("a key"),
                    p2p_peer_id: None,
                })
                .collect();
            let set = ValidatorSet::new(&infos, 33);
            assert_eq!(set.quorum_size(), quorum);
            let H2Message::Decide(d) = &decide else {
                panic!("a Decide")
            };
            verify_commit_qc_with_profile(&engine_qc(&d.commit_qc), &set, &B256::ZERO, v6.profile)
                .expect("the 100-member CommitQC");
            let H2Message::NewView(nv) = &new_view else {
                panic!("a NewView")
            };
            let tc = engine_tc(&v6, nv);
            verify_tc_with_profile(&tc, &set, v6.profile).expect("the 100-member TC");
            verify_qc_with_profile(&tc.high_qc, &set, v6.profile).expect("the TC's highQC");
            assert!(v6.profile.verify_single(
                set.get_public_key(nv.leader).expect("leader"),
                &h2_v4_new_view_signing_message(v6.identity, nv.view),
                &nv.signature
            ));
            (decide, new_view)
        } else {
            // n = 512: the shapes, with placeholder signatures (the sizes
            // depend on n alone).
            let mut decide = v6.wire("decide_v2");
            let mut new_view = v6.wire("newview_tc_epoch_boundary");
            if let H2Message::Decide(d) = &mut decide {
                d.commit_qc.signers_bitmap = bitmap(n, quorum);
            }
            if let H2Message::NewView(nv) = &mut new_view {
                nv.timeout_certificate.signers_bitmap = bitmap(n, quorum);
                nv.timeout_certificate.high_qc.signers_bitmap = bitmap(n, quorum);
            }
            (decide, new_view)
        };
        let H2Message::Decide(d) = &decide else {
            panic!("a Decide")
        };
        let qc_len = h2_wire::encode_h2_qc(&d.commit_qc).expect("a QC").len();
        let decide_len = h2_wire::encode_message(&decide).expect("encodes").len();
        let nv_envelope = H2V4Envelope {
            identity: v6.identity,
            changes_hash: B256::ZERO,
            message: new_view.clone(),
        };
        let nv_len = h2_wire::encode_message(&new_view).expect("encodes").len();
        let envelope_len = h2_v4::encode_envelope(&nv_envelope).expect("encodes").len();
        assert_eq!(
            (
                qc_len as u64,
                decide_len as u64,
                nv_len as u64,
                envelope_len as u64
            ),
            (
                number(&size["qcSszBytes"]),
                number(&size["decideWireBytes"]),
                number(&size["newViewWireBytes"]),
                number(&size["newViewEnvelopeBytes"])
            ),
            "n = {n}"
        );
        // The NewView wire less the TC is 121 bytes at every n (kind byte,
        // view, leader, signature and offsets), so gov5's TC size is the one
        // this codec writes.
        assert_eq!(
            nv_len as u64 - number(&size["tcSszBytes"]),
            121,
            "n = {n}: TC size"
        );
        if n != 512 {
            let gossip_len = h2_v4::encode_gossip(&nv_envelope).expect("encodes").len();
            assert_eq!(
                gossip_len as u64,
                number(&size["newViewGossipBytes"]),
                "n = {n}: gossip"
            );
        }
    }
}

// ------------------------------------------------------------- verdicts --

fn votes(out: &[EngineOutput]) -> Vec<n42_primitives::consensus::Vote> {
    out.iter()
        .filter_map(|o| match o {
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v))
            | EngineOutput::BroadcastMessage(ConsensusMessage::Vote(v)) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

fn commit_votes(out: &[EngineOutput]) -> Vec<n42_primitives::consensus::CommitVote> {
    out.iter()
        .filter_map(|o| match o {
            EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(v))
            | EngineOutput::BroadcastMessage(ConsensusMessage::CommitVote(v)) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

/// This node's execution of `block` (valid), whose parent is `parent`: the
/// event the orchestrator sends after reth returns Valid for the payload.
fn executed(block: B256, parent: B256) -> ConsensusEvent {
    ConsensusEvent::BlockImportedWithParent {
        block_hash: block,
        parent_hash: parent,
    }
}

/// The deferred proposal check of `block`, on `parent`, passed.
fn checked(block: B256, parent: B256) -> ConsensusEvent {
    ConsensusEvent::BlockChecked {
        block_hash: block,
        parent_hash: parent,
    }
}

/// `round1_gate` as written, on the engine as the node sets it up. The file
/// has the vote at the parent's import; here it comes at the latest after the
/// own import of the block (the allowed difference, see the module docs).
#[test]
fn v6_round1_gate() {
    let v6 = load();
    v6.case(
        "round1_gate",
        "proposal_v2 to validator 0 at view 2",
        &[
            "header known -> 0 votes",
            "deferred check passed -> 0 votes (parent unimported)",
            "parent imported -> 1 vote",
        ],
        "prepare_vote_v2 is cast only after the static header check, the deferred proposal check and the parent's import",
    );
    let (mut engine, mut rx) = v6.node_engine(0);
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
    engine
        .process_event(ConsensusEvent::Message(proposal))
        .expect("accepted");
    assert_eq!(votes(&outputs(&mut rx)).len(), 0, "header known");
    engine
        .process_event(checked(block, parent))
        .expect("checked");
    assert_eq!(votes(&outputs(&mut rx)).len(), 0, "check passed");
    engine
        .process_event(executed(parent, v6.identity.genesis_hash))
        .expect("the parent's import");
    let mut cast = votes(&outputs(&mut rx));
    assert_eq!(cast.len(), 0, "this client also waits for its own import");
    engine
        .process_event(executed(block, parent))
        .expect("the own import");
    cast.extend(votes(&outputs(&mut rx)));
    assert_eq!(cast.len(), 1, "1 vote, at the latest after the own import");
    let H2Message::Vote(want) = v6.wire("prepare_vote_v2") else {
        panic!("a vote")
    };
    assert_eq!(cast[0].signature, want.signature, "prepare_vote_v2");
}

/// `round1_refused_block` as written: parent and block imported, no passing
/// check, no vote. The missing vote is not an error of the engine, so the
/// file's `error` has no text here; that the check is what is missing is
/// shown by the vote its pass then releases.
#[test]
fn v6_round1_refused_block() {
    let v6 = load();
    v6.case(
        "round1_refused_block",
        "proposal_v2 whose block fails the deferred proposal check (or the static header check)",
        &["parent and block imported, no passing check"],
        "no prepare vote; the refusal is logged with its ErrProfile1* reason and counted in n42_blocks_refused_total{reason}",
    );
    let v = v6.verdict("round1_refused_block");
    assert_eq!(v["verdict"], "refused");
    assert_eq!(
        v["error"],
        "not voted: the block has no passing deferred proposal check"
    );
    for refusal in [false, true] {
        let (mut engine, mut rx) = v6.node_engine(0);
        let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
        let ConsensusMessage::Proposal(p) = &proposal else {
            panic!("a proposal")
        };
        let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
        engine
            .process_event(ConsensusEvent::Message(proposal))
            .expect("accepted");
        if refusal {
            engine
                .process_event(ConsensusEvent::BlockRefused(block))
                .expect("the check failed");
        }
        engine
            .process_event(executed(parent, v6.identity.genesis_hash))
            .expect("the parent's import");
        engine
            .process_event(executed(block, parent))
            .expect("the own import");
        assert!(votes(&outputs(&mut rx)).is_empty(), "refusal {refusal}");
        engine
            .process_event(checked(block, parent))
            .expect("checked");
        assert_eq!(
            votes(&outputs(&mut rx)).len(),
            usize::from(!refusal),
            "refusal {refusal}: only the pass was missing"
        );
    }
}

/// `round2_gate` as written: with the PrepareQC, the check and the parent's
/// import cast no commit vote; the own execution of block 2 casts one. The
/// PrepareQC comes before the file's steps or between them.
#[test]
fn v6_round2_gate() {
    let v6 = load();
    v6.case(
        "round2_gate",
        "prepare_qc_v2 to validator 0 at view 2",
        &[
            "block checked + parent imported -> 0 commit votes",
            "block imported (own execution) -> 1",
        ],
        "commit_vote_v2 is cast only after this node's own execution of block 2",
    );
    for qc_first in [true, false] {
        let (mut engine, mut rx) = v6.node_engine(0);
        let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
        let ConsensusMessage::Proposal(p) = &proposal else {
            panic!("a proposal")
        };
        let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
        let pqc = v6
            .engine_message(v6.wire("prepare_qc_v2"))
            .expect("bridged");
        let mut events = vec![
            checked(block, parent),
            executed(parent, v6.identity.genesis_hash),
        ];
        events.insert(if qc_first { 0 } else { 2 }, ConsensusEvent::Message(pqc));
        engine
            .process_event(ConsensusEvent::Message(proposal))
            .expect("accepted");
        for event in events {
            engine.process_event(event).expect("processed");
        }
        assert_eq!(engine.locked_qc().view, 2, "locked on the PrepareQC");
        assert_eq!(commit_votes(&outputs(&mut rx)).len(), 0, "not executed");
        engine
            .process_event(executed(block, parent))
            .expect("the own execution");
        let cast = commit_votes(&outputs(&mut rx));
        assert_eq!(cast.len(), 1, "the own execution");
        let H2Message::CommitVote(want) = v6.wire("commit_vote_v2") else {
            panic!("a commit vote")
        };
        assert_eq!(cast[0].signature, want.signature, "commit_vote_v2");
    }
}

/// Our own steps beside `round1_gate`, without the deferred check:
/// proposal_v2 to validator 0. The proposal alone casts no vote, nor does block data without this node's execution (a bare
/// `BlockImported`, which n42-26 sends for cached data); the execution of the
/// block on its parent does, and the vote is gov5's prepare_vote_v2 byte for
/// byte.
#[test]
fn round1_waits_for_the_own_execution() {
    let v6 = load();
    let (mut engine, mut rx) = v6.engine(0);
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
    engine
        .process_event(ConsensusEvent::Message(proposal))
        .expect("proposal_v2 accepted");
    assert_eq!(
        votes(&outputs(&mut rx)).len(),
        0,
        "no Round 1 on the proposal"
    );
    engine
        .process_event(ConsensusEvent::BlockImported(block))
        .expect("cached data");
    assert_eq!(
        votes(&outputs(&mut rx)).len(),
        0,
        "no Round 1 on block data without its execution and parent"
    );
    engine
        .process_event(executed(block, parent))
        .expect("the execution");
    let cast = votes(&outputs(&mut rx));
    assert_eq!(cast.len(), 1, "Round 1 on the execution");
    let gov5 = v6.wire("prepare_vote_v2");
    let H2Message::Vote(want) = &gov5 else {
        panic!("a vote")
    };
    assert_eq!(
        (cast[0].view, cast[0].block_hash, cast[0].voter),
        (want.view, want.block_hash, want.voter)
    );
    assert_eq!(
        cast[0].signature, want.signature,
        "prepare_vote_v2 byte for byte"
    );
    let wire =
        consensus_to_h2_v4(v6.identity, &ConsensusMessage::Vote(cast[0].clone())).expect("to wire");
    assert_eq!(
        h2_v4::encode_gossip(&wire).expect("encodes"),
        hex(&v6.message("prepare_vote_v2")["gossipSnappy"]),
        "prepare_vote_v2 gossip bytes"
    );
}

/// Our own steps beside `round1_refused_block`: a block the execution layer
/// refuses gets no import event, so no prepare vote; a block executed on a parent other than
/// the justify block gets none either (AM19).
#[test]
fn round1_needs_an_execution_on_the_justify_block() {
    let v6 = load();
    let (mut engine, mut rx) = v6.engine(0);
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let block = p.block_hash;
    engine
        .process_event(ConsensusEvent::Message(proposal))
        .expect("accepted");
    engine
        .process_event(ConsensusEvent::BlockImported(block))
        .expect("cached data");
    assert!(
        votes(&outputs(&mut rx)).is_empty(),
        "no Round 1 on a block not executed"
    );
    engine
        .process_event(executed(block, B256::repeat_byte(0x99)))
        .expect("an execution on another parent");
    assert!(
        votes(&outputs(&mut rx)).is_empty(),
        "no Round 1 on a block that does not extend its justify block"
    );
}

/// Our own steps beside `round2_gate`: prepare_qc_v2 casts no commit vote on
/// block data alone; this node's execution of block 2 casts gov5's
/// commit_vote_v2, in all its bytes.
#[test]
fn round2_waits_for_the_own_execution() {
    let v6 = load();
    let (mut engine, mut rx) = v6.engine(0);
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
    engine
        .process_event(ConsensusEvent::Message(proposal))
        .expect("accepted");
    engine
        .process_event(ConsensusEvent::BlockImported(block))
        .expect("cached data");
    let _ = outputs(&mut rx);
    let pqc = v6
        .engine_message(v6.wire("prepare_qc_v2"))
        .expect("bridged");
    engine
        .process_event(ConsensusEvent::Message(pqc))
        .expect("prepare_qc_v2 accepted");
    assert_eq!(engine.locked_qc().view, 2, "locked on the PrepareQC");
    assert!(
        commit_votes(&outputs(&mut rx)).is_empty(),
        "no commit vote before this node's execution"
    );
    engine
        .process_event(executed(block, parent))
        .expect("the execution");
    let out = outputs(&mut rx);
    let cast = commit_votes(&out);
    assert_eq!(cast.len(), 1, "the commit vote on the own execution");
    let gov5 = v6.wire("commit_vote_v2");
    let H2Message::CommitVote(want) = &gov5 else {
        panic!("a commit vote")
    };
    assert_eq!(
        cast[0].signature, want.signature,
        "commit_vote_v2 byte for byte"
    );
    let wire = consensus_to_h2_v4(v6.identity, &ConsensusMessage::CommitVote(cast[0].clone()))
        .expect("to wire");
    assert_eq!(
        h2_v4::encode_gossip(&wire).expect("encodes"),
        hex(&v6.message("commit_vote_v2")["gossipSnappy"]),
        "commit_vote_v2 gossip bytes"
    );
    // The Round 1 vote of the same execution went out first.
    assert_eq!(
        votes(&out).len(),
        1,
        "Round 1 released by the same execution"
    );
}

fn resigned_proposal(
    v6: &V6,
    signer: u32,
    preimage: &[u8],
    mut edit: impl FnMut(&mut h2_wire::H2Proposal),
) -> ConsensusMessage {
    let mut wire = v6.wire("proposal_v2");
    let H2Message::Proposal(p) = &mut wire else {
        panic!("a proposal")
    };
    edit(p);
    p.proposer = signer;
    p.signature = v6.profile.sign(&v6.sks[signer as usize], preimage);
    v6.engine_message(wire).expect("bridged")
}

fn refused(engine: &mut ConsensusEngine, message: ConsensusMessage) -> String {
    engine
        .process_event(ConsensusEvent::Message(message))
        .expect_err("refused")
        .to_string()
}

/// `proposal_wrong_proposer`, `proposal_vote_domain_signature`,
/// `proposal_justify_foreign_set`.
#[test]
fn v6_proposal_refusals() {
    let v6 = load();
    for (case, input) in [
        (
            "proposal_wrong_proposer",
            "proposal_v2 signed by validator 3 (not leader(2))",
        ),
        (
            "proposal_vote_domain_signature",
            "proposal_v2 signed in the vote domain",
        ),
        (
            "proposal_justify_foreign_set",
            "proposal_v2 justified by a QC of a foreign 4-member set",
        ),
    ] {
        v6.case(case, input, &["deliver"], "no vote");
    }
    let H2Message::Proposal(p) = v6.wire("proposal_v2") else {
        panic!("a proposal")
    };
    let proposal_preimage =
        h2_v4_proposal_signing_message(v6.identity, p.view, p.block_hash, B256::ZERO);
    let vote_preimage = h2_v4_vote_signing_message(v6.identity, p.view, p.block_hash);

    let (mut engine, mut rx) = v6.engine(0);
    let err = refused(
        &mut engine,
        resigned_proposal(&v6, 3, &proposal_preimage, |_| {}),
    );
    v6.refused_as_written("proposal_wrong_proposer", &err);
    assert!(votes(&outputs(&mut rx)).is_empty());

    let (mut engine, mut rx) = v6.engine(0);
    let err = refused(
        &mut engine,
        resigned_proposal(&v6, 2, &vote_preimage, |_| {}),
    );
    v6.refused_as_written("proposal_vote_domain_signature", &err);
    assert!(votes(&outputs(&mut rx)).is_empty());

    let (mut engine, mut rx) = v6.engine(0);
    let justify_preimage =
        h2_v4_vote_signing_message(v6.identity, p.justify_qc.view, p.justify_qc.block_hash);
    let foreign = v6.aggregate(&foreign_keys(), &justify_preimage);
    let err = refused(
        &mut engine,
        resigned_proposal(&v6, 2, &proposal_preimage, |p| {
            p.justify_qc.aggregate_signature = foreign.clone()
        }),
    );
    v6.refused_as_written("proposal_justify_foreign_set", &err);
    assert!(votes(&outputs(&mut rx)).is_empty());
    assert_eq!(engine.locked_qc().view, 0, "the lock did not move");
}

/// `lock_refuses_lower_justify` and `lock_moves_to_higher_justify`: a view-3
/// proposal (leader 3) justified by the view-1 QC is refused by a node locked
/// on the view-2 PrepareQC; one on block 2 justified by that PrepareQC is
/// accepted by a node locked at view 1, which moves its lock to view 2.
#[test]
fn v6_lock_rules() {
    let v6 = load();
    v6.case(
        "lock_refuses_lower_justify",
        "view 3 proposal (leader 3) justified by the view-1 QC while locked on the view-2 PrepareQC",
        &["lock = PrepareQC(view 2, block 2)", "deliver"],
        "refused: justify.view < locked.view",
    );
    v6.case(
        "lock_moves_to_higher_justify",
        "view 3 proposal (leader 3) of a block on block 2, justified by the view-2 PrepareQC while locked at view 1",
        &["deliver", "block 2 imported", "block checked"],
        "accepted; the lock moves to view 2 and the prepare vote is cast",
    );
    let H2Message::Proposal(p2) = v6.wire("proposal_v2") else {
        panic!("a proposal")
    };
    let H2Message::PrepareQc(pqc2) = v6.wire("prepare_qc_v2") else {
        panic!("a PrepareQC")
    };
    let view1_qc = p2.justify_qc.clone();
    let block3 = B256::repeat_byte(0x33);
    let proposal3 = |justify: H2QuorumCertificate| {
        let mut wire = v6.wire("proposal_v2");
        let H2Message::Proposal(p) = &mut wire else {
            panic!("a proposal")
        };
        p.view = 3;
        p.block_hash = block3;
        p.justify_qc = justify;
        p.proposer = 3;
        p.signature = v6.profile.sign(
            &v6.sks[3],
            &h2_v4_proposal_signing_message(v6.identity, 3, block3, B256::ZERO),
        );
        v6.engine_message(wire).expect("bridged")
    };
    // A node that saw proposal_v2 and prepare_qc_v2: locked at view 2.
    let (mut engine, mut rx) = v6.engine(0);
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    engine
        .process_event(ConsensusEvent::Message(proposal))
        .expect("accepted");
    engine
        .process_event(executed(p2.block_hash, view1_qc.block_hash))
        .expect("the execution");
    let pqc = v6
        .engine_message(H2Message::PrepareQc(pqc2.clone()))
        .expect("bridged");
    engine
        .process_event(ConsensusEvent::Message(pqc))
        .expect("accepted");
    assert_eq!(engine.locked_qc().view, 2, "locked on the view-2 PrepareQC");
    // To view 3, where the proposal is judged: block 2's Decide.
    let decide = v6.engine_message(v6.wire("decide_v2")).expect("bridged");
    engine
        .process_event(ConsensusEvent::Message(decide))
        .expect("decide_v2");
    assert_eq!((engine.current_view(), engine.locked_qc().view), (3, 2));
    let _ = outputs(&mut rx);
    let err = refused(&mut engine, proposal3(view1_qc.clone()));
    v6.refused_as_written("lock_refuses_lower_justify", &err);
    engine
        .process_event(executed(block3, p2.block_hash))
        .expect("the execution");
    assert!(votes(&outputs(&mut rx)).is_empty(), "no vote in view 3");

    // Locked at view 1 (proposal_v2 seen, no PrepareQC yet): the view-3
    // proposal justified by the view-2 PrepareQC is accepted and the lock
    // moves; block 2 is imported and block 3 checked, and the prepare vote is
    // there at the latest after the own import of block 3 (the allowed
    // difference, see the module docs).
    let (mut engine, mut rx) = v6.node_engine(0);
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    engine
        .process_event(ConsensusEvent::Message(proposal))
        .expect("accepted");
    assert_eq!(engine.locked_qc().view, 1);
    engine
        .process_event(ConsensusEvent::Message(proposal3(pqc2.qc.clone())))
        .expect("accepted");
    assert_eq!(
        engine.current_view(),
        3,
        "the view-2 QC brings the node to view 3"
    );
    assert_eq!(engine.locked_qc().view, 2, "the lock moved to view 2");
    engine
        .process_event(executed(p2.block_hash, view1_qc.block_hash))
        .expect("block 2 imported");
    assert!(votes(&outputs(&mut rx)).is_empty(), "block 3 not checked");
    engine
        .process_event(checked(block3, p2.block_hash))
        .expect("block 3 checked");
    let mut cast = votes(&outputs(&mut rx));
    assert_eq!(cast.len(), 0, "this client also waits for its own import");
    engine
        .process_event(executed(block3, p2.block_hash))
        .expect("the own import");
    cast.extend(votes(&outputs(&mut rx)));
    let cast: Vec<_> = cast.iter().map(|v| (v.view, v.block_hash)).collect();
    assert_eq!(cast, [(3, block3)], "the prepare vote for view 3");
}

/// `prepare_qc_foreign_set`, `prepare_qc_legacy_domain`,
/// `prepare_qc_commit_domain`: each refused by the PrepareQC check.
#[test]
fn v6_prepare_qc_refusals() {
    let v6 = load();
    let H2Message::PrepareQc(pqc) = v6.wire("prepare_qc_v2") else {
        panic!("a PrepareQC")
    };
    let H2Message::Decide(decide) = v6.wire("decide_v2") else {
        panic!("a Decide")
    };
    let H2Message::Proposal(p2) = v6.wire("proposal_v2") else {
        panic!("a proposal")
    };
    let vote_preimage = h2_v4_vote_signing_message(v6.identity, pqc.view, pqc.block_hash);
    let legacy_preimage = h2_wire::gov5_prepare_signing_message(pqc.view, pqc.block_hash);
    let cases = [
        (
            "prepare_qc_foreign_set",
            v6.aggregate(&foreign_keys(), &vote_preimage),
        ),
        (
            "prepare_qc_legacy_domain",
            v6.aggregate(&v6.quorum_keys(), &legacy_preimage),
        ),
        (
            "prepare_qc_commit_domain",
            decide.commit_qc.aggregate_signature.clone(),
        ),
    ];
    let inputs = [
        "prepare_qc_v2 aggregated by a foreign 4-member set",
        "prepare_qc_v2 aggregated over the legacy (pre-H2-v4) preimage",
        "prepare_qc_v2 carrying the commit-domain aggregate of decide_v2",
    ];
    for ((name, aggregate), input) in cases.into_iter().zip(inputs) {
        v6.case(name, input, &["deliver"], "no commit vote");
        let mut bad = pqc.clone();
        bad.qc.aggregate_signature = aggregate;
        // The certificate check itself.
        let err = verify_qc_with_profile(&engine_qc(&bad.qc), &v6.set, v6.profile)
            .expect_err(name)
            .to_string();
        v6.refused_as_written(name, &err);
        // And on the engine, at the view it is for, with the block executed.
        let (mut engine, mut rx) = v6.engine(0);
        let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
        engine
            .process_event(ConsensusEvent::Message(proposal))
            .expect("accepted");
        engine
            .process_event(executed(pqc.block_hash, p2.justify_qc.block_hash))
            .expect("the execution");
        let _ = outputs(&mut rx);
        let message = v6
            .engine_message(H2Message::PrepareQc(bad))
            .expect("bridged");
        v6.refused_as_written(name, &refused(&mut engine, message));
        assert!(
            commit_votes(&outputs(&mut rx)).is_empty(),
            "{name}: no commit vote"
        );
        assert_eq!(engine.locked_qc().view, 1, "{name}: the lock did not move");
    }
}

/// `decide_valid`, `decide_prepare_domain`, `decide_foreign_set`,
/// `decide_wrong_width`.
#[test]
fn v6_decide_verdicts() {
    let v6 = load();
    for (case, input, outcome) in [
        (
            "decide_valid",
            "decide_v2",
            "block 2 committed; view advances to 3",
        ),
        (
            "decide_prepare_domain",
            "decide_v2 carrying the vote-domain aggregate of prepare_qc_v2",
            "not committed",
        ),
        (
            "decide_foreign_set",
            "decide_v2 aggregated by a foreign 4-member set",
            "not committed",
        ),
        (
            "decide_wrong_width",
            "decide_v2 with a 5-bit signer bitmap (not the genesis set's width)",
            "not committed (ErrProfile1CertSet)",
        ),
    ] {
        v6.case(case, input, &["deliver"], outcome);
    }
    let H2Message::Decide(decide) = v6.wire("decide_v2") else {
        panic!("a Decide")
    };
    let H2Message::PrepareQc(pqc) = v6.wire("prepare_qc_v2") else {
        panic!("a PrepareQC")
    };

    let (mut engine, mut rx) = v6.engine(0);
    engine
        .process_event(ConsensusEvent::Message(
            v6.engine_message(H2Message::Decide(decide.clone()))
                .expect("bridged"),
        ))
        .expect("decide_valid");
    let out = outputs(&mut rx);
    assert!(
        out.iter().any(|o| matches!(o, EngineOutput::BlockCommitted { block_hash, .. } if *block_hash == decide.block_hash)),
        "block 2 committed: {out:?}"
    );
    assert_eq!(engine.current_view(), 3, "the view advances to 3");

    let commit_preimage =
        h2_v4_commit_signing_message(v6.identity, decide.view, decide.block_hash, B256::ZERO);
    for (name, aggregate) in [
        ("decide_prepare_domain", pqc.qc.aggregate_signature.clone()),
        (
            "decide_foreign_set",
            v6.aggregate(&foreign_keys(), &commit_preimage),
        ),
    ] {
        let mut bad = decide.clone();
        bad.commit_qc.aggregate_signature = aggregate;
        let (mut engine, mut rx) = v6.engine(0);
        let err = refused(
            &mut engine,
            v6.engine_message(H2Message::Decide(bad)).expect("bridged"),
        );
        v6.refused_as_written(name, &err);
        assert!(
            !outputs(&mut rx)
                .iter()
                .any(|o| matches!(o, EngineOutput::BlockCommitted { .. })),
            "{name}: not committed"
        );
        assert_eq!(engine.current_view(), 1, "{name}: view unchanged");
    }

    // A 5-bit bitmap for a 4-member set: the wire and the bridge read it
    // (n42-26's bridge does not know the set), the engine refuses it against
    // the genesis set's width.
    let mut bad = decide.clone();
    bad.commit_qc.signers_bitmap = bitmap(5, 3);
    let (mut engine, mut rx) = v6.engine(0);
    let err = refused(
        &mut engine,
        v6.engine_message(H2Message::Decide(bad)).expect("bridged"),
    );
    v6.refused_as_written("decide_wrong_width", &err);
    assert!(
        !outputs(&mut rx)
            .iter()
            .any(|o| matches!(o, EngineOutput::BlockCommitted { .. })),
        "decide_wrong_width: not committed"
    );
}

fn new_view_with(v6: &V6, edit: impl FnOnce(&mut h2_wire::H2NewView)) -> ConsensusMessage {
    let mut wire = v6.wire("newview_tc_epoch_boundary");
    let H2Message::NewView(nv) = &mut wire else {
        panic!("a NewView")
    };
    edit(nv);
    v6.engine_message(wire).expect("bridged")
}

/// `tc_epoch_boundary_follower`, `tc_foreign_set`, `tc_wrong_next_view`,
/// `tc_leader_proposes_on_high_qc`.
#[test]
fn v6_timeout_certificate_verdicts() {
    let v6 = load();
    v6.case(
        "tc_epoch_boundary_follower",
        "newview_tc_epoch_boundary to validator 0 at view 1",
        &["deliver"],
        "accepted; view 10801 (the epoch boundary, set unchanged: the genesis set); lock = the TC's highQC (view 2)",
    );
    v6.case(
        "tc_foreign_set",
        "newview_tc_epoch_boundary with a TC aggregated by a foreign set",
        &["deliver"],
        "view unchanged",
    );
    v6.case(
        "tc_wrong_next_view",
        "a NewView for view 10802 carrying the TC of view 10800",
        &["deliver"],
        "view unchanged",
    );
    v6.case(
        "tc_leader_proposes_on_high_qc",
        "newview_tc_epoch_boundary to the leader of the boundary view, then a block is ready",
        &["deliver", "EventBlockReady"],
        "proposal_after_tc justified by the highest QC the TC carries",
    );
    let H2Message::NewView(nv) = v6.wire("newview_tc_epoch_boundary") else {
        panic!("a NewView")
    };
    let epoch_length = number(&v6.json["epochLength"]);
    assert_eq!(
        nv.view,
        epoch_length + 1,
        "the NewView lands one view past the TC (tenure 1)"
    );

    // The timeout the TC's members sent: its highQC is the view-2 PrepareQC.
    let H2Message::Timeout(timeout) = v6.wire("timeout_v10800") else {
        panic!("a timeout")
    };
    assert_eq!(timeout.view, nv.timeout_certificate.view);
    assert_eq!(timeout.high_qc, nv.timeout_certificate.high_qc);

    // Follower: view 10801, lock = the TC's highQC (view 2), set unchanged.
    let (mut engine, _rx) = v6.engine(0);
    engine
        .process_event(ConsensusEvent::Message(new_view_with(&v6, |_| {})))
        .expect("tc_epoch_boundary_follower");
    assert_eq!((engine.current_view(), engine.locked_qc().view), (10801, 2));
    assert_eq!(engine.current_view(), nv.view);
    assert_eq!(engine.locked_qc().view, nv.timeout_certificate.high_qc.view);
    assert_eq!(engine.validator_count(), 4, "the genesis set");

    // A TC aggregated by a foreign set.
    let timeout_preimage = h2_v4_timeout_signing_message(v6.identity, nv.timeout_certificate.view);
    let foreign = v6.aggregate(&foreign_keys(), &timeout_preimage);
    let (mut engine, _rx) = v6.engine(0);
    let err = refused(
        &mut engine,
        new_view_with(&v6, |nv| {
            nv.timeout_certificate.aggregate_signature = foreign
        }),
    );
    v6.refused_as_written("tc_foreign_set", &err);
    assert_eq!(engine.current_view(), 1, "view unchanged");

    // A NewView for view 10802 (signed by its leader) carrying the TC of 10800.
    let (mut engine, _rx) = v6.engine(0);
    let view = nv.view + 1;
    // Tenure 1: the leader of view v is validator v mod 4.
    let leader = (view % 4) as u32;
    let err = refused(
        &mut engine,
        new_view_with(&v6, |nv| {
            nv.view = view;
            nv.leader = leader;
            nv.signature = v6.profile.sign(
                &v6.sks[leader as usize],
                &h2_v4_new_view_signing_message(v6.identity, view),
            );
        }),
    );
    v6.refused_as_written("tc_wrong_next_view", &err);
    assert_eq!(engine.current_view(), 1, "view unchanged");

    // The leader of the boundary view proposes on the TC's highQC: gov5's
    // proposal_after_tc, byte for byte.
    let H2Message::Proposal(after) = v6.wire("proposal_after_tc") else {
        panic!("a proposal")
    };
    let (mut engine, mut rx) = v6.engine(after.proposer);
    assert_eq!((nv.view % 4) as u32, after.proposer);
    engine
        .process_event(ConsensusEvent::Message(new_view_with(&v6, |_| {})))
        .expect("the NewView");
    engine
        .process_event(ConsensusEvent::BlockReady(after.block_hash, None))
        .expect("block ready");
    let proposed: Vec<_> = outputs(&mut rx)
        .into_iter()
        .filter_map(|o| match o {
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(p)) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(proposed.len(), 1, "one proposal");
    let wire = consensus_to_h2_v4(
        v6.identity,
        &ConsensusMessage::Proposal(proposed[0].clone()),
    )
    .expect("to wire");
    assert_eq!(
        h2_wire::encode_message(&wire.message).expect("encodes"),
        hex(&v6.message("proposal_after_tc")["wire"]),
        "proposal_after_tc byte for byte"
    );
    assert_eq!(
        h2_v4::encode_gossip(&wire).expect("encodes"),
        hex(&v6.message("proposal_after_tc")["gossipSnappy"]),
        "proposal_after_tc gossip bytes"
    );
}

/// Every verdict case of the file is one of the tests above, with gov5's
/// verdict.
#[test]
fn v6_every_verdict_case_is_covered() {
    let covered = [
        ("round1_gate", "accepted"),
        ("round1_refused_block", "refused"),
        ("proposal_wrong_proposer", "refused"),
        ("proposal_vote_domain_signature", "refused"),
        ("proposal_justify_foreign_set", "refused"),
        ("lock_refuses_lower_justify", "refused"),
        ("lock_moves_to_higher_justify", "accepted"),
        ("round2_gate", "accepted"),
        ("prepare_qc_foreign_set", "refused"),
        ("prepare_qc_legacy_domain", "refused"),
        ("prepare_qc_commit_domain", "refused"),
        ("decide_prepare_domain", "refused"),
        ("decide_foreign_set", "refused"),
        ("decide_wrong_width", "refused"),
        ("decide_valid", "accepted"),
        ("tc_epoch_boundary_follower", "accepted"),
        ("tc_leader_proposes_on_high_qc", "accepted"),
        ("tc_foreign_set", "refused"),
        ("tc_wrong_next_view", "refused"),
    ];
    let v6 = load();
    let cases: Vec<(&str, &str)> = v6.json["verdicts"]
        .as_array()
        .expect("verdicts")
        .iter()
        .map(|v| {
            (
                v["case"].as_str().expect("case"),
                v["verdict"].as_str().expect("verdict"),
            )
        })
        .collect();
    assert_eq!(cases, covered);
}

/// A14: on Profile 1 only the H2-v4 chain-bound signing profile is
/// reachable; an engine left on the native or the gov5 legacy profile
/// refuses every event rather than sign or verify in another domain.
#[test]
fn v6_profile1_refuses_other_signing_profiles() {
    let v6 = load();
    for legacy in [false, true] {
        let (tx, _rx) = mpsc::channel(64);
        let mut engine =
            ConsensusEngine::new(0, v6.sks[0].clone(), v6.set.clone(), 24_000, 96_000, tx);
        engine.set_vote_rules(VoteRules::PROFILE1);
        if legacy {
            engine.enable_gov5_legacy_signing();
        }
        let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
        let err = engine
            .process_event(ConsensusEvent::Message(proposal))
            .expect_err("refused")
            .to_string();
        println!("legacy = {legacy}: {err}");
        assert!(err.contains("Profile 1"), "{err}");
        assert!(engine.on_timeout().is_err(), "no timeout signed either");
    }
}

/// AM5: the genesis set is fixed on Profile 1; a staged validator change is
/// refused where it enters.
#[test]
fn v6_profile1_refuses_validator_set_changes() {
    let v6 = load();
    let (mut engine, _rx) = v6.engine(0);
    let foreign = BlsSecretKey::key_gen(&[0xf9; 32]).expect("a key");
    let err = engine
        .propose_add_validator(ValidatorInfo {
            address: alloy_primitives::Address::with_last_byte(0xf9),
            bls_public_key: foreign.public_key(),
            p2p_peer_id: None,
        })
        .expect_err("refused");
    assert!(
        err.to_string().contains("dynamic validator changes"),
        "{err}"
    );
    let first = v6.json["validators"][0]["address"]
        .as_str()
        .expect("address")
        .parse()
        .expect("address");
    assert!(engine.propose_remove_validator(first).is_err());
}

// ------------------------------------------------------- Phase B (PR 6) --

/// Profile 1 with the deferred check (devlog-227): the check's pass alone
/// sends no Round-1 vote; the vote (gov5's, byte for byte) goes out once
/// this node's import is Valid as well, and the CommitVote follows the
/// execution.
#[test]
fn phase_b_round1_on_the_check_and_the_execution() {
    let v6 = load();
    let (mut engine, mut rx) = v6.engine(0);
    engine.set_round1_check_required(true);
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
    engine.process_event(ConsensusEvent::Message(proposal)).expect("accepted");
    assert!(votes(&outputs(&mut rx)).is_empty());
    engine
        .process_event(ConsensusEvent::BlockChecked { block_hash: block, parent_hash: parent })
        .expect("checked");
    assert!(votes(&outputs(&mut rx)).is_empty(), "Checked but not imported: no Round 1");
    engine.process_event(executed(block, parent)).expect("the execution");
    let cast = votes(&outputs(&mut rx));
    assert_eq!(cast.len(), 1, "Round 1 on the check and the execution");
    let H2Message::Vote(want) = v6.wire("prepare_vote_v2") else {
        panic!("a vote")
    };
    assert_eq!(cast[0].signature, want.signature, "prepare_vote_v2 byte for byte");

    let pqc = v6.engine_message(v6.wire("prepare_qc_v2")).expect("bridged");
    engine.process_event(ConsensusEvent::Message(pqc)).expect("prepare_qc_v2");
    let out = outputs(&mut rx);
    assert_eq!(commit_votes(&out).len(), 1, "the commit vote on the execution");
    assert!(votes(&out).is_empty(), "no second Round 1");
}

/// AM35 on Profile 1: the commit vote waits for this node's execution AND
/// for the block to be durable (the block journal). With the import done but
/// the block data not yet stageable, nothing is locked or sent; staging the
/// data then releases the commit vote, after the journal write and the lock.
#[test]
fn am35_commit_vote_waits_for_the_block_journal_after_the_execution() {
    #[derive(Debug, Default)]
    struct Journal {
        events: std::sync::Mutex<Vec<String>>,
        available: std::sync::atomic::AtomicBool,
    }
    impl n42_consensus::VoteLogWriter for Journal {
        fn record_vote(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("vote:{view}"));
            Ok(())
        }
        fn record_commit_vote(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("commit:{view}"));
            Ok(())
        }
        fn record_timeout(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("timeout:{view}"));
            Ok(())
        }
        fn record_vote_floor(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("floor:{view}"));
            Ok(())
        }
        fn record_lock(&self, qc: &QuorumCertificate) -> n42_consensus::error::ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("lock:{}", qc.view));
            Ok(())
        }
        fn ensure_block_durable(
            &self,
            view: u64,
            block_hash: B256,
        ) -> n42_consensus::error::ConsensusResult<n42_consensus::BlockDurability> {
            if self.available.load(std::sync::atomic::Ordering::SeqCst) {
                self.events.lock().unwrap().push(format!("block:{view}"));
                Ok(n42_consensus::BlockDurability::Durable)
            } else {
                Ok(n42_consensus::BlockDurability::Unavailable { missing: block_hash })
            }
        }
    }

    let v6 = load();
    let (mut engine, mut rx) = v6.engine(0);
    let journal = std::sync::Arc::new(Journal::default());
    engine.set_vote_log(journal.clone());
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
    engine.process_event(ConsensusEvent::Message(proposal)).expect("accepted");
    engine
        .process_event(ConsensusEvent::BlockChecked { block_hash: block, parent_hash: parent })
        .expect("checked");
    let pqc = v6.engine_message(v6.wire("prepare_qc_v2")).expect("bridged");
    engine.process_event(ConsensusEvent::Message(pqc)).expect("prepare_qc_v2");
    engine.process_event(executed(block, parent)).expect("the execution");
    assert!(
        commit_votes(&outputs(&mut rx)).is_empty(),
        "executed but not durable: no commit vote"
    );
    assert!(engine.holds_commit_vote_for(block));

    journal.available.store(true, std::sync::atomic::Ordering::SeqCst);
    engine
        .process_event(ConsensusEvent::BlockDataStaged(block))
        .expect("staged");
    let out = outputs(&mut rx);
    assert_eq!(commit_votes(&out).len(), 1, "the commit vote once the block is durable");
    let events = journal.events.lock().unwrap().clone();
    let view = commit_votes(&out)[0].view;
    assert_eq!(
        events[events.len() - 3..],
        [format!("block:{view}"), format!("lock:{view}"), format!("commit:{view}")]
    );
}

/// A check that names another parent than the justify block releases
/// nothing (AM19), and a check before the proposal counts on arrival once
/// the import is in as well (devlog-227: Checked alone never votes).
#[test]
fn phase_b_extends_rule_and_check_before_the_proposal() {
    let v6 = load();
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
    let other = B256::repeat_byte(0x99);

    let (mut engine, mut rx) = v6.engine(0);
    engine.set_round1_check_required(true);
    engine.process_event(ConsensusEvent::Message(proposal.clone())).expect("accepted");
    engine
        .process_event(ConsensusEvent::BlockChecked { block_hash: block, parent_hash: other })
        .expect("checked on another parent");
    engine.process_event(executed(block, other)).expect("executed on another parent");
    assert!(votes(&outputs(&mut rx)).is_empty(), "AM19");

    let (mut engine, mut rx) = v6.engine(0);
    engine.set_round1_check_required(true);
    engine
        .process_event(ConsensusEvent::BlockChecked { block_hash: block, parent_hash: parent })
        .expect("checked first");
    engine.process_event(ConsensusEvent::Message(proposal.clone())).expect("accepted");
    assert!(votes(&outputs(&mut rx)).is_empty(), "Checked but not imported: no Round 1");
    engine.process_event(executed(block, parent)).expect("the execution");
    assert_eq!(votes(&outputs(&mut rx)).len(), 1, "Round 1 once the import is in");

    let (mut engine, mut rx) = v6.engine(0);
    engine.set_round1_check_required(true);
    engine
        .process_event(ConsensusEvent::BlockChecked { block_hash: block, parent_hash: parent })
        .expect("checked first");
    engine.process_event(executed(block, parent)).expect("the execution");
    engine.process_event(ConsensusEvent::Message(proposal)).expect("accepted");
    assert_eq!(votes(&outputs(&mut rx)).len(), 1, "Round 1 on the proposal of a checked, imported block");
}

/// A block the check refused never gets Round 1, even once it executes
/// (gov5 votes on the check); its CommitVote on a quorum's PrepareQC still
/// follows this node's execution.
#[test]
fn phase_b_refused_block_gets_no_round1() {
    let v6 = load();
    let (mut engine, mut rx) = v6.engine(0);
    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
    engine.process_event(ConsensusEvent::Message(proposal)).expect("accepted");
    engine.process_event(ConsensusEvent::BlockRefused(block)).expect("refused");
    engine
        .process_event(ConsensusEvent::BlockChecked { block_hash: block, parent_hash: parent })
        .expect("a late pass is ignored");
    engine.process_event(executed(block, parent)).expect("the execution");
    assert!(votes(&outputs(&mut rx)).is_empty(), "no Round 1 for a refused block");
    let pqc = v6.engine_message(v6.wire("prepare_qc_v2")).expect("bridged");
    engine.process_event(ConsensusEvent::Message(pqc)).expect("prepare_qc_v2");
    assert_eq!(commit_votes(&outputs(&mut rx)).len(), 1, "commit vote on the own execution");
}

/// Off Profile 1 the check events change nothing.
#[test]
fn phase_b_check_events_are_profile1_only() {
    let v6 = load();
    let (mut engine, mut rx) = v6.engine(0);
    engine.set_vote_rules(VoteRules::TODAY);
    engine
        .process_event(ConsensusEvent::BlockChecked { block_hash: B256::repeat_byte(1), parent_hash: B256::ZERO })
        .expect("ignored");
    engine.process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1))).expect("ignored");
    assert!(outputs(&mut rx).is_empty());
}

impl V6 {
    /// A Profile-1 follower (AM6): the validators' rules and genesis set, a
    /// key outside the set and the index past its end.
    fn follower_engine(&self) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let (tx, rx) = mpsc::channel(4096);
        let key = BlsSecretKey::random().expect("a key");
        assert!(self.set.index_of_public_key(&key.public_key()).is_none());
        let mut engine = ConsensusEngine::new(self.set.len(), key, self.set.clone(), 24_000, 96_000, tx);
        engine.enable_h2_v4_signing(self.identity);
        engine.set_vote_rules(VoteRules::PROFILE1);
        engine.set_leader_schedule(LeaderSchedule {
            tenure: number(&self.json["leaderTenure"]),
            rotate_on_timeout_from: Some(0),
        });
        (engine, rx)
    }
}

/// Every consensus message an engine asked to send.
fn sent(out: &[EngineOutput]) -> Vec<&ConsensusMessage> {
    out.iter()
        .filter_map(|o| match o {
            EngineOutput::BroadcastMessage(m) | EngineOutput::SendToValidator(_, m) => Some(m),
            _ => None,
        })
        .collect()
}

/// AM6 follower on gov5's V6 messages: it follows the proposal, the
/// PrepareQC (lock) and the Decide (commit) exactly as a validator does,
/// checks every certificate against the genesis set, and signs nothing: no
/// Round-1 vote on the check or the import, no commit vote, no timeout, no
/// NewView, no proposal, never a leader.
#[test]
fn follower_follows_v6_and_sends_nothing() {
    let v6 = load();
    let (mut engine, mut rx) = v6.follower_engine();
    for view in 0..1_000 {
        assert!(!engine.is_leader_for_view(view), "a follower never leads (view {view})");
    }

    let proposal = v6.engine_message(v6.wire("proposal_v2")).expect("bridged");
    let ConsensusMessage::Proposal(p) = &proposal else {
        panic!("a proposal")
    };
    let (block, parent) = (p.block_hash, p.justify_qc.block_hash);
    engine.process_event(ConsensusEvent::Message(proposal)).expect("proposal_v2 accepted");
    engine
        .process_event(ConsensusEvent::BlockChecked { block_hash: block, parent_hash: parent })
        .expect("checked");
    engine.process_event(executed(block, parent)).expect("executed");
    let pqc = v6.engine_message(v6.wire("prepare_qc_v2")).expect("bridged");
    engine.process_event(ConsensusEvent::Message(pqc)).expect("prepare_qc_v2 accepted");
    assert_eq!(engine.locked_qc().view, 2, "locked on the PrepareQC like a validator");
    let decide = v6.engine_message(v6.wire("decide_v2")).expect("bridged");
    engine.process_event(ConsensusEvent::Message(decide)).expect("decide_v2 accepted");
    let out = outputs(&mut rx);
    assert!(
        out.iter().any(|o| matches!(o, EngineOutput::BlockCommitted { block_hash, .. } if *block_hash == block)),
        "block 2 committed on the Decide: {out:?}"
    );
    assert_eq!(engine.current_view(), 3);
    assert!(sent(&out).is_empty(), "no vote or commit vote: {:?}", sent(&out));

    // Pacemaker timeouts: no timeout message, however often.
    for _ in 0..3 {
        engine.on_timeout().expect("timeout");
    }
    assert!(sent(&outputs(&mut rx)).is_empty(), "no timeout message");

    // A TC moves it to the boundary view; it signs no NewView and, given a
    // block, proposes nothing.
    engine
        .process_event(ConsensusEvent::Message(new_view_with(&v6, |_| {})))
        .expect("the NewView");
    let H2Message::Proposal(after) = v6.wire("proposal_after_tc") else {
        panic!("a proposal")
    };
    engine
        .process_event(ConsensusEvent::BlockReady(after.block_hash, None))
        .expect("block ready");
    assert!(sent(&outputs(&mut rx)).is_empty(), "no NewView, no proposal");

    // E13: a Decide whose CommitQC is not the genesis set's is refused.
    let H2Message::Decide(decide) = v6.wire("decide_v2") else {
        panic!("a Decide")
    };
    let preimage =
        h2_v4_commit_signing_message(v6.identity, decide.view, decide.block_hash, B256::ZERO);
    let mut foreign = decide.clone();
    foreign.commit_qc.aggregate_signature = v6.aggregate(&foreign_keys(), &preimage);
    let (mut engine, mut rx) = v6.follower_engine();
    let err = refused(&mut engine, v6.engine_message(H2Message::Decide(foreign)).expect("bridged"));
    assert!(err.contains("invalid quorum certificate for view 2"), "{err}");
    assert!(!outputs(&mut rx).iter().any(|o| matches!(o, EngineOutput::BlockCommitted { .. })));
    assert_eq!(engine.current_view(), 1);
}
