//! Liveness F1: two different blocks at one height above the head, and a
//! child of the one that is not staged. Staging is keyed by height, so the
//! sibling used to pass for the parent: the parent was not fetched, the
//! suffix never linked, and catch-up kept the votes suspended.

use super::*;

const HEAD: B256 = B256::repeat_byte(0xAA);
const HEAD_NUMBER: u64 = 100;

/// A member of a four-member set under the Profile-1 vote rules, executed
/// through [`HEAD`].
fn member() -> (
    ConsensusService,
    MockConsensusNetwork,
    Arc<MockExecutionLayer>,
    n42_network::PeerId,
) {
    let (mut engine, output_rx) = make_test_engine_with_validator_count(4, 0);
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    let network = MockConsensusNetwork::default();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    let mut orch =
        ConsensusService::new(engine, Arc::new(network.clone()), net_event_rx, output_rx)
            .with_h2_v4_participant(test_h2_identity());
    let mock = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    orch.el = Some(mock.clone());
    orch.async_finalize_fcu = false;
    orch.head_block_hash = HEAD;
    orch.head_block_number = HEAD_NUMBER;
    orch.execution_validated_head_view = 10;
    let peer = n42_network::PeerId::random();
    orch.connected_peers.insert(peer);
    (orch, network, mock, peer)
}

/// The locked block, its sibling, and the locked block's child.
struct Blocks {
    locked: (B256, Vec<u8>),
    sibling: (B256, Vec<u8>),
    child: (B256, Vec<u8>),
}

fn blocks() -> Blocks {
    let sibling = test_gov5_block_rlp(HEAD, HEAD_NUMBER + 1, 11);
    let locked = test_gov5_block_rlp(HEAD, HEAD_NUMBER + 1, 12);
    let child = test_gov5_block_rlp(locked.0, HEAD_NUMBER + 2, 13);
    Blocks {
        locked,
        sibling,
        child,
    }
}

/// `block` is bound by a certificate and its Gov5 body arrives.
async fn arrives(
    orch: &mut ConsensusService,
    peer: n42_network::PeerId,
    block: &(B256, Vec<u8>),
    view: u64,
) {
    orch.remember_h2_v4_block_view(block.0, view);
    orch.handle_h2_v4_gov5_block(peer, block.1.clone(), None)
        .await;
}

/// `block` came as native block data; `executed` when its import is done.
async fn natively_cached(orch: &mut ConsensusService, block: B256, executed: bool) {
    orch.pending_block_data
        .insert(block, test_block_data(HEAD, block, 12).into());
    if executed {
        orch.handle_eager_import_done(block, 0, HEAD, HEAD_NUMBER + 1, false, None)
            .await;
    }
}

/// What every turn of the event loop does last, and AM42's tracking.
async fn turn(orch: &mut ConsensusService) {
    orch.release_ready_h2_v4_catchup_blocks().await;
    orch.track_am42().await;
}

/// A view change after the execution head stood still for a fetch deadline.
fn stalled_view_change(orch: &mut ConsensusService) {
    orch.gov5_ancestry_stall_probe = Some((
        Instant::now() - H2_V4_FETCH_RETRY_TIMEOUT - Duration::from_millis(1),
        HEAD,
    ));
    orch.rearm_gov5_execution_pull();
}

/// The lock was executed here and not committed: its child is not missing a
/// parent, whichever sibling came first.
#[tokio::test(flavor = "current_thread")]
async fn a_child_of_the_executed_lock_goes_to_import_and_votes_go_on() {
    for sibling_first in [true, false] {
        let (mut orch, _network, _mock, peer) = member();
        let b = blocks();
        if sibling_first {
            arrives(&mut orch, peer, &b.sibling, 11).await;
        }
        natively_cached(&mut orch, b.locked.0, true).await;
        if !sibling_first {
            arrives(&mut orch, peer, &b.sibling, 11).await;
        }
        arrives(&mut orch, peer, &b.child, 13).await;
        turn(&mut orch).await;
        assert!(!orch.engine.is_catching_up());
        assert!(orch.pending_block_data.contains_key(&b.child.0), "imported");
        assert!(orch.h2_v4_fetch_requested_at.is_empty());
    }
}

