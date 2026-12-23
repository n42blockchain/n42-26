//! Cross-client rule "adopting a verified QC advances the view" through the
//! orchestrator: the CP1 anchor Commit QC at start, a `commit_qc/1` anchor
//! during catch-up, and a peer's Status head that starts range catch-up by
//! itself.

use super::*;
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_primitives::consensus::{h2_v4_commit_signing_message, h2_v4_vote_signing_message};

const N: u8 = 4;

fn identity() -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x43),
    }
}

fn validator_set() -> ValidatorSet {
    let validators: Vec<_> = (0..N)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: test_key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&validators, 1)
}

fn signed_qc(view: u64, message: &[u8]) -> QuorumCertificate {
    let signatures: Vec<_> = (1..N).map(|i| test_key(i).sign_h2_v4(message)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    QuorumCertificate {
        view,
        block_hash: B256::repeat_byte(view as u8),
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..N).map(|i| i != 0).collect(),
    }
}

/// A Commit-domain H2-v4 QC over the zero changes hash (what CP1's
/// `commit-qc.bin` and a `commit_qc/1` answer carry).
fn commit_qc(view: u64) -> QuorumCertificate {
    let hash = B256::repeat_byte(view as u8);
    signed_qc(
        view,
        &h2_v4_commit_signing_message(identity(), view, hash, B256::ZERO),
    )
}

/// A Vote-domain H2-v4 QC (not a CP1 anchor).
fn vote_qc(view: u64) -> QuorumCertificate {
    let hash = B256::repeat_byte(view as u8);
    signed_qc(view, &h2_v4_vote_signing_message(identity(), view, hash))
}

/// A fresh member (view 1, genesis lock) with the H2-v4 profile and a
/// network whose commands the test reads.
fn fresh_member() -> (ConsensusService, mpsc::Receiver<NetworkCommand>) {
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_epoch_manager(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
    );
    engine.set_vote_floor(100);
    let (cmd_tx, commands) = mpsc::channel(256);
    let (priority_tx, _priority_rx) = mpsc::channel(64);
    let (_net_tx, net_rx) = mpsc::channel(64);
    let orch = ConsensusService::new(
        engine,
        Arc::new(NetworkHandle::new(cmd_tx, priority_tx)),
        net_rx,
        output_rx,
    )
    .with_h2_v4_participant(identity());
    (orch, commands)
}

fn range_requests(commands: &mut mpsc::Receiver<NetworkCommand>) -> Vec<(PeerId, u64, u64)> {
    std::iter::from_fn(|| commands.try_recv().ok())
        .filter_map(|command| match command {
            NetworkCommand::RequestGov5Range { peer, start, count } => Some((peer, start, count)),
            _ => None,
        })
        .collect()
}

/// (a) A start with neither journal nor snapshot adopts the CP1 anchor
/// Commit QC: lock on it, view `qc.view + 1`, floor and last committed QC
/// untouched.
#[test]
fn cp1_anchor_qc_seeds_the_view_and_lock_at_start() {
    let (orch, _commands) = fresh_member();
    let mut orch = orch.with_cp1_anchor_qc(commit_qc(40));
    assert_eq!(orch.engine.current_view(), 1);
    orch.adopt_cp1_anchor_qc();
    assert_eq!(orch.engine.current_view(), 41);
    assert_eq!(orch.engine.locked_qc().view, 40);
    assert_eq!(orch.engine.last_committed_qc().view, 0, "no commit from it");
    assert_eq!(orch.engine.vote_floor(), 100, "the floor stays");
    assert!(orch.cp1_anchor_qc.is_none(), "adopted once");
}

