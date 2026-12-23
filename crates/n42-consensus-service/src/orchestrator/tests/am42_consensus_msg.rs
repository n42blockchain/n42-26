//! AM42 transport through the orchestrator: the delivered-to-engine set
//! between the rpc receiver and gossip, the receiver's live settings, and
//! the sender of this node's own Timeouts.

use super::*;
use crate::profile1_header::Profile1ImportGate;
use n42_chainspec::profile1::profile1_chain_spec;
use n42_primitives::consensus::h2_v4_timeout_signing_message;

pub(super) fn gate() -> Profile1ImportGate {
    gate_of(&[])
}

/// The gate of a chain whose first members have these keys.
pub(super) fn gate_of(keys: &[n42_primitives::BlsPublicKey]) -> Profile1ImportGate {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let (_, mut config, genesis) = profile1_chain_spec(&json).unwrap();
    for (validator, key) in config.validators.iter_mut().zip(keys) {
        validator.bls_key = key.clone();
    }
    Profile1ImportGate::new(&config, genesis).unwrap()
}

/// Member 0 of a four-member Profile-1 set, on H2-v4.
fn orchestrator() -> (ConsensusService, MockConsensusNetwork) {
    orchestrator_as(true, false)
}

/// Member 0 of a four-member set on H2-v4: Profile 1 or not, follower or
/// not.
fn orchestrator_as(profile1: bool, follower: bool) -> (ConsensusService, MockConsensusNetwork) {
    let (mut engine, output_rx) = make_test_engine_with_validator_count(4, 0);
    if profile1 {
        engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    }
    let network = MockConsensusNetwork::default();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    let mut orch =
        ConsensusService::new(engine, Arc::new(network.clone()), net_event_rx, output_rx)
            .with_h2_v4_participant(test_h2_identity());
    if profile1 {
        orch = orch.with_profile1_gate(gate());
    }
    if follower {
        orch = orch.with_follower();
    }
    (orch, network)
}

/// Member `sender`'s Timeout for the engine's current view.
fn timeout_envelope(orch: &ConsensusService, sender: u8) -> n42_network::h2_v4::H2V4Envelope {
    let identity = test_h2_identity();
    let view = orch.engine.current_view();
    let message = ConsensusMessage::Timeout(TimeoutMessage {
        view,
        high_qc: QuorumCertificate::genesis(),
        sender: u32::from(sender),
        signature: test_key(sender).sign_h2_v4(&h2_v4_timeout_signing_message(identity, view)),
    });
    n42_network::consensus_to_h2_v4(identity, &message).unwrap()
}

fn rpc_event(envelope: &n42_network::h2_v4::H2V4Envelope, sender: u8) -> NetworkEvent {
    NetworkEvent::ConsensusMsgTimeout {
        source: PeerId::random(),
        envelope: Box::new(envelope.clone()),
        verified_key: test_key(sender).public_key().to_bytes(),
    }
}

fn gossip_event(envelope: &n42_network::h2_v4::H2V4Envelope) -> NetworkEvent {
    NetworkEvent::H2V4Message {
        source: PeerId::random(),
        envelope: Box::new(envelope.clone()),
    }
}

#[tokio::test]
async fn an_rpc_delivery_then_the_gossip_copy_reaches_the_engine_once() {
    let (mut orch, _network) = orchestrator();
    let view = orch.engine.current_view();
    let envelope = timeout_envelope(&orch, 2);
    orch.handle_consensus_event_batch(vec![rpc_event(&envelope, 2)])
        .await;
    assert_eq!(orch.consensus_msg.rpc_delivered, 1);
    assert_eq!(
        orch.engine.timeouts_held(view),
        1,
        "the engine collected it"
    );
    // The gossip copy was validated and forwarded by the network already;
    // here it only does not reach the engine a second time.
    orch.handle_consensus_event_batch(vec![gossip_event(&envelope)])
        .await;
    assert_eq!(orch.consensus_msg.gossip_not_redelivered, 1);
    assert_eq!(orch.engine.timeouts_held(view), 1);
}

#[tokio::test]
async fn a_gossip_delivery_then_the_rpc_copy_reaches_the_engine_once() {
    let (mut orch, _network) = orchestrator();
    let view = orch.engine.current_view();
    let envelope = timeout_envelope(&orch, 3);
    orch.handle_consensus_event_batch(vec![gossip_event(&envelope)])
        .await;
    assert_eq!(orch.consensus_msg.gossip_not_redelivered, 0);
    assert_eq!(
        orch.engine.timeouts_held(view),
        1,
        "the engine collected it"
    );
    orch.handle_consensus_event_batch(vec![rpc_event(&envelope, 3)])
        .await;
    assert_eq!(orch.consensus_msg.rpc_delivered, 0);
    assert_eq!(orch.consensus_msg.rpc_not_redelivered, 1);
    assert_eq!(orch.engine.timeouts_held(view), 1);
}