/// The child comes while the lock is still executing. The end of that
/// execution releases the child, though the sibling is staged.
#[tokio::test(flavor = "current_thread")]
async fn the_end_of_the_locks_execution_releases_its_waiting_child() {
    let (mut orch, _network, mock, peer) = member();
    let b = blocks();
    natively_cached(&mut orch, b.locked.0, false).await;
    arrives(&mut orch, peer, &b.sibling, 11).await;
    arrives(&mut orch, peer, &b.child, 13).await;
    turn(&mut orch).await;
    assert!(
        orch.engine.is_catching_up(),
        "the parent is not executed yet"
    );
    natively_cached(&mut orch, b.locked.0, true).await;
    turn(&mut orch).await;
    assert!(!orch.engine.is_catching_up());
    assert_eq!(mock.new_payload_hashes().last(), Some(&b.child.0));
    assert_eq!(orch.head_block_hash, HEAD, "nothing was committed");
}

/// The lock was never executed (its import saw a missing ancestor) and is
/// held as native data only. Its Gov5 copy is fetched, once, and takes the
/// sibling's place.
#[tokio::test(flavor = "current_thread")]
async fn an_unexecuted_parent_is_fetched_once_and_replaces_its_sibling() {
    let (mut orch, _network, mock, peer) = member();
    let b = blocks();
    natively_cached(&mut orch, b.locked.0, false).await;
    arrives(&mut orch, peer, &b.sibling, 11).await;
    arrives(&mut orch, peer, &b.child, 13).await;
    stalled_view_change(&mut orch);
    let requested = orch.h2_v4_fetch_requested_at[&b.locked.0];
    // Neither another stall nor the sibling's copies ask again.
    for _ in 0..5 {
        stalled_view_change(&mut orch);
        arrives(&mut orch, peer, &b.sibling, 11).await;
        turn(&mut orch).await;
    }
    assert_eq!(orch.h2_v4_fetch_requested_at[&b.locked.0], requested);
    assert!(
        orch.engine.is_catching_up(),
        "a parent that is missing suspends votes"
    );

    let (hash, rlp) = b.locked.clone();
    orch.handle_h2_v4_gov5_block(peer, rlp, Some(hash)).await;
    turn(&mut orch).await;
    assert_eq!(
        mock.new_payload_hashes()
            .into_iter()
            .filter(|hash| *hash != b.sibling.0)
            .collect::<Vec<_>>(),
        vec![b.locked.0, b.child.0]
    );
    assert!(!orch.engine.is_catching_up());
}

/// A known height is not a staged block: the parent is fetched at once
/// when nothing of it is here, although its sibling is staged.
#[tokio::test(flavor = "current_thread")]
async fn a_parent_with_a_staged_sibling_is_fetched_when_its_child_arrives() {
    let (mut orch, _network, _mock, peer) = member();
    let b = blocks();
    orch.remember_h2_v4_block_number(b.locked.0, HEAD_NUMBER + 1);
    arrives(&mut orch, peer, &b.sibling, 11).await;
    arrives(&mut orch, peer, &b.child, 13).await;
    assert_eq!(
        orch.h2_v4_fetch_requested_at.keys().collect::<Vec<_>>(),
        vec![&b.locked.0]
    );
    turn(&mut orch).await;
    assert!(orch.engine.is_catching_up());
}

