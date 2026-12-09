//! AM42 through the orchestrator: catch-up suspends votes and its end runs
//! the item-1 entry, a start with a stored view announces itself once peers
//! are connected, and a leader that cannot build times out at once (item 4).

use super::*;

/// A Profile-1 member `my_index` of a four-member set, on H2-v4.
fn am42_orchestrator(my_index: u8, stored_view: bool) -> (ConsensusService, MockConsensusNetwork) {
    let (mut engine, output_rx) = make_test_engine_with_validator_count(4, my_index);
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    if stored_view {
        engine.set_proposal_floor(1);
    }
    let network = MockConsensusNetwork::default();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    let orch = ConsensusService::new(engine, Arc::new(network.clone()), net_event_rx, output_rx)
        .with_h2_v4_participant(test_h2_identity());
    (orch, network)
}

fn timeouts(orch: &mut ConsensusService) -> Vec<u64> {
    std::iter::from_fn(|| orch.output_rx.try_recv().ok())
        .filter_map(|o| match o {
            EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) => Some(t.view),
            _ => None,
        })
        .collect()
}

fn ago(duration: Duration) -> Instant {
    Instant::now()
        .checked_sub(duration)
        .expect("clock past the offset")
}

#[tokio::test]
async fn am42_catchup_suspends_votes_and_its_end_runs_the_entry() {
    let (mut orch, _network) = am42_orchestrator(0, false);
    orch.h2_v4_catchup_active = true;
    orch.track_am42().await;
    assert!(orch.engine.is_catching_up(), "votes suspended in catch-up");

    // The episode lasted long enough to be a return from catch-up.
    let view = orch.engine.current_view();
    orch.am42.catchup_since = Some((ago(AM42_MIN_CATCHUP_EPISODE * 2), view));
    orch.h2_v4_catchup_active = false;
    orch.track_am42().await;
    assert!(!orch.engine.is_catching_up());
    assert_eq!(
        timeouts(&mut orch),
        vec![1],
        "(c): no vote, Timeout(v) at once"
    );
}

#[tokio::test]
async fn am42_short_missing_parent_episode_only_revisits_the_proposal() {
    let (mut orch, _network) = am42_orchestrator(0, false);
    orch.h2_v4_catchup_active = true;
    orch.track_am42().await;
    orch.h2_v4_catchup_active = false;
    orch.track_am42().await;
    assert!(!orch.engine.is_catching_up());
    assert!(
        timeouts(&mut orch).is_empty(),
        "no Timeout for a short fetch"
    );
}

#[tokio::test]
async fn am42_start_with_a_stored_view_announces_once_a_quorum_is_connected() {
    let (mut orch, _network) = am42_orchestrator(0, true);
    orch.unbound_validator_peers = true;
    orch.track_am42().await;
    assert!(
        timeouts(&mut orch).is_empty(),
        "no peers yet: nobody to tell"
    );
    for _ in 0..orch.quorum_peers_needed() {
        orch.connected_peers.insert(PeerId::random());
    }
    orch.track_am42().await;
    assert_eq!(timeouts(&mut orch), vec![1]);
    orch.track_am42().await;
    assert!(timeouts(&mut orch).is_empty(), "the start entry runs once");
}

#[tokio::test]
async fn am42_leader_that_cannot_build_times_out_at_once() {
    let (mut orch, _network) = am42_orchestrator(1, false);
    assert!(orch.engine.is_current_leader());
    orch.leader_disabled = true;
    orch.do_trigger_payload_build(None).await;
    assert_eq!(timeouts(&mut orch), vec![1], "item 4: Timeout at once");
    // A retried build in the same view sends nothing more.
    orch.do_trigger_payload_build(None).await;
    assert!(timeouts(&mut orch).is_empty());
}

#[tokio::test]
async fn am42_leader_behind_in_catchup_times_out_at_once() {
    let (mut orch, _network) = am42_orchestrator(1, false);
    orch.h2_v4_catchup_active = true;
    orch.track_am42().await;
    assert!(timeouts(&mut orch).is_empty());
    orch.am42.catchup_since = Some((ago(AM42_MIN_CATCHUP_EPISODE * 2), 1));
    orch.track_am42().await;
    assert_eq!(timeouts(&mut orch), vec![1]);
}

/// A Profile-1 member 0 of a four-member set on H2-v4, built from `engine`.
fn backoff_orchestrator(
    engine: ConsensusEngine,
    output_rx: mpsc::Receiver<EngineOutput>,
) -> ConsensusService {
    let network = MockConsensusNetwork::default();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_h2_v4_participant(test_h2_identity())
}

