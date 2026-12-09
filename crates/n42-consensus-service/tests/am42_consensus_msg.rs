//! AM42 transport (`/rpc/consensus_msg/1/ssz_snappy`, vector V13): for the
//! same envelope bytes, the rpc path and the gossip path agree. The rpc
//! receiver answers 0 exactly when the gossip path accepts the bytes (AM36)
//! and the engine takes the Timeout, and 1 when the engine refuses its
//! signature; and a Timeout taken over rpc then goes to the engine without
//! a second signature check.

use std::time::{Duration, Instant};

use alloy_primitives::B256;
use n42_chainspec::ValidatorInfo;
use n42_consensus::{ConsensusEngine, ConsensusEvent, LeaderSchedule, ValidatorSet, VoteRules};
use n42_network::PeerId;
use n42_network::consensus_msg::{
    Committees, ConsensusMsgReceiver, RESULT_INVALID, RESULT_TAKEN, ReceiveContext, Received,
    rate_limit_window, verify_slots, verify_timeout_signature,
};
use n42_network::h2_v4::{self, H2V4Envelope};
use n42_network::{consensus_from_h2_v4, consensus_to_h2_v4};
use n42_primitives::consensus::{
    ConsensusMessage, H2V4ChainIdentity, QuorumCertificate, TimeoutMessage,
    h2_v4_timeout_signing_message,
};
use n42_primitives::{BlsPublicKey, BlsSecretKey};
use serde_json::Value;
use tokio::sync::mpsc;

fn json(path: &str) -> Value {
    let full = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    serde_json::from_slice(&std::fs::read(full).expect("vector")).expect("json")
}

fn hex(value: &Value) -> Vec<u8> {
    alloy_primitives::hex::decode(value.as_str().expect("hex")).expect("hex")
}

/// Chain 94 at V13's genesis, with the V1/V6 test keys (V13's sender is
/// index 1 of them).
struct Setup {
    identity: H2V4ChainIdentity,
    sks: Vec<BlsSecretKey>,
    set: ValidatorSet,
}

fn setup() -> Setup {
    let v13 = json("../n42-network/testdata/am42/consensus_msg.json");
    let v6 = json("../n42-chainspec/testdata/profile1/V6/consensus_messages_v6.json");
    let identity = H2V4ChainIdentity {
        chain_id: v13["chainId"].as_u64().unwrap(),
        genesis_hash: B256::from_slice(&hex(&v13["genesisHash"])),
    };
    let mut sks = Vec::new();
    let mut infos = Vec::new();
    for v in v6["validators"].as_array().unwrap() {
        let sk = BlsSecretKey::from_bytes(&hex(&v["blsSecretKey"]).try_into().unwrap()).unwrap();
        infos.push(ValidatorInfo {
            address: v["address"].as_str().unwrap().parse().unwrap(),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        });
        sks.push(sk);
    }
    assert_eq!(
        sks[1].public_key().to_bytes().to_vec(),
        hex(&v13["sender"]["blsPublicKey"]),
        "V13's sender is the V6 key at index 1"
    );
    Setup {
        identity,
        sks,
        set: ValidatorSet::new(&infos, 1),
    }
}

impl Setup {
    fn engine(&self) -> (ConsensusEngine, mpsc::Receiver<n42_consensus::EngineOutput>) {
        let (tx, rx) = mpsc::channel(4096);
        let mut engine =
            ConsensusEngine::new(0, self.sks[0].clone(), self.set.clone(), 12_000, 96_000, tx);
        engine.enable_h2_v4_signing(self.identity);
        engine.set_vote_rules(VoteRules::PROFILE1);
        engine.set_leader_schedule(LeaderSchedule {
            tenure: 1,
            rotate_on_timeout_from: Some(0),
        });
        (engine, rx)
    }

    fn keys(&self) -> Vec<BlsPublicKey> {
        self.set.all_public_keys().into_iter().cloned().collect()
    }

    /// Member `sender`'s Timeout for `view`, its signature over `signed_view`.
    fn timeout(&self, view: u64, sender: u32, signed_view: u64) -> H2V4Envelope {
        let message = ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender,
            signature: self.sks[sender as usize]
                .sign_h2_v4(&h2_v4_timeout_signing_message(self.identity, signed_view)),
        });
        consensus_to_h2_v4(self.identity, &message).expect("converts")
    }

    fn ctx(&self) -> ReceiveContext {
        ReceiveContext {
            identity: self.identity,
            window: rate_limit_window(Duration::from_secs(12)),
        }
    }
}

/// The rpc receiver's answer for `bytes` from a fresh peer.
fn rpc_answer(setup: &Setup, bytes: &[u8]) -> (u8, Option<[u8; 48]>) {
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
    let slots = verify_slots();
    let committees = Committees::Fixed(std::sync::Arc::new(setup.keys()));
    match receiver.receive(
        PeerId::random(),
        bytes,
        Instant::now(),
        setup.ctx(),
        &committees,
        &slots,
    ) {
        Received::Answer(code) => (code, None),
        Received::Verify(envelope, keys, _permit) => {
            let key = verify_timeout_signature(setup.identity, &keys, &envelope);
            (receiver.finish(key.is_some()), key)
        }
    }
}