/// Copies of the sibling do not push the linked parent out of the staging
/// map, so an alternating pair neither breaks the suffix nor asks for a
/// body twice; the map holds one block per height.
#[tokio::test(flavor = "current_thread")]
async fn an_alternating_sibling_does_not_displace_the_linked_parent() {
    let (mut orch, _network, _mock, peer) = member();
    let b = blocks();
    let staged = |orch: &ConsensusService| {
        n42_network::gov5_attributable_hash(&orch.h2_v4_catchup_blocks[&(HEAD_NUMBER + 1)].1)
    };
    let stage = |orch: &mut ConsensusService, block: &(B256, Vec<u8>), above: u64| {
        orch.stage_h2_v4_catchup_block(peer, block.1.clone(), HEAD_NUMBER + above, 13, true)
    };
    assert!(stage(&mut orch, &b.sibling, 1));
    assert!(stage(&mut orch, &b.child, 2));
    assert!(stage(&mut orch, &b.locked, 1));
    assert_eq!(staged(&orch), Some(b.locked.0), "the parent replaces it");
    for _ in 0..100 {
        assert!(stage(&mut orch, &b.sibling, 1));
        assert!(stage(&mut orch, &b.locked, 1));
    }
    assert!(stage(&mut orch, &b.sibling, 1));
    assert_eq!(staged(&orch), Some(b.locked.0));
    assert_eq!(orch.h2_v4_catchup_blocks.len(), 2);
    orch.remember_h2_v4_block_number(b.locked.0, HEAD_NUMBER + 1);
    orch.request_h2_v4_gov5_block(peer, b.locked.0);
    assert!(orch.h2_v4_fetch_requested_at.is_empty(), "staged: no fetch");
}

/// An executed block at or below the head is no parent of a coming block:
/// a dead fork must not be extended past the catch-up.
#[tokio::test(flavor = "current_thread")]
async fn an_executed_sibling_of_the_head_is_still_a_missing_parent() {
    let (mut orch, _network, mock, peer) = member();
    let fork = B256::repeat_byte(0xAB);
    orch.record_eager_execution_validated(fork);
    orch.remember_h2_v4_block_number(fork, HEAD_NUMBER);
    assert!(!orch.executed_above_head(fork, HEAD_NUMBER));
    let child = test_gov5_block_rlp(fork, HEAD_NUMBER + 1, 13);
    arrives(&mut orch, peer, &child, 13).await;
    turn(&mut orch).await;
    assert!(orch.engine.is_catching_up());
    assert!(!mock.new_payload_hashes().contains(&child.0));
}

/// A delivered sibling that was not staged, because a linked pair held its
/// height, is asked for again when a child of it takes the pair's place: its
/// fulfilled fetch must not leave the suffix unlinked for good.
#[tokio::test(flavor = "current_thread")]
async fn an_unstaged_delivered_parent_is_fetched_again_after_a_stall() {
    let (mut orch, _network, mock, peer) = member();
    let ancestor = test_gov5_block_rlp(HEAD, HEAD_NUMBER + 1, 10);
    let linked = test_gov5_block_rlp(ancestor.0, HEAD_NUMBER + 2, 11);
    let wanted = test_gov5_block_rlp(ancestor.0, HEAD_NUMBER + 2, 12);
    let linked_child = test_gov5_block_rlp(linked.0, HEAD_NUMBER + 3, 13);
    let child = test_gov5_block_rlp(wanted.0, HEAD_NUMBER + 3, 14);
    arrives(&mut orch, peer, &linked, 11).await;
    arrives(&mut orch, peer, &linked_child, 13).await;
    for (block, view) in [(&wanted, 12), (&ancestor, 10)] {
        orch.remember_h2_v4_block_view(block.0, view);
        orch.handle_h2_v4_gov5_block(peer, block.1.clone(), Some(block.0))
            .await;
        if view == 12 {
            arrives(&mut orch, peer, &child, 14).await;
        }
    }
    turn(&mut orch).await;
    assert!(orch.engine.is_catching_up(), "the parent is not staged");
    assert!(!orch.h2_v4_fetch_requested_at.contains_key(&wanted.0));

    stalled_view_change(&mut orch);
    assert!(orch.h2_v4_fetch_requested_at.contains_key(&wanted.0));
    orch.handle_h2_v4_gov5_block(peer, wanted.1.clone(), Some(wanted.0))
        .await;
    turn(&mut orch).await;
    assert_eq!(
        mock.new_payload_hashes(),
        vec![ancestor.0, wanted.0, child.0]
    );
    assert!(!orch.engine.is_catching_up());
}

