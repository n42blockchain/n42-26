//! A certificate of a higher view than a verified commit, for a block that is not above
//! it; and the lock file, which is never below a verified commit the member knows.

use super::evidence::{marker_on_disk, vote_for};
use super::found_fork::signed;
use super::restored_lock::{ErrorLines, start, start_with, wrongly_signed};
use super::sources::tc;
use super::*;
use n42_primitives::consensus::TimeoutMessage;

const NOT_ABOVE: &str = "its block is not above it";

/// The Round-1 votes on a proposal of `block` in the present view, which may be refused.
fn votes(
    orch: &mut ConsensusService,
    block: B256,
    parent: B256,
    justify: QuorumCertificate,
) -> Vec<(u64, B256)> {
    let message = proposal(&orch.engine, orch.engine.current_view(), block, justify);
    let message = ConsensusMessage::Proposal(message);
    let _ = orch.engine.process_event(ConsensusEvent::Message(message));
    import(&mut orch.engine, block, parent);
    let _ = orch.engine.recheck_committed_head();
    round1_votes(&mut orch.output_rx)
}

/// Whether this member sent a Timeout since the last look.
fn timed_out(orch: &mut ConsensusService) -> bool {
    std::iter::from_fn(|| orch.output_rx.try_recv().ok()).any(|output| {
        matches!(
            output,
            EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(ref m))
                if m.sender == u32::from(ME)
        )
    })
}

/// Block 46 is committed in view 60; then its parent gets a Round-1 certificate of view 70.
/// One ERROR line and no halt. A sibling of block 46 gets no vote, nor does a child on a
/// certificate below the lock; on one above it the child does. The parent's commit of view
/// 70 is the fork.
#[test]
fn a_round_one_certificate_below_a_commit_holds_all_but_its_children() {
    for case in ["sibling", "child below the lock", "child", "commit"] {
        let (store, main, _) = chain_with_a_fork();
        let sibling = put(&store, main[45], 46, 9);
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, _lanes) = start(dir.path(), 59, &store);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[46]);
        let ((), told) = ErrorLines::count(NOT_ABOVE, || {
            let lock = qc(&orch.engine, 70, main[45], false);
            orch.engine.adopt_verified_qc(&lock).unwrap();
            orch.engine.recheck_committed_head().unwrap();
            orch.engine.recheck_committed_head().unwrap();
        });
        assert_eq!(told, 1, "{case}");
        assert_eq!(orch.engine.locked_qc().view, 70);
        let _ = round1_votes(&mut orch.output_rx);
        let below = qc(&orch.engine, 60, main[46], false);
        match case {
            "sibling" => {
                let lock = orch.engine.locked_qc().clone();
                assert_eq!(votes(&mut orch, sibling, main[45], lock), vec![]);
            }
            "child below the lock" => {
                assert_eq!(votes(&mut orch, main[47], main[46], below), vec![]);
            }
            "child" => {
                let above = qc(&orch.engine, 75, main[46], false);
                orch.engine.adopt_verified_qc(&above).unwrap();
                let voted = votes(&mut orch, main[47], main[46], above);
                assert_eq!(voted, vec![(76, main[47])]);
            }
            _ => {
                let own = qc(&orch.engine, 70, main[45], true);
                orch.engine.offer_commit(&own);
            }
        }
        assert_eq!(orch.engine.committed_head_diverged(), case == "commit");
    }
}