/// The delivered set is filled only after the engine keeps the Timeout: an
/// rpc copy the engine refuses (a bad signature, with the proof naming
/// another member's key, so the engine checks it itself) leaves it empty,
/// and gossip copies still reach the engine.
#[tokio::test]
async fn a_copy_the_engine_does_not_keep_does_not_hold_back_the_other_path() {
    let (mut orch, _network) = orchestrator();
    let view = orch.engine.current_view();
    let envelope = timeout_envelope(&orch, 2);
    let bad = {
        let identity = test_h2_identity();
        let message = ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: 2,
            signature: test_key(2).sign_h2_v4(&h2_v4_timeout_signing_message(identity, view + 9)),
        });
        n42_network::consensus_to_h2_v4(identity, &message).unwrap()
    };
    let mut bad_event = rpc_event(&bad, 2);
    if let NetworkEvent::ConsensusMsgTimeout { verified_key, .. } = &mut bad_event {
        *verified_key = test_key(3).public_key().to_bytes();
    }
    orch.handle_consensus_event_batch(vec![bad_event]).await;
    assert_eq!(orch.consensus_msg.rpc_delivered, 0);
    assert!(orch.consensus_msg.delivered.is_empty());
    assert_eq!(orch.engine.timeouts_held(view), 0);
    // The same bytes on gossip are not held back (the engine judges them
    // again and refuses them again), and a valid copy is collected.
    orch.handle_consensus_event_batch(vec![gossip_event(&bad)])
        .await;
    assert_eq!(orch.consensus_msg.gossip_not_redelivered, 0);
    orch.handle_consensus_event_batch(vec![gossip_event(&envelope)])
        .await;
    assert_eq!(orch.engine.timeouts_held(view), 1);
    assert_eq!(orch.consensus_msg.delivered.len(), 1);
}

/// A far-future Timeout the engine does not keep (beyond its buffer, no
/// certificate to jump with) does not fill the delivered set.
#[tokio::test]
async fn a_far_future_timeout_the_engine_does_not_keep_does_not_fill_the_set() {
    let (mut orch, _network) = orchestrator();
    let far = orch.engine.current_view() + 10_000;
    let identity = test_h2_identity();
    let message = ConsensusMessage::Timeout(TimeoutMessage {
        view: far,
        high_qc: QuorumCertificate::genesis(),
        sender: 2,
        signature: test_key(2).sign_h2_v4(&h2_v4_timeout_signing_message(identity, far)),
    });
    let envelope = n42_network::consensus_to_h2_v4(identity, &message).unwrap();
    orch.handle_consensus_event_batch(vec![rpc_event(&envelope, 2)])
        .await;
    assert!(!orch.engine.keeps_timeout(far, 2));
    assert!(orch.consensus_msg.delivered.is_empty());
    assert_eq!(orch.consensus_msg.rpc_delivered, 0);
}

/// A Timeout from the receiver is collected by the engine: two members'
/// Timeouts over rpc and this node's own make the TC (quorum 3 of 4).
#[tokio::test]
async fn timeouts_taken_over_rpc_form_the_tc() {
    let (mut orch, _network) = orchestrator();
    let view = orch.engine.current_view();
    orch.engine.on_timeout().unwrap();
    assert_eq!(orch.engine.current_view(), view, "one Timeout is not a TC");
    for sender in [2u8, 3] {
        let envelope = {
            let identity = test_h2_identity();
            let message = ConsensusMessage::Timeout(TimeoutMessage {
                view,
                high_qc: QuorumCertificate::genesis(),
                sender: u32::from(sender),
                signature: test_key(sender)
                    .sign_h2_v4(&h2_v4_timeout_signing_message(identity, view)),
            });
            n42_network::consensus_to_h2_v4(identity, &message).unwrap()
        };
        orch.handle_consensus_event_batch(vec![rpc_event(&envelope, sender)])
            .await;
    }
    assert_eq!(orch.consensus_msg.rpc_delivered, 2);
    assert!(orch.engine.current_view() > view, "the TC moved the view");
}

