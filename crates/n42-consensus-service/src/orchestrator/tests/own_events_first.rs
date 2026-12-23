//! This node's own events do not wait for a queue that others can keep full.

use super::*;
use n42_consensus::protocol::quorum::timeout_signing_message;

/// A Timeout of the current view that costs its signature check every time.
fn timeout(sender: u32) -> NetworkEvent {
    NetworkEvent::ConsensusMessage {
        source: PeerId::random(),
        message: Box::new(ConsensusMessage::Timeout(TimeoutMessage {
            view: 1,
            high_qc: QuorumCertificate::genesis(),
            sender,
            signature: test_key(sender as u8).sign(&timeout_signing_message(1)),
        })),
    }
}

fn service() -> (ConsensusService, mpsc::Sender<NetworkEvent>) {
    let (engine, output_rx) = make_test_engine_with_validator_count(4, 0);
    // The loop ends when the data channel closes, so its sender is returned.
    let (net_tx, net_rx) = mpsc::channel(8);
    let network = Arc::new(MockConsensusNetwork::with_peers(Vec::new()));
    (
        ConsensusService::new(engine, network, net_rx, output_rx),
        net_tx,
    )
}

/// One step stops after its time, not after a whole batch; the rest keeps its
/// order and all of it is handled.
#[tokio::test]
async fn a_step_ends_after_its_time_and_keeps_the_rest() {
    let (mut orch, _net_tx) = service();
    let mut events: Vec<_> = (0..255).map(|_| timeout(2)).collect();
    // Last in line, and the only one that makes f+1 with the first.
    events.push(timeout(3));
    orch.handle_consensus_event_batch(events).await;
    let mut left = orch.consensus_backlog.len();
    assert!((1..256).contains(&left), "{left} left");
    assert_eq!(orch.engine.consecutive_timeouts(), 0, "f+1 is not complete");
    while left > 0 {
        let backlog = std::mem::take(&mut orch.consensus_backlog);
        orch.handle_consensus_events(backlog).await;
        assert!(orch.consensus_backlog.len() < left, "each step gets on");
        left = orch.consensus_backlog.len();
    }
    assert_eq!(
        orch.engine.consecutive_timeouts(),
        1,
        "the last one counted"
    );
}

/// Through `run()`: an own completion that comes while the network's lane is
/// full is taken before the lane is empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_completion_is_taken_while_the_lane_is_full() {
    const LANE: usize = 1024;
    let (mut orch, _net_tx) = service();
    let (lane_tx, lane_rx) = mpsc::channel(LANE);
    orch.consensus_event_rx = Some(lane_rx);
    for _ in 0..LANE {
        lane_tx.try_send(timeout(2)).unwrap();
    }
    let own_tx = orch.state_diff_ready_tx.clone();
    let own_free = own_tx.capacity();
    let run = tokio::spawn(orch.run());
    let wait = async {
        // The loop is at work on the lane.
        while lane_tx.capacity() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        own_tx
            .try_send((B256::repeat_byte(0x56), Default::default()))
            .unwrap();
        while own_tx.capacity() < own_free {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        lane_tx.capacity()
    };
    let free = tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .expect("the own event is taken");
    run.abort();
    assert!(free < LANE, "taken only after the whole lane");
}

/// The accepted bound: an own event waits at most 50 ms (p99) while 1,000 true
/// messages of the network wait. A measurement: run it in a release build.
#[ignore = "a measurement; run it in release"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_events_wait_at_most_50_ms_behind_a_thousand_true_messages() {
    let (mut orch, _net_tx) = service();
    let (lane_tx, lane_rx) = mpsc::channel(1000);
    orch.consensus_event_rx = Some(lane_rx);
    // A thread of its own that never sleeps: the loop is quick with repeats.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let feeder = std::thread::spawn({
        let (lane, stop) = (lane_tx.clone(), stop.clone());
        move || {
            let ready: Vec<_> = (1..4).map(timeout).collect();
            let mut fed = 0usize;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                match lane.try_reserve() {
                    Ok(place) => {
                        place.send(copy(&ready[fed % 3]));
                        fed += 1;
                    }
                    Err(mpsc::error::TrySendError::Full(())) => std::hint::spin_loop(),
                    Err(mpsc::error::TrySendError::Closed(())) => break,
                }
            }
            fed
        }
    });
    while lane_tx.capacity() > 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let own_tx = orch.state_diff_ready_tx.clone();
    let own_free = own_tx.capacity();
    let run = tokio::spawn(orch.run());
    let mut waits = Vec::new();
    for _ in 0..200 {
        let sent = Instant::now();
        own_tx
            .try_send((B256::repeat_byte(0x56), Default::default()))
            .unwrap();
        while own_tx.capacity() < own_free {
            tokio::time::sleep(Duration::from_micros(200)).await;
        }
        waits.push(sent.elapsed());
        assert!(lane_tx.capacity() < 900, "the lane is full all the time");
        tokio::time::sleep(Duration::from_millis(7)).await;
    }
    run.abort();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let fed = feeder.join().unwrap();
    waits.sort_unstable();
    eprintln!(
        "own events behind 1,000 messages ({fed} fed): median {:?}, p99 {:?}, most {:?}",
        waits[100], waits[197], waits[199]
    );
    assert!(waits[197] <= Duration::from_millis(50), "{:?}", waits[197]);
}

fn copy(event: &NetworkEvent) -> NetworkEvent {
    match event {
        NetworkEvent::ConsensusMessage { source, message } => NetworkEvent::ConsensusMessage {
            source: *source,
            message: message.clone(),
        },
        _ => unreachable!("only consensus messages are fed"),
    }
}

/// The loop makes its timers anew in every step; the time a retry is due at
/// must not move with them.
#[test]
fn a_retry_time_stays_until_it_is_used_or_not_wanted() {
    let mut at = None;
    let first = arm(&mut at, true, Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(arm(&mut at, true, Duration::from_secs(5)), Some(first));
    assert_eq!(arm(&mut at, false, Duration::from_secs(5)), None);
    assert!(arm(&mut at, true, Duration::from_secs(5)).unwrap() > first);
}