/// The walk that stands at one missing parent for a minute is an ERROR line, once a minute;
/// a new head or another parent begins anew.
#[tokio::test(flavor = "current_thread")]
async fn a_walk_that_stands_for_a_minute_is_an_error_once_a_minute() {
    use super::committed_head_engine::restored_lock::ErrorLines;
    let (mut orch, _network, _mock, peer) = member();
    let b = blocks();
    arrives(&mut orch, peer, &b.child, 13).await;
    let start = Instant::now();
    let lines = |orch: &mut ConsensusService, missing, seconds| {
        let at = start + Duration::from_secs(seconds);
        ErrorLines::count("the walk to the missing blocks stands", || {
            orch.note_standing_walk(missing, at)
        })
        .1
    };
    let missing = Some(b.locked.0);
    assert_eq!(orch.unlinked_h2_v4_catchup_parents()[0].1, b.locked.0);
    let said = [0, 12, 59, 60, 72, 119, 120].map(|at| lines(&mut orch, missing, at));
    assert_eq!(said, [0, 0, 0, 1, 0, 0, 1]);
    assert_eq!(lines(&mut orch, Some(b.sibling.0), 181), 0);
    assert_eq!(lines(&mut orch, missing, 182), 0);
    orch.head_block_hash = b.sibling.0;
    assert_eq!(lines(&mut orch, missing, 260), 0);
    assert_eq!(lines(&mut orch, missing, 320), 1);
    assert_eq!(lines(&mut orch, None, 400), 0);
    assert!(orch.gov5_standing_walk.is_none());

    // The view change's look at the stalled walk is what counts the time.
    stalled_view_change(&mut orch);
    assert!(
        orch.gov5_standing_walk.is_none(),
        "another head: the probe begins anew"
    );
    orch.head_block_hash = HEAD;
    stalled_view_change(&mut orch);
    assert_eq!(
        orch.gov5_standing_walk.as_ref().unwrap().missing,
        b.locked.0
    );
}

/// An older branch is staged first and reaches down to a block that does not build on the
/// head. The newer block at its lowest height takes that place, and what is left of the
/// older branch no longer keeps it from import. On a gap, or under a later view, all waits.
#[tokio::test(flavor = "current_thread")]
async fn an_older_branch_above_does_not_hold_back_the_linked_block() {
    let fork = B256::repeat_byte(0xAB);
    let old: Vec<_> = {
        let first = test_gov5_block_rlp(fork, HEAD_NUMBER + 1, 60);
        let second = test_gov5_block_rlp(first.0, HEAD_NUMBER + 2, 61);
        let third = test_gov5_block_rlp(second.0, HEAD_NUMBER + 3, 62);
        vec![(1, first, 60), (2, second, 61), (3, third, 62)]
    };
    let new = test_gov5_block_rlp(HEAD, HEAD_NUMBER + 1, 144);
    // Which older blocks are staged, the new block's view, and whether it is released.
    for (staged, view, released) in [
        (0..3, 144, true),
        (1..3, 144, true),
        (2..3, 144, false),
        (1..3, 61, false),
        (1..3, 60, false),
    ] {
        let (mut orch, _network, mock, peer) = member();
        for (above, (_, rlp), view) in old[staged.clone()].iter().rev() {
            assert!(orch.stage_h2_v4_catchup_block(
                peer,
                rlp.clone(),
                HEAD_NUMBER + above,
                *view,
                true
            ));
        }
        turn(&mut orch).await;
        assert!(mock.new_payload_hashes().is_empty());
        assert!(orch.stage_h2_v4_catchup_block(peer, new.1.clone(), HEAD_NUMBER + 1, view, true));
        turn(&mut orch).await;
        let imported = mock.new_payload_hashes() == [new.0];
        assert_eq!(imported, released, "{staged:?}, view {view}");
        // Votes are suspended until the block below them is here.
        assert_eq!(
            orch.engine.is_catching_up(),
            !released,
            "{staged:?}, view {view}"
        );
        if !released {
            assert_eq!(
                orch.h2_v4_catchup_blocks.len(),
                staged.len() + 1,
                "nothing is lost"
            );
        }
    }
}