/// Block 45 is the committed head, the member is in view 71 with a Round-1 lock of view 70,
/// and a commit of view 65 for a block without its header comes by each road. It is on disk
/// at once. The member sends a Timeout, stops and starts again: a block beside the commit
/// gets no vote on a certificate below it, nor on one above it.
#[test]
fn a_known_commit_is_on_disk_before_the_next_signature() {
    for road in ["offer", "late proposal", "Timeout", "TC", "stale Decide"] {
        let (store, main, _) = chain_with_a_fork();
        let known = put(&store, main[45], 46, 9);
        store.lock().unwrap().remove(&known);
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, _lanes) = start(dir.path(), 59, &store);
        let engine = &mut orch.engine;
        engine.on_timeout().unwrap();
        commit(engine, 60, main[45]);
        let old = qc(engine, 60, main[45], false);
        engine
            .adopt_verified_qc(&qc(engine, 70, main[46], false))
            .unwrap();
        assert_eq!(lock_on_disk(dir.path()), Some((60, main[45])));
        let k = qc(engine, 65, known, true);
        match road {
            "offer" => engine.offer_commit(&k),
            "late proposal" => {
                let message = ConsensusMessage::Proposal(proposal(engine, 69, main[47], k));
                let _ = engine.process_event(ConsensusEvent::Message(message));
            }
            "Timeout" => {
                let profile = engine.signing_profile();
                let message = ConsensusMessage::Timeout(TimeoutMessage {
                    view: 71,
                    sender: 1,
                    signature: profile.sign(&test_key(1), &profile.timeout_message(71)),
                    high_qc: k,
                });
                let _ = engine.process_event(ConsensusEvent::Message(message));
            }
            "TC" => {
                let _ = engine.process_view_cert_tc(tc(engine, 69, k));
            }
            _ => commit(engine, 65, known),
        }
        assert_eq!(lock_on_disk(dir.path()), Some((65, known)), "{road}");
        assert_eq!(marker_on_disk(dir.path()), main[45]);
        engine.on_timeout().unwrap();
        assert!(timed_out(&mut orch), "{road}");
        let view = orch.engine.current_view();
        drop(orch);

        let (mut orch, _lanes) = start(dir.path(), view, &store);
        orch.enter_start_view();
        assert_eq!(lock_on_disk(dir.path()), Some((65, known)), "{road}");
        assert!(orch.engine.locked_qc().view >= 65, "{road}");
        let next = tc(&orch.engine, view, old.clone());
        orch.engine.process_view_cert_tc(next).unwrap();
        assert!(orch.engine.current_view() > view);
        assert_eq!(votes(&mut orch, main[46], main[45], old), vec![], "{road}");
        // Nor does one on a later certificate, which the lock alone would let through.
        assert_eq!(vote_for(&mut orch, main[47], main[46]), vec![], "{road}");
        assert!(!orch.engine.committed_head_diverged());
    }
}

/// The commit is above the view. It is on disk at once and nothing writes a snapshot until the
/// member is in its view; a stop before that loses neither the view nor the lock.
#[test]
fn a_known_commit_above_the_view_is_on_disk_at_once() {
    for stopped in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let known = put(&store, main[45], 46, 9);
        store.lock().unwrap().remove(&known);
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, mut _lanes) = start(dir.path(), 59, &store);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[45]);
        let snapshot = dir.path().join("consensus_state.json");
        orch.state_file = Some(snapshot.clone());
        let k = qc(&orch.engine, 90, known, true);
        orch.engine.offer_commit(&k);
        assert_eq!(orch.engine.current_view(), 61);
        assert_eq!(lock_on_disk(dir.path()), Some((90, known)));
        orch.save_consensus_state();
        orch.save_shutdown_state();
        orch.persist_view_change();
        assert!(orch.save_first_snapshot().is_err());
        assert!(!snapshot.exists());
        assert!(orch.refuse_unpersisted_production(61));
        if stopped {
            drop(orch);
            (orch, _lanes) = start(dir.path(), 61, &store);
            orch.enter_start_view();
        } else {
            orch.engine.enter_known_commit().unwrap();
            assert!(!orch.refuse_unpersisted_production(61));
            assert!(snapshot.exists());
        }
        assert_eq!(orch.engine.current_view(), 91, "{stopped}");
        assert_eq!(orch.engine.locked_qc(), &k, "{stopped}");
        assert_eq!(marker_on_disk(dir.path()), main[45]);
    }
}

