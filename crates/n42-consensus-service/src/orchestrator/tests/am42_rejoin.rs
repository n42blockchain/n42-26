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

/// A node killed in the middle of a back-off (no shutdown snapshot) and
/// restarted from its persisted state arms its first view with the same
/// consecutive-timeout count and the same timeout as before the crash,
/// instead of the base timeout.
#[tokio::test]
async fn restart_mid_backoff_restores_consecutive_timeouts_and_armed_timeout() {
    let (base, max) = (12_000, 60_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("consensus_state.json");

    // ---- Live: three consecutive timeouts, each view change persisted ----
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut engine =
        ConsensusEngine::new(0, test_key(0), backoff_validator_set(), base, max, output_tx);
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
    // with the restored `c`, not at the base timeout.
    restarted.unbound_validator_peers = true;
    for _ in 0..restarted.quorum_peers_needed() {
        restarted.connected_peers.insert(PeerId::random());
    }
    restarted.track_am42().await;
    assert_eq!(timeouts(&mut restarted), vec![view], "the start entry ran");
    assert_eq!(restarted.engine.current_view(), view);
    assert_eq!(restarted.engine.consecutive_timeouts(), c);
    assert_eq!(restarted.engine.pacemaker().armed_timeout(), armed);
}