#[tokio::test]
async fn the_receiver_gets_the_live_base_and_the_members_keys() {
    let (mut orch, network) = orchestrator();
    orch.consensus_msg_sync();
    assert_eq!(
        *network.consensus_msg_base_eff.lock().unwrap(),
        Some(orch.engine.pacemaker().timeout_duration(0))
    );
    assert_eq!(*network.consensus_msg_keys.lock().unwrap(), 4);
    assert_eq!(
        orch.consensus_msg.delivered.ttl(),
        orch.engine.pacemaker().timeout_duration(0) / 2
    );
}

#[tokio::test]
async fn this_nodes_own_timeout_also_goes_over_rpc() {
    let (mut orch, network) = orchestrator();
    orch.engine.on_timeout().unwrap();
    let outputs: Vec<_> = std::iter::from_fn(|| orch.output_rx.try_recv().ok()).collect();
    for output in outputs {
        orch.handle_engine_output(output).await;
    }
    let sent = network.consensus_msgs.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(matches!(
        &sent[0].message,
        n42_network::h2_wire::H2Message::Timeout(t) if t.sender == 0
    ));
}

/// In one batch, the copies of one Timeout from both gossip topics and from
/// rpc reach the engine once: the delivered set is read per event when it
/// is handled, after the earlier copy was kept.
#[tokio::test]
async fn copies_in_one_batch_reach_the_engine_once() {
    let (mut orch, _network) = orchestrator();
    let view = orch.engine.current_view();
    let envelope = timeout_envelope(&orch, 2);
    orch.handle_consensus_event_batch(vec![
        gossip_event(&envelope),
        NetworkEvent::Gov5H2Message {
            source: PeerId::random(),
            message: Box::new(envelope.message.clone()),
        },
        rpc_event(&envelope, 2),
    ])
    .await;
    assert_eq!(orch.engine.timeouts_held(view), 1);
    assert_eq!(orch.consensus_msg.gossip_not_redelivered, 1);
    assert_eq!(orch.consensus_msg.rpc_not_redelivered, 1);
    assert_eq!(orch.consensus_msg.rpc_delivered, 0);

    // rpc first, then both gossip copies, in one batch.
    let (mut orch, _network) = orchestrator();
    let envelope = timeout_envelope(&orch, 3);
    orch.handle_consensus_event_batch(vec![
        rpc_event(&envelope, 3),
        gossip_event(&envelope),
        NetworkEvent::Gov5H2Message {
            source: PeerId::random(),
            message: Box::new(envelope.message.clone()),
        },
    ])
    .await;
    assert_eq!(orch.engine.timeouts_held(view), 1);
    assert_eq!(orch.consensus_msg.rpc_delivered, 1);
    assert_eq!(orch.consensus_msg.gossip_not_redelivered, 2);
}

/// AM42 runs on Profile 1 only (n42-52, 2026-12-08): off Profile 1, and on
/// a Profile-1 follower, this node's own Timeout goes out on gossip only,
/// the receiver is given no settings, and the delivered set stays empty
/// (Timeouts from either path go to the engine as before).
#[tokio::test]
async fn off_profile1_and_on_followers_the_transport_is_off() {
    for (profile1, follower) in [(false, false), (true, true)] {
        let case = format!("profile1 {profile1}, follower {follower}");
        let (mut orch, network) = orchestrator_as(profile1, follower);
        assert!(!orch.consensus_msg_enabled(), "{case}");
        let view = orch.engine.current_view();

        // This node's own Timeout: through the engine output path, and
        // directly into the sender hook.
        let _ = orch.engine.on_timeout();
        let outputs: Vec<_> = std::iter::from_fn(|| orch.output_rx.try_recv().ok()).collect();
        for output in outputs {
            orch.handle_engine_output(output).await;
        }
        let identity = test_h2_identity();
        let own = ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: 0,
            signature: test_key(0).sign_h2_v4(&h2_v4_timeout_signing_message(identity, view)),
        });
        orch.consensus_msg_send_own_timeout(&own);
        assert!(
            network.consensus_msgs.lock().unwrap().is_empty(),
            "{case}: nothing sent over rpc"
        );

        // No receiver settings pushed.
        orch.consensus_msg_sync();
        assert_eq!(
            *network.consensus_msg_base_eff.lock().unwrap(),
            None,
            "{case}"
        );
        assert_eq!(*network.consensus_msg_keys.lock().unwrap(), 0, "{case}");

        // Gossip and rpc Timeouts leave the delivered set untouched.
        let envelope = timeout_envelope(&orch, 2);
        orch.handle_consensus_event_batch(vec![gossip_event(&envelope), rpc_event(&envelope, 2)])
            .await;
        assert!(orch.consensus_msg.delivered.is_empty(), "{case}");
        assert_eq!(orch.consensus_msg.rpc_delivered, 0, "{case}");
        assert_eq!(orch.consensus_msg.rpc_not_redelivered, 0, "{case}");
        assert_eq!(orch.consensus_msg.gossip_not_redelivered, 0, "{case}");
    }
}

