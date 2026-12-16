//! TB15 shape (12-16, node6 after a restart): a gossip-driven run toward a
//! staged top block, range replies of 3 blocks each (large bodies), and
//! live blocks committed above the staged one while the run is slow. On
//! TB15 the run stopped "CaughtUp" at head 355 with target 422 and the node
//! never recovered. These drive candidate shapes through the real
//! orchestrator code. Neither reproduces TB15 (both recover); they stay as
//! guards. TB15's live blocks arrived as native block data through
//! background import (observe mode), a path these mocks do not model;
//! see /data/n42-build/perf/n42-26/TB15-CAUGHTUP-NOTE-20261216.md.

use super::*;

/// Serves each range request with at most `per_reply` blocks; after every
/// drive, delivers the next live block above `top` (staged and committed)
/// and checks that the run never stops before `top - 2`.
async fn run_short_replies(
    orch: &mut ConsensusService,
    network: &MockConsensusNetwork,
    peer: n42_network::PeerId,
    chain: &[(B256, Vec<u8>)],
    top: u64,
    per_reply: u64,
    rounds: usize,
) -> Vec<String> {
    let mut served = 0;
    let mut live = top + 1;
    let mut trace = Vec::new();
    for round in 0..rounds {
        let was_active = orch.range_catchup.is_active();
        orch.drive_range_catchup().await;
        if was_active && !orch.range_catchup.is_active() {
            trace.push(format!(
                "round {round}: run stopped at head {} (staged {:?})",
                orch.head_block_number,
                orch.h2_v4_catchup_blocks.keys().collect::<Vec<_>>()
            ));
        }
        let requests = network.range_requests.lock().unwrap().clone();
        for (_, start, count) in requests[served..].iter().copied() {
            let count = count.min(per_reply);
            let rlps = chain[(start - 1) as usize..(start - 1 + count) as usize]
                .iter()
                .map(|(_, rlp)| rlp.clone())
                .collect();
            deliver_range_reply(orch, peer, start, rlps).await;
        }
        served = requests.len();
        // A live block above the staged top, committed (as views 423+ were).
        if (live as usize) <= chain.len() {
            let (hash, rlp) = chain[(live - 1) as usize].clone();
            orch.remember_h2_v4_block_view(hash, live);
            note_test_commit(orch, live, hash);
            orch.handle_h2_v4_gov5_block(peer, rlp, None).await;
            live += 1;
        }
        if orch.head_block_number >= chain.len() as u64 {
            break;
        }
    }
    trace
}

#[tokio::test(flavor = "current_thread")]
async fn a_slow_run_with_live_commits_above_does_not_stop_below_its_target() {
    let (mut orch, network, _mock, peer, mut chain) =
        range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
    let mut parent = chain.last().unwrap().0;
    for number in 51..=70u64 {
        let (hash, rlp) = test_gov5_block_rlp(parent, number, number);
        chain.push((hash, rlp));
        parent = hash;
    }
    // The reverse walk stages the top block (50) and the run starts.
    let (top_hash, top_rlp) = chain[49].clone();
    orch.remember_h2_v4_block_view(top_hash, 50);
    note_test_commit(&mut orch, 50, top_hash);
    orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
    assert!(
        orch.range_catchup.is_active(),
        "a 50-block gap starts a run"
    );
    assert_eq!(orch.range_catchup.target(), 50);

    let trace = run_short_replies(&mut orch, &network, peer, &chain, 50, 3, 120).await;
    let early: Vec<_> = trace
        .iter()
        .filter(|line| {
            line.split("head ")
                .nth(1)
                .and_then(|rest| rest.split(' ').next())
                .and_then(|head| head.parse::<u64>().ok())
                .is_some_and(|head| head < 48)
        })
        .collect();
    assert!(
        early.is_empty(),
        "the run stopped below its target: {early:?}; head {}, staged {:?}",
        orch.head_block_number,
        orch.h2_v4_catchup_blocks.keys().collect::<Vec<_>>()
    );
    assert!(
        orch.head_block_number >= 50,
        "the node reaches the staged top: head {}, staged {:?}, trace {trace:?}",
        orch.head_block_number,
        orch.h2_v4_catchup_blocks.keys().collect::<Vec<_>>()
    );
}

/// TB15 hypothesis (not reproduced): the reverse walk stages ancestors down toward the
/// head while the slow run climbs; the run then stops within the slack of
/// the lowest staged block, the blocks between the head and that block are
/// left to the reverse walk, and live blocks fill the bounded buffer first,
/// so the missing ancestors can no longer be staged.
#[tokio::test(flavor = "current_thread")]
async fn tb15_shape_reverse_walk_meets_a_slow_run_and_a_full_buffer() {
    let (mut orch, network, _mock, peer, mut chain) =
        range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
    orch.h2_v4_catchup_buffer_blocks = 12;
    let mut parent = chain.last().unwrap().0;
    for number in 51..=80u64 {
        let (hash, rlp) = test_gov5_block_rlp(parent, number, number);
        chain.push((hash, rlp));
        parent = hash;
    }
    let deliver = |n: u64| chain[(n - 1) as usize].clone();
    let (top_hash, top_rlp) = deliver(50);
    orch.remember_h2_v4_block_view(top_hash, 50);
    note_test_commit(&mut orch, 50, top_hash);
    orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
    assert!(orch.range_catchup.is_active());

    let mut served = 0;
    let mut walk = 49u64;
    let mut live = 51u64;
    let mut log = Vec::new();
    for round in 0..200 {
        let was_active = orch.range_catchup.is_active();
        orch.drive_range_catchup().await;
        if was_active && !orch.range_catchup.is_active() {
            log.push(format!(
                "round {round}: stopped at head {} staged {:?}",
                orch.head_block_number,
                orch.h2_v4_catchup_blocks.keys().collect::<Vec<_>>()
            ));
        }
        let requests = network.range_requests.lock().unwrap().clone();
        for (_, start, count) in requests[served..].iter().copied() {
            let rlps = chain[(start - 1) as usize..(start - 1 + count.min(3)) as usize]
                .iter()
                .map(|(_, rlp)| rlp.clone())
                .collect();
            deliver_range_reply(&mut orch, peer, start, rlps).await;
        }
        served = requests.len();
        // The reverse walk delivers one ancestor per round, by hash.
        for _ in 0..1 {
            if walk > orch.head_block_number + 1 {
                let (hash, rlp) = deliver(walk);
                orch.remember_h2_v4_block_view(hash, walk);
                orch.handle_h2_v4_gov5_block(peer, rlp, None).await;
                walk -= 1;
            }
        }
        // Live blocks above, committed: faster than the walk.
        for _ in 0..3 {
            if live as usize <= chain.len() {
                let (hash, rlp) = deliver(live);
                orch.remember_h2_v4_block_view(hash, live);
                note_test_commit(&mut orch, live, hash);
                orch.handle_h2_v4_gov5_block(peer, rlp, None).await;
                live += 1;
            }
        }
        if orch.head_block_number >= 50 {
            break;
        }
    }
    assert!(
        orch.head_block_number >= 50,
        "stuck: head {}, staged {:?}, walk at {walk}, range active {}, log {log:?}",
        orch.head_block_number,
        orch.h2_v4_catchup_blocks.keys().collect::<Vec<_>>(),
        orch.range_catchup.is_active()
    );
}
