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