/// Case (ii) of the 2026-12-09 ruling ("no committee for the view" answers
/// 2) cannot arise on Profile 1, the only line that serves the protocol: the
/// set is the genesis set in every epoch (AM5), and the engine refuses a set
/// change where it enters. So the one set the node layer hands to the
/// receiver is the committee of every view: a Timeout for a view many epochs
/// ahead, in the next epoch, or in a past epoch outside the kept history is
/// checked against the keys the engine itself would use, and gets 0 or 1.
#[tokio::test]
async fn on_profile1_one_set_is_the_committee_of_every_view() {
    use n42_network::consensus_msg::{
        Committees, ConsensusMsgReceiver, RESULT_INVALID, RESULT_TAKEN, ReceiveContext, Received,
        rate_limit_window, verify_slots, verify_timeout_signature,
    };

    let (mut orch, network) = orchestrator();
    // Epochs of three views, membership fixed, as `main` builds the epoch
    // manager of a Profile-1 node; then eight boundaries crossed.
    let set = orch.engine.epoch_manager().current_validator_set().clone();
    let mut epochs = n42_consensus::EpochManager::with_epoch_length_and_history(set, 3, 2);
    epochs.set_fixed_membership(true);
    for _ in 0..8 {
        assert!(epochs.carry_epoch_forward());
    }
    assert_eq!(epochs.current_epoch(), 8);
    assert!(
        epochs.historical_epoch_count() <= 2,
        "old epochs are trimmed"
    );
    *orch.engine.epoch_manager_mut() = epochs;

    // A set change is refused where it enters.
    let newcomer = n42_chainspec::ValidatorInfo {
        address: Address::repeat_byte(0xEE),
        bls_public_key: test_key(9).public_key(),
        p2p_peer_id: None,
    };
    assert!(orch.engine.propose_add_validator(newcomer).is_err());
    assert!(!orch.engine.epoch_manager().has_staged_next());

    orch.consensus_msg_sync();
    let pushed = network.consensus_msg_key_list.lock().unwrap().clone();
    assert_eq!(pushed.len(), 4);
    let committees = Committees::Fixed(Arc::new(pushed.clone()));

    let identity = test_h2_identity();
    let ctx = ReceiveContext {
        identity,
        window: rate_limit_window(orch.engine.pacemaker().timeout_duration(0)),
    };
    let slots = verify_slots();
    // Epoch 0 (trimmed from the history), the current epoch, the next one,
    // and one about 10^15 epochs ahead.
    for view in [2u64, 26, 29, 3_000_000_000_000_001] {
        // The engine's own committee for the view is the pushed set.
        let engine_set = orch
            .engine
            .epoch_manager()
            .known_validator_set_for_view(view)
            .expect("fixed membership knows every view");
        let engine_keys: Vec<_> = engine_set.all_public_keys().into_iter().cloned().collect();
        assert_eq!(engine_keys, pushed, "view {view}");

        // Signed by member 2 (0), and by another key in member 2's name (1).
        for (signer, expected) in [(2u8, RESULT_TAKEN), (3u8, RESULT_INVALID)] {
            let message = ConsensusMessage::Timeout(TimeoutMessage {
                view,
                high_qc: QuorumCertificate::genesis(),
                sender: 2,
                signature: test_key(signer)
                    .sign_h2_v4(&h2_v4_timeout_signing_message(identity, view)),
            });
            let envelope = n42_network::consensus_to_h2_v4(identity, &message).unwrap();
            let bytes = n42_network::h2_v4::encode_envelope(&envelope).unwrap();
            let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
            let got = match receiver.receive(
                PeerId::random(),
                &bytes,
                std::time::Instant::now(),
                ctx,
                &committees,
                &slots,
            ) {
                Received::Answer(code) => panic!("view {view}: answered {code} before the check"),
                Received::Verify(envelope, keys, _permit) => {
                    receiver.finish(verify_timeout_signature(identity, &keys, &envelope).is_some())
                }
            };
            assert_eq!(got, expected, "view {view}, signer {signer}");
        }
    }
}