/// The gossip path for the same bytes: the topic's decode and AM36 field
/// checks (forwarding), then the engine's own verdict.
fn gossip_takes(setup: &Setup, bytes: &[u8]) -> bool {
    let compressed =
        h2_v4::encode_gossip(&h2_v4::decode_envelope(bytes, setup.identity).unwrap()).unwrap();
    let envelope = h2_v4::decode_gossip(&compressed, setup.identity).expect("gossip decodes");
    assert!(
        n42_network::gossipsub::profile1::h2_fields_in_range(&envelope.message).is_ok(),
        "AM36 accepts the bytes on the topic"
    );
    let (mut engine, _rx) = setup.engine();
    engine
        .process_event(ConsensusEvent::Message(
            consensus_from_h2_v4(envelope).expect("converts"),
        ))
        .is_ok()
}

#[test]
fn rpc_and_gossip_agree_on_the_same_timeout_bytes() {
    let setup = setup();
    let (engine, _rx) = setup.engine();
    let view = engine.current_view();
    for (sender, signed_view, expected) in [
        (1, view, RESULT_TAKEN),
        (2, view, RESULT_TAKEN),
        (1, view + 1, RESULT_INVALID),
    ] {
        let bytes = h2_v4::encode_envelope(&setup.timeout(view, sender, signed_view)).unwrap();
        let (code, _) = rpc_answer(&setup, &bytes);
        assert_eq!(code, expected, "sender {sender} signed {signed_view}");
        assert_eq!(
            code == RESULT_TAKEN,
            gossip_takes(&setup, &bytes),
            "sender {sender} signed {signed_view}: the engine agrees"
        );
    }
}

/// V13's own two envelopes: the rpc answers 0 and 1, and both pass the
/// gossip topic's AM36 checks (on gossip the signature is the engine's to
/// judge; the engine is not run here, V13's view is far ahead of it).
#[test]
fn the_v13_envelopes_get_their_rpc_answers_and_pass_the_topic_checks() {
    let setup = setup();
    let v13 = json("../n42-network/testdata/am42/consensus_msg.json");
    for (name, expected) in [
        ("timeout", RESULT_TAKEN),
        ("timeout_corrupted_signature", RESULT_INVALID),
    ] {
        let bytes = hex(&v13["messages"][name]["envelope"]);
        assert_eq!(rpc_answer(&setup, &bytes).0, expected, "{name}");
        let envelope = h2_v4::decode_gossip(
            &h2_v4::encode_gossip(&h2_v4::decode_envelope(&bytes, setup.identity).unwrap())
                .unwrap(),
            setup.identity,
        )
        .unwrap();
        assert!(n42_network::gossipsub::profile1::h2_fields_in_range(&envelope.message).is_ok());
    }
}

/// A Timeout taken over rpc reaches the engine with the key that verified
/// it, and the engine collects it.
#[test]
fn a_timeout_taken_over_rpc_is_collected_by_the_engine() {
    let setup = setup();
    let (mut engine, _rx) = setup.engine();
    let view = engine.current_view();
    let bytes = h2_v4::encode_envelope(&setup.timeout(view, 2, view)).unwrap();
    let (code, key) = rpc_answer(&setup, &bytes);
    assert_eq!(code, RESULT_TAKEN);
    let envelope = h2_v4::decode_envelope(&bytes, setup.identity).unwrap();
    let ConsensusMessage::Timeout(timeout) = consensus_from_h2_v4(envelope).unwrap() else {
        panic!("a Timeout");
    };
    engine
        .process_authenticated_message(engine.timeout_checked_off_loop(timeout, key.unwrap()))
        .expect("collected");
    assert_eq!(engine.timeouts_held(view), 1);
}

/// The engine does not check the sender signature again for a Timeout the
/// receiver checked, but only for exactly that Timeout and while the key
/// that verified it is the sender's: with any other key it checks, and
/// refuses a bad signature. The skip is a contract: a proof built from a
/// Timeout with a bad signature and the sender's key is trusted (only a
/// receiver bug could build one; the receiver answers 1 for it).
#[test]
fn the_engine_skips_the_second_check_only_for_the_senders_key() {
    let setup = setup();
    let (engine, _rx) = setup.engine();
    let view = engine.current_view();
    let timeout = |signed_view: u64| match consensus_from_h2_v4(setup.timeout(view, 2, signed_view))
        .unwrap()
    {
        ConsensusMessage::Timeout(timeout) => timeout,
        _ => unreachable!(),
    };
    // The sender's key, on the Timeout it verified: collected.
    let (mut engine, _rx) = setup.engine();
    let own = setup.sks[2].public_key().to_bytes();
    engine
        .process_authenticated_message(engine.timeout_checked_off_loop(timeout(view), own))
        .expect("collected");
    assert_eq!(engine.timeouts_held(view), 1);
    // A bad signature, with a proof built from that same Timeout and the
    // sender's key: not checked again, collected (contract only).
    let (mut engine, _rx) = setup.engine();
    engine
        .process_authenticated_message(engine.timeout_checked_off_loop(timeout(view + 1), own))
        .expect("trusted by contract");
    assert_eq!(engine.timeouts_held(view), 1);
    // Another member's key, on a bad signature: checked here, refused.
    let (mut engine, _rx) = setup.engine();
    let other = setup.sks[3].public_key().to_bytes();
    let result = engine
        .process_authenticated_message(engine.timeout_checked_off_loop(timeout(view + 1), other));
    assert!(
        matches!(
            result,
            Err(n42_consensus::N42ConsensusError::InvalidSignature {
                validator_index: 2,
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(engine.timeouts_held(view), 0);
}
