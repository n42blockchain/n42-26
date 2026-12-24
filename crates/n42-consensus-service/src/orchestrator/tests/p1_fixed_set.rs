//! AM5: a Profile-1 chain runs its genesis validator set in every epoch.
//! The start-up check of the consensus snapshot
//! ([`crate::persistence::profile1_snapshot_names_genesis_set`]) against what
//! a running Profile-1 node really writes, and against snapshots that name
//! another set.

use super::*;
use crate::persistence::{
    ConsensusSnapshot, load_consensus_state, profile1_snapshot_names_genesis_set,
    save_consensus_state,
};
use crate::profile1_header::Profile1ImportGate;
use n42_chainspec::profile1::profile1_chain_spec;
use n42_primitives::consensus::h2_v4_timeout_signing_message;

pub(super) fn gate() -> Profile1ImportGate {
    gate_with(|_| {})
}

pub(super) fn gate_with(
    change: impl FnOnce(&mut n42_chainspec::profile1::Profile1Config),
) -> Profile1ImportGate {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let (_, mut config, genesis) = profile1_chain_spec(&json).unwrap();
    change(&mut config);
    Profile1ImportGate::new(&config, genesis).unwrap()
}

/// Member 0 of a four-member Profile-1 set on H2-v4. `epoch_length` 0 leaves
/// epochs off; otherwise the epoch manager is built as `main` builds it for
/// a Profile-1 node (fixed membership).
fn orchestrator(epoch_length: u64) -> ConsensusService {
    let (mut engine, output_rx) = make_test_engine_with_validator_count(4, 0);
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    if epoch_length > 0 {
        let set = engine.epoch_manager().current_validator_set().clone();
        let mut epochs = n42_consensus::EpochManager::with_epoch_length(set, epoch_length);
        epochs.set_fixed_membership(true);
        *engine.epoch_manager_mut() = epochs;
    }
    let network = MockConsensusNetwork::default();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_h2_v4_participant(test_h2_identity())
        .with_profile1_gate(gate())
}

/// The genesis set of [`orchestrator`], as `main` has it at start.
fn genesis_set() -> (Vec<ValidatorInfo>, u32) {
    let (engine, _rx) = make_test_engine_with_validator_count(4, 0);
    let set = engine.epoch_manager().current_validator_set();
    (set.validator_infos(), set.fault_tolerance())
}

/// Ends the engine's current view with Timeouts from members 1, 2 and 3.
async fn time_out_the_view(orch: &mut ConsensusService) {
    let identity = test_h2_identity();
    let view = orch.engine.current_view();
    for sender in [1u8, 2, 3] {
        let message = ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: u32::from(sender),
            signature: test_key(sender).sign_h2_v4(&h2_v4_timeout_signing_message(identity, view)),
        });
        let envelope = n42_network::consensus_to_h2_v4(identity, &message).unwrap();
        orch.handle_consensus_event_batch(vec![NetworkEvent::ConsensusMsgTimeout {
            source: PeerId::random(),
            envelope: Box::new(envelope),
            verified_key: test_key(sender).public_key().to_bytes(),
        }])
        .await;
    }
    assert!(orch.engine.current_view() > view, "the TC ends view {view}");
}

/// The snapshot as the node stores and reads it: through the file.
fn through_the_file(snapshot: &ConsensusSnapshot) -> (ConsensusSnapshot, serde_json::Value) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("consensus_state.json");
    save_consensus_state(&path, snapshot).unwrap();
    let json = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    (
        load_consensus_state(&path).unwrap().expect("a snapshot"),
        json,
    )
}