/// A member started from a CP1 bundle is past the genesis lock before its
/// loop reads a message and before it commits anything: the start view step
/// adopts the anchor, and a proposal with the genesis QC, or with a quorum's
/// signatures over view 0, is refused with no vote.
#[test]
fn a_cp1_start_refuses_a_view_0_justify_before_the_first_commit() {
    let block = B256::repeat_byte(0x99);
    let signed = signed_qc(
        0,
        &h2_v4_commit_signing_message(identity(), 0, B256::repeat_byte(0), B256::ZERO),
    );
    for justify_qc in [QuorumCertificate::genesis(), signed] {
        let (orch, _commands) = fresh_member();
        let mut orch = orch.with_cp1_anchor_qc(commit_qc(40));
        assert_eq!(
            orch.engine.locked_qc().view,
            0,
            "the lock before the run starts"
        );
        orch.enter_start_view();
        assert_eq!(orch.engine.locked_qc().view, 40);
        assert_eq!(
            orch.engine.last_committed_qc().view,
            0,
            "nothing committed yet"
        );
        let view = orch.engine.current_view();
        assert_eq!(view, 41);
        let proposer = orch.engine.leader_index_of_view(view);
        let message = orch
            .engine
            .signing_profile()
            .proposal_message(view, block, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view,
            block_hash: block,
            justify_qc,
            proposer,
            signature: test_key(proposer as u8).sign_h2_v4(&message),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        let refusal = orch
            .engine
            .process_event(n42_consensus::ConsensusEvent::Message(
                ConsensusMessage::Proposal(proposal),
            ))
            .unwrap_err();
        eprintln!("view-0 justify after a CP1 start: {refusal}");
        assert_eq!(orch.engine.locked_qc().view, 40);
        while let Ok(output) = orch.output_rx.try_recv() {
            assert!(!matches!(
                output,
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
            ));
        }
    }
}

/// A fresh member whose engine output channel is full (two slots: a QC
/// jump reserves its SyncRequired and its ViewChanged together).
fn member_with_full_output() -> (ConsensusService, mpsc::Sender<EngineOutput>) {
    let (output_tx, output_rx) = mpsc::channel(2);
    let filler = output_tx.clone();
    let mut engine = ConsensusEngine::with_epoch_manager(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
    );
    engine.set_vote_floor(100);
    let (cmd_tx, _commands) = mpsc::channel(256);
    let (priority_tx, _priority_rx) = mpsc::channel(64);
    let (_net_tx, net_rx) = mpsc::channel(64);
    let orch = ConsensusService::new(
        engine,
        Arc::new(NetworkHandle::new(cmd_tx, priority_tx)),
        net_rx,
        output_rx,
    )
    .with_h2_v4_participant(identity());
    for _ in 0..2 {
        filler
            .try_send(EngineOutput::ViewChanged { new_view: 0 })
            .expect("fill the output channel");
    }
    (orch, filler)
}

/// (a) An adoption the engine refuses for a full output channel keeps the
/// anchor: once the channel is drained the retry adopts it.
#[test]
fn a_cp1_anchor_refused_for_a_full_output_channel_is_retried() {
    let (orch, _filler) = member_with_full_output();
    let mut orch = orch.with_cp1_anchor_qc(commit_qc(40));
    orch.adopt_cp1_anchor_qc();
    assert_eq!(orch.engine.current_view(), 1, "the engine refused the jump");
    assert!(orch.cp1_anchor_qc.is_some(), "kept for a retry");

    while orch.output_rx.try_recv().is_ok() {}
    orch.adopt_cp1_anchor_qc();
    assert_eq!(orch.engine.current_view(), 41);
    assert_eq!(orch.engine.locked_qc().view, 40);
    assert!(orch.cp1_anchor_qc.is_none(), "adopted once");
}

/// (a) The retry is bounded: an output channel that stays full ends it and
/// a member without Profile 1 starts without the anchor, as before.
#[test]
fn a_cp1_anchor_retry_is_bounded() {
    let (orch, _filler) = member_with_full_output();
    let mut orch = orch.with_cp1_anchor_qc(commit_qc(40));
    let mut attempts = 0;
    while orch.cp1_anchor_qc.is_some() {
        orch.adopt_cp1_anchor_qc();
        attempts += 1;
        assert!(attempts <= range_sync::CP1_ANCHOR_MAX_ATTEMPTS, "bounded");
    }
    assert_eq!(attempts, range_sync::CP1_ANCHOR_MAX_ATTEMPTS);
    assert_eq!(orch.engine.current_view(), 1);
    assert_eq!(orch.engine.locked_qc().view, 0);
}

/// (a) Fail closed: a Vote-domain QC, a forged one, or a node without the
/// H2-v4 profile starts exactly as before (view 1, genesis lock).
#[test]
fn a_bad_cp1_anchor_qc_starts_as_today() {
    let mut forged = commit_qc(40);
    forged.block_hash = B256::repeat_byte(0x99);
    for qc in [vote_qc(40), forged] {
        let (orch, _commands) = fresh_member();
        let mut orch = orch.with_cp1_anchor_qc(qc);
        orch.adopt_cp1_anchor_qc();
        assert_eq!(orch.engine.current_view(), 1);
        assert_eq!(orch.engine.locked_qc().view, 0);
    }

    let (output_tx, output_rx) = mpsc::channel(64);
    let engine = ConsensusEngine::with_epoch_manager(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
    );
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_tx, net_rx) = mpsc::channel(8);
    let mut native = ConsensusService::new(engine, Arc::new(network), net_rx, output_rx)
        .with_cp1_anchor_qc(commit_qc(40));
    native.adopt_cp1_anchor_qc();
    assert_eq!(native.engine.current_view(), 1, "no H2-v4 profile: no seed");
}