/// The lock file cannot be written when a commit comes: no vote, but Timeouts go. Once it
/// can, the vote that waited goes.
#[test]
fn a_known_commit_that_is_not_on_disk_holds_the_votes() {
    for timer in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, _lanes) = start(dir.path(), 59, &store);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[45]);
        let lock = qc(&orch.engine, 70, main[46], false);
        orch.engine.adopt_verified_qc(&lock).unwrap();
        let blocker = dir.path().join("locked_qc.bin.tmp");
        std::fs::create_dir(&blocker).unwrap();
        let known = qc(&orch.engine, 65, main[46], true);
        orch.engine.offer_commit(&known);
        assert_eq!(votes(&mut orch, main[47], main[46], lock), vec![]);
        assert_eq!(lock_on_disk(dir.path()), Some((60, main[45])));
        if timer {
            orch.engine.on_timeout().unwrap();
            assert!(timed_out(&mut orch));
            continue;
        }
        std::fs::remove_dir(&blocker).unwrap();
        orch.engine.recheck_committed_head().unwrap();
        assert_eq!(round1_votes(&mut orch.output_rx), vec![(71, main[47])]);
        assert_eq!(lock_on_disk(dir.path()), Some((65, main[46])));
    }
}

/// There is no marker file and no anchor. With the committed head from the snapshot a commit
/// without a header is on disk at once, the head is the marker before it, and the next start
/// has the commit as its lock. With no
/// commit from any source it is not: the next start would take it as its head.
#[test]
fn without_a_marker_file_a_known_commit_is_on_disk_beside_the_snapshots_one() {
    let (store, main, _) = chain_with_a_fork();
    let known = B256::repeat_byte(0x71);
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let last = qc(&probe, 60, main[45], true);
    let k = qc(&probe, 61, known, true);
    let begin = || start_with(dir.path(), 61, last.clone(), || links_of(&store));
    let (mut orch, _lanes) = begin();
    // As the node marks a log that records nothing yet.
    crate::persistence::record_journal_open(&dir.path().join("vote_log.bin")).unwrap();
    orch.engine.offer_commit(&k);
    assert_eq!(lock_on_disk(dir.path()), Some((61, known)));
    let marker = crate::persistence::load_committed_head(&dir.path().join("vote_log.bin"));
    assert_eq!(marker.unwrap().as_ref(), Some(&last));
    drop(orch);
    let (mut orch, _lanes) = begin();
    orch.enter_start_view();
    assert_eq!(orch.engine.locked_qc(), &k);
    let old = qc(&probe, 60, main[45], false);
    assert_eq!(votes(&mut orch, main[46], main[45], old), vec![]);

    let dir = tempfile::tempdir().unwrap();
    let resolver = MarkerResolver::new(Marker::Unavailable, links_of(&store));
    let log = dir.path().join("vote_log.bin");
    let (mut engine, _rx) = engine_at(61, log, Arc::new(resolver));
    engine.offer_commit(&k);
    assert_eq!(engine.locked_qc(), &k);
    assert_eq!(lock_on_disk(dir.path()), None);
}

/// A known commit of view 80 is the lock on disk while the member is in view 61. A verified
/// TC of view 65 moves the view as ever; no vote goes there, and the lock file stays. The
/// member enters the commit's view on the next tick, also after a stop.
#[test]
fn a_tc_below_a_known_commit_moves_the_view_only() {
    for stopped in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, mut _lanes) = start(dir.path(), 59, &store);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[45]);
        let k = qc(&orch.engine, 80, main[46], true);
        orch.engine.offer_commit(&k);
        assert_eq!(orch.engine.current_view(), 61);
        let old = qc(&orch.engine, 60, main[45], false);
        let below = tc(&orch.engine, 65, old.clone());
        orch.engine.process_view_cert_tc(below).unwrap();
        assert_eq!(orch.engine.current_view(), 66);
        assert_eq!(votes(&mut orch, main[46], main[45], old), vec![]);
        assert_eq!(lock_on_disk(dir.path()), Some((80, main[46])));
        if stopped {
            drop(orch);
            (orch, _lanes) = start(dir.path(), 66, &store);
            orch.enter_start_view();
        }
        orch.engine.enter_known_commit().unwrap();
        assert_eq!(orch.engine.current_view(), 81);
        assert_eq!(orch.engine.locked_qc(), &k);
        assert!(!orch.engine.committed_head_diverged());
    }
}

