//! A staged direct successor of the execution head does not bound the range
//! client. Live (chain 94, member 3 cold start from a CP1 bundle): a
//! Status-driven run started at the pivot, and one millisecond later the
//! pivot's child arrived on the gov5 path and was staged. `range_stop_at`
//! then named the head itself, every run stopped caught up at once with
//! nothing imported, and the staged block was never released.

use super::*;

/// Block 1 (parent: the head) arrives on the gov5 path and is staged; it
/// stays staged while the head does not move.
async fn stage_head_successor(
    orch: &mut ConsensusService,
    peer: n42_network::PeerId,
    chain: &[(B256, Vec<u8>)],
) {
    let (hash, rlp) = chain[0].clone();
    orch.remember_h2_v4_block_view(hash, 1);
    orch.handle_h2_v4_gov5_block(peer, rlp, None).await;
    assert_eq!(orch.head_block_number, 0, "no commit: the head stays");
    assert!(
        orch.h2_v4_catchup_blocks.contains_key(&1),
        "the head's successor is staged"
    );
}

/// The staged anchor block at head + 1 with a gap above it: the range
/// client fetches and imports through it up to the staged top block.
#[tokio::test(flavor = "current_thread")]
async fn a_staged_head_successor_does_not_stop_a_gossip_driven_run() {
    let (mut orch, network, _mock, peer, chain) =
        range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
    stage_head_successor(&mut orch, peer, &chain).await;
    let (top_hash, top_rlp) = chain[49].clone();
    orch.remember_h2_v4_block_view(top_hash, 50);
    note_test_commit(&mut orch, 50, top_hash);
    orch.handle_h2_v4_gov5_block(peer, top_rlp, None).await;
    assert!(orch.range_catchup.is_active(), "a 50-block gap");

    orch.drive_range_catchup().await;
    assert_eq!(
        network.range_requests.lock().unwrap().clone(),
        vec![(peer, 1, 49)],
        "the staged successor does not bound the fetch"
    );
    run_range_catchup(&mut orch, &network, peer, &chain, 50, 8).await;
    assert_eq!(orch.head_block_number, 50, "imported through block 1");
    assert_eq!(orch.head_block_hash, top_hash);
    assert!(orch.h2_v4_catchup_blocks.is_empty());
}

/// The live ordering: the Status-driven run starts first, then the head's
/// successor is staged. The run keeps going and the node reaches the
/// Status height instead of stopping caught up at the head.
#[tokio::test(flavor = "current_thread")]
async fn a_head_successor_staged_after_a_status_run_starts_does_not_stop_it() {
    let (mut orch, network, _mock, peer, chain) =
        range_catchup_orchestrator(crate::range_catchup::AnchorMode::Enforce).await;
    assert!(orch.range_catchup.is_active(), "started from peer Status");
    assert!(orch.range_catchup.is_status_driven());
    stage_head_successor(&mut orch, peer, &chain).await;

    // A verified commit QC names the top block.
    let top_hash = chain[49].0;
    orch.range_catchup.note_strict_anchor(top_hash);
    note_test_commit(&mut orch, 50, top_hash);
    orch.drive_range_catchup().await;
    assert!(orch.range_catchup.is_active(), "not caught up at the head");
    let first = network.range_requests.lock().unwrap().first().copied();
    assert!(
        first.is_some_and(|(_, start, _)| start == 1),
        "the run fetches from the head's successor: {first:?}"
    );
    run_range_catchup(&mut orch, &network, peer, &chain, 50, 12).await;
    assert_eq!(orch.head_block_number, 50, "past the staged block");
    assert_eq!(orch.head_block_hash, top_hash);
    assert!(orch.h2_v4_catchup_blocks.is_empty());
}