/// A restart whose journal puts the view above the anchor (Timeouts signed,
/// no snapshot saved yet) keeps that view and still takes the anchor as its
/// lock.
#[test]
fn a_cp1_anchor_below_the_restart_view_still_becomes_the_lock() {
    let (mut orch, _commands) = fresh_member();
    orch.engine.set_timeout_floor(50);
    orch.restore_restart_view().unwrap();
    let view = orch.engine.current_view();
    assert!(view >= 50);
    let mut orch = orch.with_cp1_anchor_qc(commit_qc(40));
    orch.adopt_cp1_anchor_qc();
    assert_eq!(orch.engine.locked_qc().view, 40);
    assert_eq!(orch.engine.current_view(), view);
}

/// The snapshot written when the anchor moves the view carries the durable
/// lock, which the adoption does not raise: a restart from it is at the
/// genesis lock again, and adopting the anchor again puts the lock back.
#[test]
fn a_restart_before_the_first_commit_needs_the_cp1_anchor_again() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("consensus_state.json");
    let (orch, _commands) = fresh_member();
    let mut orch = orch
        .with_state_persistence(state_file.clone())
        .with_cp1_anchor_qc(commit_qc(40));
    orch.enter_start_view();
    assert_eq!(orch.engine.locked_qc().view, 40);
    orch.persist_view_change();

    let snapshot = crate::persistence::load_consensus_state(&state_file)
        .unwrap()
        .expect("the view change is persisted");
    assert_eq!((snapshot.current_view, snapshot.locked_qc.view), (41, 0));

    let (output_tx, output_rx) = mpsc::channel(64);
    let engine = ConsensusEngine::with_recovered_state(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        snapshot.current_view,
        snapshot.locked_qc,
        snapshot.last_committed_qc,
        0,
        0,
    );
    let (mut orch, _commands) = fresh_member();
    orch.engine = engine;
    orch.output_rx = output_rx;
    let mut orch = orch
        .with_h2_v4_participant(identity())
        .with_cp1_anchor_qc(commit_qc(40));
    assert_eq!(orch.engine.locked_qc().view, 0);
    orch.enter_start_view();
    assert_eq!(orch.engine.locked_qc().view, 40);
    assert_eq!(orch.engine.current_view(), 41);
}

/// On Profile 1 a start whose anchor QC is not adopted stops instead of
/// running with the genesis lock.
#[test]
fn a_profile1_start_without_its_cp1_anchor_is_refused() {
    let stopped = |mut orch: ConsensusService| {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            orch.adopt_cp1_anchor_qc();
        }))
        .expect_err("the start is refused");
        let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(message.contains("CP1 anchor QC not adopted"), "{message}");
        assert_eq!(orch.engine.locked_qc().view, 0);
    };
    let (orch, _commands) = fresh_member();
    stopped(
        orch.with_profile1_gate(super::p1_fixed_set::gate())
            .with_cp1_anchor_qc(vote_qc(40)),
    );
}

/// (b) A verified `commit_qc/1` anchor above the view moves the view to
/// `qc.view + 1` through the QC jump; a lower one never moves it back.
#[test]
fn a_fetched_commit_qc_advances_the_view() {
    let (mut orch, _commands) = fresh_member();
    let wire = n42_network::h2_bridge::quorum_certificate_to_h2(&commit_qc(40)).unwrap();
    orch.adopt_fetched_commit_qc(&wire);
    assert_eq!(orch.engine.current_view(), 41);
    assert_eq!(orch.engine.locked_qc().view, 40);

    let lower = n42_network::h2_bridge::quorum_certificate_to_h2(&commit_qc(30)).unwrap();
    orch.adopt_fetched_commit_qc(&lower);
    assert_eq!(orch.engine.current_view(), 41);
    assert_eq!(orch.engine.locked_qc().view, 40);

    let mut forged = commit_qc(60);
    forged.block_hash = B256::repeat_byte(0x98);
    orch.adopt_fetched_commit_qc(
        &n42_network::h2_bridge::quorum_certificate_to_h2(&forged).unwrap(),
    );
    assert_eq!(
        orch.engine.current_view(),
        41,
        "a forged QC changes nothing"
    );
}