/// No commit is known, or genesis is the head. An abstaining member goes on abstaining with
/// a commit above the floor that has no place yet, and ends with the headers that give it one.
#[test]
fn an_abstention_with_no_known_commit_waits_for_the_place_too() {
    for marker in [Marker::Unavailable, genesis()] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let resolver =
            MarkerResolver::new(marker, links_of(&store)).with_reseed(identity(), vset());
        let log = dir.path().join("vote_log.bin");
        let (mut engine, _rx) = engine_at(61, log, Arc::new(resolver));
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.allow_floor_from_reports();
        assert_eq!(engine.adopt_view_report_floor(72).unwrap(), Some(72));
        let away =
            [main[1], main[2]].map(|hash| (hash, store.lock().unwrap().remove(&hash).unwrap()));
        import(&mut engine, main[2], main[1]);
        commit(&mut engine, 73, main[2]);
        assert!(!engine.recheck_abstention_end() && engine.is_abstaining());

        store.lock().unwrap().extend(away);
        engine.recheck_committed_head().unwrap();
        engine.recheck_abstention_end();
        assert_eq!(marker_on_disk(dir.path()), main[2]);
        assert!(!engine.is_abstaining());
    }
}

/// The marker file reads but does not verify, so no commit is known. One that comes without
/// its header is on disk at once: the next start has that marker beside it and does not take
/// it as its head.
#[test]
fn beside_a_marker_that_does_not_verify_a_known_commit_is_on_disk() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("vote_log.bin");
    let (mut orch, _lanes) = start(dir.path(), 59, &store);
    orch.engine.on_timeout().unwrap();
    let marker = wrongly_signed(&orch.engine, 50, main[40]);
    drop(orch);
    crate::persistence::write_committed_head(&log, &marker).unwrap();
    let known = B256::repeat_byte(0x71);
    let (mut orch, _lanes) = start(dir.path(), 60, &store);
    let k = qc(&orch.engine, 60, known, true);
    orch.engine.offer_commit(&k);
    assert_eq!(lock_on_disk(dir.path()), Some((60, known)));
    drop(orch);
    let (orch, _lanes) = start(dir.path(), 61, &store);
    let resolver = orch.engine.committed_head_resolver();
    assert_eq!(resolver.committed_view(), None);
    assert_eq!(marker_on_disk(dir.path()), main[40]);
}