fn backoff_validator_set() -> ValidatorSet {
    let validators: Vec<_> = (0..4u8)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: test_key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&validators, 1)
}

/// The local timer fires in the current view, members 1 and 2 time out as
/// well, the TC moves the view on, and the orchestrator persists the view
/// change as it does on `ViewChanged`.
async fn time_out_view(orch: &mut ConsensusService) {
    let view = orch.engine.current_view();
    orch.engine.on_timeout().unwrap();
    let profile = orch.engine.signing_profile();
    for sender in 1..=2u8 {
        if orch.engine.current_view() != view {
            break;
        }
        let message = profile.timeout_message(view);
        orch.engine
            .process_event(n42_consensus::ConsensusEvent::Message(
                ConsensusMessage::Timeout(n42_primitives::consensus::TimeoutMessage {
                    view,
                    high_qc: QuorumCertificate::genesis(),
                    sender: u32::from(sender),
                    signature: profile.sign(&test_key(sender), &message),
                }),
            ))
            .unwrap();
    }
    let new_view = orch.engine.current_view();
    assert!(new_view > view, "a TC leaves view {view}");
    while orch.output_rx.try_recv().is_ok() {}
    orch.handle_engine_output(EngineOutput::ViewChanged { new_view })
        .await;
}

/// Profile 1: a restart arms its first view timer at the base (`base_eff`),
/// whatever the restored count; the count is kept, and `backoff` (the
/// back-off timeout before the stop) is still `timeout(c)`, which sizes the
/// timers of later views.
fn assert_restart_timer(engine: &ConsensusEngine, backoff: Duration) {
    let c = engine.consecutive_timeouts();
    assert_eq!(
        engine.pacemaker().armed_timeout(),
        engine.pacemaker().timeout_duration(0),
        "the first timer after a restart is the base"
    );
    assert_eq!(engine.pacemaker().timeout_duration(c), backoff, "c is kept");
}

/// A node killed in the middle of a back-off (no shutdown snapshot) and
/// restarted from its persisted state keeps its consecutive-timeout count,
/// and (Profile 1) arms its first view at the base timeout, not at the
/// back-off it had before the crash.
#[tokio::test]
async fn restart_mid_backoff_restores_consecutive_timeouts_and_armed_timeout() {
    let (base, max) = (12_000, 60_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("consensus_state.json");

    // ---- Live: three consecutive timeouts, each view change persisted ----
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut engine = ConsensusEngine::new(
        0,
        test_key(0),
        backoff_validator_set(),
        base,
        max,
        output_tx,
    );
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    let mut orch = backoff_orchestrator(engine, output_rx).with_state_persistence(path.clone());
    for _ in 0..3 {
        time_out_view(&mut orch).await;
    }
    let view = orch.engine.current_view();
    let c = orch.engine.consecutive_timeouts();
    let armed = orch.engine.pacemaker().armed_timeout();
    assert_eq!(c, 3);
    // Profile 1, n = 4: g = 2, so timeout(3) = base * 2^1.
    assert_eq!(armed, Duration::from_millis(2 * base));
    // Crash: no shutdown snapshot.
    drop(orch);

    // ---- Restart from the persisted snapshot ----
    let snapshot = crate::persistence::load_consensus_state(&path)
        .unwrap()
        .expect("the view changes wrote a snapshot");
    assert_eq!(snapshot.current_view, view);
    assert_eq!(snapshot.consecutive_timeouts, c);
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut engine = ConsensusEngine::with_recovered_state(
        0,
        test_key(0),
        EpochManager::new(backoff_validator_set()),
        base,
        max,
        output_tx,
        snapshot.current_view,
        snapshot.locked_qc,
        snapshot.last_committed_qc,
        snapshot.consecutive_timeouts,
        snapshot.last_voted_view,
    );
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    engine.set_proposal_floor(snapshot.current_view);
    let mut restarted = backoff_orchestrator(engine, output_rx);
    assert_eq!(restarted.engine.consecutive_timeouts(), c);

    // AM42 start entry once a quorum is connected: the view timer is armed
    // at the base timeout; the restored `c` is kept.
    restarted.unbound_validator_peers = true;
    for _ in 0..restarted.quorum_peers_needed() {
        restarted.connected_peers.insert(PeerId::random());
    }
    restarted.track_am42().await;
    assert_eq!(timeouts(&mut restarted), vec![view], "the start entry ran");
    assert_eq!(restarted.engine.current_view(), view);
    assert_eq!(restarted.engine.consecutive_timeouts(), c);
    assert_restart_timer(&restarted.engine, armed);
}

/// How the node stops after the live part of a timeout-count test.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// Killed: no shutdown snapshot.
    Crash,
    /// Graceful stop: the shutdown snapshot is written.
    Graceful,
}