/// What the older branch above holds that is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Above {
    Nothing,
    Lock,
    Commit,
    WaitingCommit,
    /// A block of it was named again, with this view.
    Named(u64),
}

/// Says that the commit of one block waits.
#[derive(Debug)]
struct Waits(B256);

impl n42_consensus::committed_head::CommittedHeadResolver for Waits {
    fn verdict(&self, _: B256, _: Option<B256>) -> n42_consensus::committed_head::Verdict {
        n42_consensus::committed_head::Verdict::Allow
    }
    fn child_verdict(&self, _: B256) -> n42_consensus::committed_head::Verdict {
        n42_consensus::committed_head::Verdict::Allow
    }
    fn commit_waits_for(&self, block: B256) -> bool {
        block == self.0
    }
}

/// A later proposal on the head does not displace a staged branch that holds a block a
/// certificate stands for: it waits for its parent. What is dropped can be asked for at once.
#[tokio::test(flavor = "current_thread")]
async fn a_proposal_does_not_displace_a_certified_branch() {
    let missing = test_gov5_block_rlp(HEAD, HEAD_NUMBER + 1, 50);
    let second = test_gov5_block_rlp(missing.0, HEAD_NUMBER + 2, 55);
    let third = test_gov5_block_rlp(second.0, HEAD_NUMBER + 3, 56);
    let proposed = test_gov5_block_rlp(HEAD, HEAD_NUMBER + 1, 60);
    for (above, kept) in [
        (Above::Nothing, false),
        (Above::Named(59), false),
        (Above::Named(60), true),
        (Above::Lock, true),
        (Above::Commit, true),
        (Above::WaitingCommit, true),
    ] {
        for needed in [second.0, third.0] {
            let (mut orch, _network, mock, peer) = member();
            match above {
                Above::Nothing => {}
                Above::Lock => {
                    let mut lock = n42_primitives::consensus::QuorumCertificate::genesis();
                    (lock.view, lock.block_hash) = (55, needed);
                    let validators: Vec<_> = (0..4)
                        .map(|i| ValidatorInfo {
                            address: Address::with_last_byte(i),
                            bls_public_key: test_key(i).public_key(),
                            p2p_peer_id: None,
                        })
                        .collect();
                    orch.engine = ConsensusEngine::with_recovered_state(
                        0,
                        test_key(0),
                        EpochManager::new(ValidatorSet::new(&validators, 1)),
                        60_000,
                        120_000,
                        mpsc::channel(64).0,
                        57,
                        lock,
                        n42_primitives::consensus::QuorumCertificate::genesis(),
                        0,
                        0,
                    );
                    orch.engine
                        .set_vote_rules(n42_consensus::VoteRules::PROFILE1);
                }
                Above::Commit => {
                    orch.h2_v4_catchup_finalized.insert(needed);
                }
                Above::WaitingCommit => orch
                    .engine
                    .set_committed_head_resolver(Arc::new(Waits(needed))),
                Above::Named(view) => orch.remember_h2_v4_block_view(needed, view),
            }
            for (block, height, view) in [(&third, 3, 56), (&second, 2, 55)] {
                assert!(orch.stage_h2_v4_catchup_block(
                    peer,
                    block.1.clone(),
                    HEAD_NUMBER + height,
                    view,
                    true
                ));
                orch.h2_v4_fetch_fulfilled_at
                    .insert(block.0, Instant::now());
            }
            assert!(orch.stage_h2_v4_catchup_block(
                peer,
                proposed.1.clone(),
                HEAD_NUMBER + 1,
                60,
                true
            ));
            turn(&mut orch).await;
            let at = format!("{above:?}, {needed}");
            assert_eq!(mock.new_payload_hashes().is_empty(), kept, "{at}");
            let left = usize::from(kept) * 3;
            assert_eq!(orch.h2_v4_catchup_blocks.len(), left, "{at}");
            for hash in [second.0, third.0] {
                assert_eq!(
                    orch.h2_v4_fetch_fulfilled_at.contains_key(&hash),
                    kept,
                    "{at}"
                );
            }
        }
    }
}