/// An abstaining member holds a commit above the floor whose header is missing, with and
/// without a marker file. The commit is the lock on disk; the member signs no Timeout, vote
/// or proposal, and a start in between abstains again. With the headers the abstention
/// ends; after that start a commit above the new floor ends it.
#[test]
fn an_abstention_ends_only_with_a_commit_that_has_its_place() {
    use crate::persistence as p;
    use n42_consensus::VoteLogWriter;
    for (marker_file, restart) in [(true, false), (true, true), (false, false), (false, true)] {
        let at = format!("{marker_file} {restart}");
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let last = qc(&probe, 60, main[45], true);
        if marker_file {
            let (mut orch, _lanes) = start(dir.path(), 59, &store);
            orch.engine.on_timeout().unwrap();
            commit(&mut orch.engine, 60, main[45]);
        }
        let begin = || {
            // The mark that the start reads, as `begin_abstention` leaves it.
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
                .unwrap();
            let mut member = start_with(dir.path(), 61, last.clone(), || links_of(&store));
            member.0.engine.allow_floor_from_reports();
            member.0.engine.abstain_without_vote_floor();
            member
        };
        let away =
            [main[46], main[47]].map(|hash| (hash, store.lock().unwrap().remove(&hash).unwrap()));
        let (mut orch, mut _lanes) = begin();
        orch.engine.allow_floor_from_reports();
        assert_eq!(orch.engine.adopt_view_report_floor(72).unwrap(), Some(72));
        import(&mut orch.engine, main[47], main[46]);
        commit(&mut orch.engine, 73, main[47]);
        if restart {
            drop(orch);
            let journal = p::classify_journal(&path).unwrap();
            let plan = p::plan_vote_floor(journal, None, true);
            assert!(matches!(plan, p::VoteFloorPlan::Abstain), "{at}");
            (orch, _lanes) = begin();
            assert!(orch.engine.adopt_view_report_floor(72).unwrap() >= Some(74));
        }
        let engine = &mut orch.engine;
        let k = qc(&probe, 73, main[47], true);
        assert_eq!(lock_on_disk(dir.path()), Some((73, main[47])), "{at}");
        assert_eq!(engine.locked_qc(), &k, "{at}");
        assert!(!engine.recheck_abstention_end() && engine.is_abstaining());
        let justify = qc(&probe, 73, main[47], false);
        assert_eq!(votes(&mut orch, main[48], main[47], justify), vec![]);
        // View 80 is this member's.
        let to_80 = tc(&probe, 79, k.clone());
        orch.engine.process_view_cert_tc(to_80).unwrap();
        assert!(orch.engine.is_current_leader());
        let ready = ConsensusEvent::BlockReady(main[48], None);
        let _ = orch.engine.process_event(ready);
        orch.engine.on_timeout().unwrap();
        assert_eq!(signed(&mut orch), Vec::<String>::new(), "{at}");
        assert!(orch.engine.is_abstaining(), "{at}");

        store.lock().unwrap().extend(away);
        orch.engine.recheck_committed_head().unwrap();
        orch.engine.recheck_abstention_end();
        assert_eq!(marker_on_disk(dir.path()), main[47], "{at}");
        assert_eq!(orch.engine.is_abstaining(), restart, "{at}");
        assert_eq!(orch.engine.locked_qc(), &k, "{at}");
        if restart {
            commit(&mut orch.engine, 95, main[48]);
            assert!(!orch.engine.is_abstaining(), "{at}");
            assert_eq!(lock_on_disk(dir.path()), Some((95, main[48])));
        }
    }
}

/// Block 45 has commits of views 60 and 70, and another block one of view 65. One of the two
/// later ones comes before a stop and the other after the start: the fork in both orders,
/// with and without that block's header.
#[test]
fn a_commit_between_two_of_one_block_is_found_after_a_restart() {
    for between_first in [true, false] {
        for header in [true, false] {
            let (store, main, _) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            let (mut orch, _lanes) = start(dir.path(), 59, &store);
            orch.engine.on_timeout().unwrap();
            commit(&mut orch.engine, 60, main[45]);
            let mut later = [
                qc(&orch.engine, 65, main[46], true),
                qc(&orch.engine, 70, main[45], true),
            ];
            if !between_first {
                later.reverse();
            }
            if !header {
                store.lock().unwrap().remove(&main[46]);
            }
            let at = format!("{between_first} {header}");
            orch.engine.offer_commit(&later[0]);
            let on_disk = (later[0].view, later[0].block_hash);
            assert_eq!(lock_on_disk(dir.path()), Some(on_disk), "{at}");
            assert!(!orch.engine.committed_head_diverged(), "{at}");
            let view = orch.engine.current_view();
            drop(orch);

            let (mut orch, _lanes) = start(dir.path(), view, &store);
            orch.enter_start_view();
            assert!(!orch.engine.committed_head_diverged(), "{at}");
            orch.engine.offer_commit(&later[1]);
            assert!(orch.engine.committed_head_diverged(), "{at}");
        }
    }
}