/// Live part of a timeout-count test: two timer timeouts each closed by a
/// TC (view 3, c = 2, each view change persisted), then `in_view_3` runs in
/// view 3 without a TC, then the node stops. Returns the view, `c` and the
/// back-off timeout `timeout(c)` at the stop, which a restart keeps for
/// later views (its own first timer is the base). The live
/// view 3 timer itself is the Timeout repeat, armed at the base on Profile 1.
async fn live_until_stop(
    dir: &std::path::Path,
    in_view_3: impl FnOnce(&mut ConsensusService),
    stop: Stop,
) -> (u64, u32, Duration) {
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut engine = ConsensusEngine::new(
        0,
        test_key(0),
        backoff_validator_set(),
        12_000,
        60_000,
        output_tx,
    );
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    engine.set_vote_log(Arc::new(
        crate::persistence::FileVoteLog::open(dir.join("vote_log.bin")).unwrap(),
    ));
    let mut orch = backoff_orchestrator(engine, output_rx)
        .with_state_persistence(dir.join("consensus_state.json"));
    for _ in 0..2 {
        time_out_view(&mut orch).await;
    }
    assert_eq!(orch.engine.current_view(), 3);
    assert_eq!(orch.engine.consecutive_timeouts(), 2);
    in_view_3(&mut orch);
    assert_eq!(orch.engine.current_view(), 3, "no TC moved the view");
    if stop == Stop::Graceful {
        orch.save_shutdown_state();
    }
    let c = orch.engine.consecutive_timeouts();
    assert_eq!(
        orch.engine.pacemaker().armed_timeout(),
        Duration::from_millis(12_000),
        "the Timeout repeat is armed at the base"
    );
    (
        orch.engine.current_view(),
        c,
        orch.engine.pacemaker().timeout_duration(c),
    )
}

/// Restarts from the files in `dir` the way bin/n42-node does.
fn restart_from_disk(dir: &std::path::Path) -> ConsensusService {
    let vote_log_path = dir.join("vote_log.bin");
    let snapshot = crate::persistence::load_consensus_state(&dir.join("consensus_state.json"))
        .unwrap()
        .expect("the view changes wrote a snapshot");
    let record = crate::persistence::load_vote_log(&vote_log_path).unwrap();
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        0,
        test_key(0),
        EpochManager::new(backoff_validator_set()),
        12_000,
        60_000,
        output_tx,
        snapshot.current_view,
        snapshot.locked_qc,
        snapshot.last_committed_qc,
        snapshot.consecutive_timeouts,
        snapshot.last_voted_view.max(record.last_voted_view),
        snapshot
            .last_commit_voted_view
            .max(record.last_commit_voted_view),
        Arc::new(crate::persistence::FileVoteLog::open(vote_log_path.clone()).unwrap()),
    );
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    engine.set_proposal_floor(snapshot.current_view);
    engine.set_timeout_floor(record.last_timeout_view);
    engine.restore_timeout_count(
        Some(snapshot.timeout_count_view),
        crate::persistence::load_timeout_count(&vote_log_path),
    );
    backoff_orchestrator(engine, output_rx)
}

/// The restarted node's AM42 start entry (a quorum connected): announces
/// Timeout(view) without counting it.
async fn run_start_entry(restarted: &mut ConsensusService) -> Vec<u64> {
    restarted.unbound_validator_peers = true;
    for _ in 0..restarted.quorum_peers_needed() {
        restarted.connected_peers.insert(PeerId::random());
    }
    restarted.track_am42().await;
    timeouts(restarted)
}

/// A node killed after its timer Timeout(v) is durable but before a TC moves
/// the view restarts with the `c` that Timeout belonged to (the snapshot,
/// written on entering v, is one lower) and arms the base timeout. A repeat
/// Timeout before the crash is not counted twice.
#[tokio::test]
async fn crash_after_timer_timeout_restores_the_count_it_raised() {
    let dir = tempfile::tempdir().unwrap();
    let (view, c, armed) = live_until_stop(
        dir.path(),
        |orch| {
            orch.engine.on_timeout().unwrap();
            orch.engine.on_timeout().unwrap(); // repeat
        },
        Stop::Crash,
    )
    .await;
    assert_eq!((view, c), (3, 3));

    let snapshot =
        crate::persistence::load_consensus_state(&dir.path().join("consensus_state.json"))
            .unwrap()
            .unwrap();
    assert_eq!(
        (
            snapshot.current_view,
            snapshot.consecutive_timeouts,
            snapshot.timeout_count_view
        ),
        (3, 2, 2),
        "the snapshot was written on entering view 3"
    );
    assert_eq!(
        crate::persistence::load_vote_log(&dir.path().join("vote_log.bin"))
            .unwrap()
            .last_timeout_view,
        3
    );
    assert_eq!(
        crate::persistence::load_timeout_count(&dir.path().join("vote_log.bin")),
        Some((3, 3))
    );

    let mut restarted = restart_from_disk(dir.path());
    assert_eq!(restarted.engine.consecutive_timeouts(), c);
    assert_restart_timer(&restarted.engine, armed);
    assert_eq!(run_start_entry(&mut restarted).await, vec![view]);
    assert_eq!(restarted.engine.consecutive_timeouts(), c);
    assert_restart_timer(&restarted.engine, armed);
    assert_eq!(
        crate::persistence::load_timeout_count(&dir.path().join("vote_log.bin")),
        Some((3, 3)),
        "the uncounted start entry journals no new count"
    );
}