/// A peer's Status head above the execution head by a real gap starts the
/// range client (enforce mode) without any gossiped block, and its first
/// requests go out; a small gap or observe mode does not start it.
#[tokio::test]
async fn a_higher_status_head_starts_range_catchup() {
    let (mut orch, mut commands) = fresh_member();
    orch.range_catchup = crate::range_catchup::RangeCatchup::new(
        crate::range_catchup::RangeCatchupConfig::default(),
        crate::range_catchup::AnchorMode::Enforce,
    );
    orch.head_block_number = 568;
    let peer = PeerId::random();

    orch.note_range_peer_status(peer, 580);
    assert!(!orch.range_catchup.is_active(), "a gap below the threshold");

    orch.note_range_peer_status(peer, 662);
    assert!(orch.range_catchup.is_active());
    assert!(orch.range_catchup.is_status_driven());
    orch.drive_range_catchup().await;
    let requests = range_requests(&mut commands);
    assert!(!requests.is_empty(), "range requests go out");
    assert!(
        requests
            .iter()
            .all(|(to, start, count)| *to == peer && *start > 568 && start + count <= 663),
        "{requests:?}"
    );

    let (mut observe, _commands) = fresh_member();
    observe.range_catchup = crate::range_catchup::RangeCatchup::new(
        crate::range_catchup::RangeCatchupConfig::default(),
        crate::range_catchup::AnchorMode::Observe,
    );
    observe.note_range_peer_status(peer, 10_000);
    assert!(
        !observe.range_catchup.is_active(),
        "observe mode: a Status hint alone starts nothing"
    );
}

/// The mxcp1s v3 numbers: a QC at 14,701,376 with epoch length 200 is
/// 73,506 epoch boundaries above a node at the start of the chain.
const FAR_QC_VIEW: u64 = 14_701_376;
const FAR_EPOCH_LENGTH: u64 = 200;
const FAR_EPOCH: u64 = FAR_QC_VIEW / FAR_EPOCH_LENGTH;

/// A fresh fixed-membership (Profile 1 style) member with epoch length 200
/// and an output channel of `capacity`; the returned sender fills it.
fn far_member(capacity: usize) -> (ConsensusService, mpsc::Sender<EngineOutput>) {
    let (output_tx, output_rx) = mpsc::channel(capacity);
    let mut epochs = EpochManager::with_epoch_length(validator_set(), FAR_EPOCH_LENGTH);
    epochs.set_fixed_membership(true);
    let mut engine = ConsensusEngine::with_epoch_manager(
        0,
        test_key(0),
        epochs,
        60_000,
        120_000,
        output_tx.clone(),
    );
    engine.set_vote_floor(100);
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_tx, net_rx) = mpsc::channel(64);
    let orch = ConsensusService::new(engine, Arc::new(network), net_rx, output_rx)
        .with_h2_v4_participant(identity());
    (orch, output_tx)
}

fn drain_outputs(orch: &mut ConsensusService) -> Vec<EngineOutput> {
    std::iter::from_fn(|| orch.output_rx.try_recv().ok()).collect()
}

fn fill_outputs(tx: &mpsc::Sender<EngineOutput>) {
    while tx
        .try_send(EngineOutput::ViewChanged { new_view: 0 })
        .is_ok()
    {}
}

/// The CP1 anchor 73,506 epochs above the start seeds the view in one
/// step with an output channel of 8: the right epoch, the lock, and no
/// EpochTransition (membership is fixed).
#[test]
fn a_far_cp1_anchor_crosses_73k_epochs_in_one_step() {
    let (orch, _tx) = far_member(8);
    let mut orch = orch.with_cp1_anchor_qc(commit_qc(FAR_QC_VIEW));
    orch.adopt_cp1_anchor_qc();
    assert_eq!(orch.engine.current_view(), FAR_QC_VIEW + 1);
    assert_eq!(orch.engine.epoch_manager().current_epoch(), FAR_EPOCH);
    assert_eq!(orch.engine.locked_qc().view, FAR_QC_VIEW);
    assert_eq!(orch.engine.vote_floor(), 100, "the floor stays");
    let outputs = drain_outputs(&mut orch);
    assert!(
        !outputs
            .iter()
            .any(|output| matches!(output, EngineOutput::EpochTransition { .. })),
        "{outputs:?}"
    );
    assert!(
        outputs.len() <= 2,
        "SyncRequired and ViewChanged: {outputs:?}"
    );
}