/// What a healthy Profile-1 node writes passes the check, at every view of
/// a run across epoch boundaries: `scheduled_epoch_transition` is `null`,
/// and `current_epoch_validators` is the genesis set in index order with
/// its fault tolerance (with epochs off it is `null`). A node restored from
/// such a snapshot writes the same again.
#[tokio::test]
async fn a_healthy_profile1_snapshot_names_the_genesis_set() {
    let (genesis, f) = genesis_set();

    // Epochs off: the set is not stored at all.
    let mut orch = orchestrator(0);
    time_out_the_view(&mut orch).await;
    let (snapshot, json) = through_the_file(&orch.build_snapshot());
    assert!(json["current_epoch_validators"].is_null());
    assert!(json["scheduled_epoch_transition"].is_null());
    profile1_snapshot_names_genesis_set(&genesis, f, &snapshot).expect("epochs off");

    // Epochs of three views: ten views, so three boundaries are crossed.
    let mut orch = orchestrator(3);
    let mut last = None;
    for _ in 0..10 {
        let (snapshot, json) = through_the_file(&orch.build_snapshot());
        let view = snapshot.current_view;
        assert!(json["scheduled_epoch_transition"].is_null(), "view {view}");
        let (epoch, stored, stored_f) = snapshot
            .current_epoch_validators
            .clone()
            .expect("epochs on: the set is stored");
        assert_eq!(epoch, orch.engine.epoch_manager().current_epoch());
        assert_eq!(stored_f, f);
        assert_eq!(stored.len(), genesis.len());
        for (index, (stored, own)) in stored.iter().zip(&genesis).enumerate() {
            assert_eq!(stored.address, own.address, "view {view}, index {index}");
            assert_eq!(
                stored.bls_public_key.to_bytes(),
                own.bls_public_key.to_bytes(),
                "view {view}, index {index}"
            );
        }
        profile1_snapshot_names_genesis_set(&genesis, f, &snapshot)
            .unwrap_or_else(|reason| panic!("view {view}: {reason}"));
        last = Some(snapshot);
        time_out_the_view(&mut orch).await;
    }
    assert!(orch.engine.epoch_manager().current_epoch() >= 3);

    // A restart: the set read back from the snapshot (as `main` builds the
    // epoch manager from it) is stored again unchanged.
    let last = last.unwrap();
    let (_, restored, restored_f) = last.current_epoch_validators.clone().unwrap();
    let restored_set = n42_consensus::ValidatorSet::try_new(&restored, restored_f).unwrap();
    assert_eq!(restored_set.validator_infos().len(), genesis.len());
    let rewritten = ConsensusSnapshot {
        current_epoch_validators: Some((7, restored_set.validator_infos(), restored_f)),
        ..last
    };
    let (rewritten, _) = through_the_file(&rewritten);
    profile1_snapshot_names_genesis_set(&genesis, f, &rewritten).expect("after a restart");
}

/// A snapshot that names another set is refused, whatever differs; what is
/// not part of the committee is not compared.
#[tokio::test]
async fn a_snapshot_naming_another_set_is_refused() {
    let (genesis, f) = genesis_set();
    let mut orch = orchestrator(3);
    time_out_the_view(&mut orch).await;
    let healthy = orch.build_snapshot();
    profile1_snapshot_names_genesis_set(&genesis, f, &healthy).expect("healthy");
    let with_set = |change: &dyn Fn(&mut Vec<ValidatorInfo>, &mut u32)| {
        let mut snapshot = healthy.clone();
        let (_, validators, fault_tolerance) = snapshot.current_epoch_validators.as_mut().unwrap();
        change(validators, fault_tolerance);
        through_the_file(&snapshot).0
    };
    let refused = |snapshot: &ConsensusSnapshot, what: &str| {
        let reason = profile1_snapshot_names_genesis_set(&genesis, f, snapshot)
            .expect_err("another set is refused");
        assert!(reason.contains(what), "{reason}");
    };

    // Another key at one index.
    let other_key = with_set(&|validators, _| {
        validators[2].bls_public_key = test_key(0x77).public_key();
    });
    refused(&other_key, "another BLS public key at index 2");
    // The same keys in another order.
    refused(
        &with_set(&|validators, _| validators.swap(1, 3)),
        "another BLS public key at index 1",
    );
    // Another address at one index.
    let other_address = with_set(&|validators, _| {
        validators[3].address = Address::repeat_byte(0xEE);
    });
    refused(&other_address, "at index 3");
    // One validator more, one less, another fault tolerance.
    let longer = with_set(&|validators, _| {
        validators.push(ValidatorInfo {
            address: Address::repeat_byte(0xEE),
            bls_public_key: test_key(0x77).public_key(),
            p2p_peer_id: None,
        });
    });
    refused(&longer, "has 5 validators");
    let shorter = with_set(&|validators, _| {
        validators.pop();
    });
    refused(&shorter, "has 3 validators");
    refused(&with_set(&|_, stored_f| *stored_f = 0), "fault tolerance 0");

    // A staged transition, even to the genesis set itself.
    let mut staged = healthy.clone();
    staged.scheduled_epoch_transition = Some((1, genesis.clone(), f));
    refused(&through_the_file(&staged).0, "scheduled_epoch_transition");

    // Not compared: the stored epoch number, a transport binding, and an
    // empty list (the reader ignores it and uses the genesis set).
    let other_epoch = {
        let mut snapshot = healthy.clone();
        snapshot.current_epoch_validators.as_mut().unwrap().0 = 0;
        snapshot
    };
    profile1_snapshot_names_genesis_set(&genesis, f, &other_epoch).expect("epoch number");
    let bound = with_set(&|validators, _| {
        validators[1].p2p_peer_id = Some(PeerId::random().to_string());
    });
    profile1_snapshot_names_genesis_set(&genesis, f, &bound).expect("peer binding");
    let empty = with_set(&|validators, _| validators.clear());
    profile1_snapshot_names_genesis_set(&genesis, f, &empty).expect("empty list");
}