/// The graceful-stop snapshot (#121) taken after the timer Timeout already
/// carries the raised `c`; the journal is not counted on top of it.
#[tokio::test]
async fn graceful_stop_after_timer_timeout_restores_the_same_count() {
    let dir = tempfile::tempdir().unwrap();
    let (view, c, armed) = live_until_stop(
        dir.path(),
        |orch| orch.engine.on_timeout().unwrap(),
        Stop::Graceful,
    )
    .await;
    assert_eq!((view, c), (3, 3));
    let snapshot =
        crate::persistence::load_consensus_state(&dir.path().join("consensus_state.json"))
            .unwrap()
            .unwrap();
    assert_eq!(
        (snapshot.consecutive_timeouts, snapshot.timeout_count_view),
        (3, 3)
    );
    let restarted = restart_from_disk(dir.path());
    assert_eq!(restarted.engine.consecutive_timeouts(), c);
    assert_restart_timer(&restarted.engine, armed);
}

/// An AM42 announce writes the same Timeout watermark but does not count:
/// after a crash the count stays the snapshot's (a recovery that added one
/// whenever the watermark equals the snapshot's view would be wrong here).
#[tokio::test]
async fn crash_after_am42_announce_keeps_the_uncounted_count() {
    let dir = tempfile::tempdir().unwrap();
    let (view, c, armed) = live_until_stop(
        dir.path(),
        |orch| {
            orch.engine.announce_timeout().unwrap();
            orch.engine.on_timeout().unwrap(); // the timer: a repeat
        },
        Stop::Crash,
    )
    .await;
    assert_eq!((view, c), (3, 2));
    assert_eq!(
        crate::persistence::load_vote_log(&dir.path().join("vote_log.bin"))
            .unwrap()
            .last_timeout_view,
        3,
        "the announce wrote the Timeout(3) watermark"
    );
    assert_eq!(
        crate::persistence::load_timeout_count(&dir.path().join("vote_log.bin")),
        Some((2, 2)),
        "no count journalled in view 3"
    );
    let restarted = restart_from_disk(dir.path());
    assert_eq!(restarted.engine.consecutive_timeouts(), c);
    assert_restart_timer(&restarted.engine, armed);
}

/// S1: the snapshot is stale (its write failed after view 3), but the vote
/// log holds Timeout(5). The restarted node at view 3 signs no Timeout(3) at
/// its start entry, and the durable Timeout watermark stays 5.
#[tokio::test]
async fn restart_below_the_journalled_timeout_signs_nothing_and_keeps_the_watermark() {
    let dir = tempfile::tempdir().unwrap();
    let vote_log_path = dir.path().join("vote_log.bin");
    {
        let log = crate::persistence::FileVoteLog::open(vote_log_path.clone()).unwrap();
        use n42_consensus::VoteLogWriter;
        log.record_timeout(5).unwrap();
    }
    let record = crate::persistence::load_vote_log(&vote_log_path).unwrap();
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        0,
        test_key(0),
        EpochManager::new(backoff_validator_set()),
        12_000,
        60_000,
        output_tx,
        3,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        2,
        record.last_voted_view,
        record.last_commit_voted_view,
        Arc::new(crate::persistence::FileVoteLog::open(vote_log_path.clone()).unwrap()),
    );
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    engine.set_proposal_floor(3);
    engine.set_timeout_floor(record.last_timeout_view);
    let mut restarted = backoff_orchestrator(engine, output_rx);
    assert!(run_start_entry(&mut restarted).await.is_empty());
    assert_eq!(restarted.engine.current_view(), 3);
    assert_eq!(
        crate::persistence::load_vote_log(&vote_log_path)
            .unwrap()
            .last_timeout_view,
        5
    );
}