/// A fetched `commit_qc/1` anchor as far above, with the output channel
/// full: nothing changes (view, lock, epoch); once the channel drains the
/// next anchor completes the jump.
#[test]
fn a_far_fetched_commit_qc_with_a_full_channel_is_retried_whole() {
    let (mut orch, tx) = far_member(8);
    let wire = n42_network::h2_bridge::quorum_certificate_to_h2(&commit_qc(FAR_QC_VIEW)).unwrap();

    fill_outputs(&tx);
    orch.adopt_fetched_commit_qc(&wire);
    assert_eq!(orch.engine.current_view(), 1);
    assert_eq!(orch.engine.locked_qc().view, 0);
    assert_eq!(
        orch.engine.epoch_manager().current_epoch(),
        0,
        "no partial epoch"
    );

    drain_outputs(&mut orch);
    orch.adopt_fetched_commit_qc(&wire);
    assert_eq!(orch.engine.current_view(), FAR_QC_VIEW + 1);
    assert_eq!(orch.engine.locked_qc().view, FAR_QC_VIEW);
    assert_eq!(orch.engine.epoch_manager().current_epoch(), FAR_EPOCH);
}

/// Without a per-boundary EpochTransition the orchestrator still stages
/// the scheduled set for the epoch after the one a jump lands in: it
/// reads the engine's epoch on ViewChanged.
#[tokio::test]
async fn a_far_jump_stages_the_scheduled_next_epoch_on_view_changed() {
    let dir = tempfile::tempdir().unwrap();
    let schedule_path = dir.path().join("epoch_schedule.json");
    let json = serde_json::json!([{
        "start_epoch": FAR_EPOCH + 1,
        "validators": validator_set().validator_infos(),
        "fault_tolerance": 1,
    }]);
    std::fs::write(&schedule_path, serde_json::to_vec(&json).unwrap()).unwrap();
    let schedule = crate::epoch_schedule::EpochSchedule::load(&schedule_path)
        .unwrap()
        .unwrap();

    let (orch, _tx) = far_member(8);
    let mut orch = orch.with_epoch_schedule(schedule);
    assert!(!orch.engine.epoch_manager().has_staged_next());
    orch.adopt_fetched_commit_qc(
        &n42_network::h2_bridge::quorum_certificate_to_h2(&commit_qc(FAR_QC_VIEW)).unwrap(),
    );
    assert_eq!(orch.engine.epoch_manager().current_epoch(), FAR_EPOCH);
    for output in drain_outputs(&mut orch) {
        orch.handle_engine_output(output).await;
    }
    assert!(
        orch.engine.epoch_manager().has_staged_next(),
        "the schedule entry for the next epoch is staged"
    );
}

/// Through `run()`: a lock learned after the start, here from another
/// member's Timeout of the current view, holds the locked block's result.
#[tokio::test]
async fn a_lock_learned_in_the_loop_holds_its_result() {
    let (mut orch, _commands) = fresh_member();
    orch.adopt_fetched_commit_qc(
        &n42_network::h2_bridge::quorum_certificate_to_h2(&commit_qc(200)).unwrap(),
    );
    assert_eq!(orch.engine.current_view(), 201);
    let high_qc = vote_qc(201);
    let (start, learned) = (orch.engine.locked_qc().block_hash, high_qc.block_hash);
    let result = file_result(learned, 9);
    // The loop ends when the data channel closes; consensus has its own.
    let (_net_tx, net_rx) = mpsc::channel(8);
    orch.net_event_rx = net_rx;
    let (consensus_tx, consensus_rx) = mpsc::channel(8);
    orch.consensus_event_rx = Some(consensus_rx);
    let timeout = ConsensusMessage::Timeout(TimeoutMessage {
        view: 201,
        high_qc,
        sender: 1,
        signature: test_key(1).sign_h2_v4(
            &n42_primitives::consensus::h2_v4_timeout_signing_message(identity(), 201),
        ),
    });
    consensus_tx
        .try_send(NetworkEvent::H2V4Message {
            source: PeerId::random(),
            envelope: Box::new(n42_network::consensus_to_h2_v4(identity(), &timeout).unwrap()),
        })
        .unwrap();
    let held_both = async {
        while HELD_LOCKS.with_borrow(Vec::len) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        () = orch.run() => panic!("the loop ended with its channel open"),
        _ = tokio::time::timeout(Duration::from_secs(5), held_both) => {}
    }
    let held = HELD_LOCKS.take();
    assert_eq!(held.len(), 2);
    assert_eq!(held[0].0, start);
    assert_eq!(held[1], (learned, Some(result)));
}
