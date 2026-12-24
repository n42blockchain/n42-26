//! A verified commit without its header, below the lock's view and above the
//! committed head's: what a block on the lock's chain gets.

use super::restored_lock::{ErrorLines, start_on};
use super::*;
use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, load_divergence_flag};
use n42_primitives::consensus::PrepareQC;

const PASSED_BY: &str = "is not on the chain from this block";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asked {
    Vote,
    CommitVote,
    Proposal,
}

const EACH: [Asked; 3] = [Asked::Vote, Asked::CommitVote, Asked::Proposal];

/// The committed head is `head`; the lock is block 47 in view 70.
fn member(
    dir: &std::path::Path,
    store: &Store,
    head: (u64, B256),
    main: &[B256],
) -> ConsensusService {
    let (mut orch, _lanes) = start_on(dir, head.0, || links_of(store));
    commit(&mut orch.engine, head.0, head.1);
    let lock = qc(&orch.engine, 70, main[47], false);
    orch.engine.adopt_verified_qc(&lock).unwrap();
    orch
}

/// Whether block 48, on the lock's block, gets what is asked for. This member leads
/// view 80.
fn gets(orch: &mut ConsensusService, main: &[B256], asked: Asked) -> bool {
    let view = if asked == Asked::Proposal { 80 } else { 81 };
    let entry = qc(&orch.engine, view - 1, main[47], false);
    orch.engine.adopt_verified_qc(&entry).unwrap();
    assert_eq!(orch.engine.current_view(), view);
    while orch.output_rx.try_recv().is_ok() {}
    match asked {
        Asked::Vote => propose(&mut orch.engine, view, main[48], main[47], entry),
        Asked::CommitVote => {
            import(&mut orch.engine, main[48], main[47]);
            let message = ConsensusMessage::PrepareQC(PrepareQC {
                view,
                block_hash: main[48],
                qc: qc(&orch.engine, view, main[48], false),
            });
            let event = ConsensusEvent::Message(message);
            orch.engine.process_event(event).unwrap();
        }
        Asked::Proposal => {
            let _ = (orch.engine).process_event(ConsensusEvent::BlockReady(main[48], None));
        }
    }
    signed(orch)
}

/// Whether this member's vote, commit vote or proposal went out.
fn signed(orch: &mut ConsensusService) -> bool {
    std::iter::from_fn(|| orch.output_rx.try_recv().ok()).any(|output| {
        matches!(
            output,
            EngineOutput::SendToValidator(
                _,
                ConsensusMessage::Vote(_) | ConsensusMessage::CommitVote(_)
            ) | EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
        )
    })
}

/// With every link down to the committed head here and the commit not on the way,
/// nothing goes, one ERROR line says so and its header is asked for. The header
/// decides: the flag is written with it, not before.
#[test]
fn a_commit_that_the_chain_passes_by_holds_everything_until_its_header_decides() {
    for asked in EACH {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let fork46 = put(&store, main[45], 46, 9);
        let raw = store.lock().unwrap().remove(&fork46).unwrap();
        let mut orch = member(dir.path(), &store, (60, main[45]), &main);
        let found = qc(&orch.engine, 65, fork46, true);
        orch.engine.offer_commit(&found);
        let (went, told) = ErrorLines::count(PASSED_BY, || {
            let went = gets(&mut orch, &main, asked);
            orch.engine.recheck_committed_head().unwrap();
            went || signed(&mut orch)
        });
        assert_eq!((went, told), (false, 1), "{asked:?}");
        let missing = orch.engine.committed_head_missing_link();
        assert_eq!(missing, Some((fork46, 65)), "{asked:?}");
        let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
        assert!(!flag.exists() && !orch.engine.committed_head_diverged());

        store.lock().unwrap().insert(fork46, raw);
        orch.engine.recheck_committed_head().unwrap();
        orch.engine.recheck_committed_head().unwrap();
        assert!(!signed(&mut orch), "{asked:?}");
        let _ = orch.engine.committed_head_verdict(main[48]);
        assert!(load_divergence_flag(&flag).unwrap().is_some(), "{asked:?}");
    }
}

/// The commit is on the way: it holds nothing once its own header leads down to the
/// committed head.
#[test]
fn a_commit_that_the_chain_meets_holds_nothing() {
    for asked in EACH {
        for header in [true, false] {
            let (store, main, _) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            if !header {
                store.lock().unwrap().remove(&main[46]);
            }
            let mut orch = member(dir.path(), &store, (60, main[45]), &main);
            let found = qc(&orch.engine, 65, main[46], true);
            orch.engine.offer_commit(&found);
            assert_eq!(gets(&mut orch, &main, asked), header, "{asked:?}");
        }
    }
}

/// A member that joined with an old commit: headers between it and the lock are
/// missing, and so is the commit's. The lock's chain waits for them, and gets what is
/// asked for when they are here.
#[test]
fn a_member_with_an_old_commit_goes_on_when_the_headers_are_here() {
    for asked in EACH {
        for arrived in [false, true] {
            let (store, main, _) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            let away: Vec<_> = (6..=45)
                .map(|n| (main[n], store.lock().unwrap().remove(&main[n]).unwrap()))
                .collect();
            let mut orch = member(dir.path(), &store, (5, main[5]), &main);
            let found = qc(&orch.engine, 65, main[40], true);
            orch.engine.offer_commit(&found);
            if arrived {
                store.lock().unwrap().extend(away);
            }
            assert_eq!(gets(&mut orch, &main, asked), arrived, "{asked:?}");
            assert!(!orch.engine.committed_head_diverged());
        }
    }
}

/// A commit of an earlier view than the committed head's holds nothing while a header below
/// the head is missing. With all of them here and its block not among them it is the fork.
#[test]
fn a_commit_at_or_below_the_heads_view_holds_nothing() {
    for asked in EACH {
        for whole in [false, true] {
            let (store, main, _) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            let mut orch = member(dir.path(), &store, (60, main[45]), &main);
            if !whole {
                store.lock().unwrap().remove(&main[40]);
            }
            let found = qc(&orch.engine, 55, B256::repeat_byte(0x71), true);
            orch.engine.offer_commit(&found);
            assert_eq!(gets(&mut orch, &main, asked), !whole, "{asked:?}");
            assert_eq!(orch.engine.committed_head_diverged(), whole, "{asked:?}");
        }
    }
}

/// The commit is placed at once but the lock file cannot be written: neither a vote nor a
/// commit vote nor a proposal goes. Written, it holds none of them.
#[test]
fn a_commit_that_is_not_on_disk_holds_everything() {
    for asked in EACH {
        for writable in [true, false] {
            let (store, main, _) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            let mut orch = member(dir.path(), &store, (60, main[45]), &main);
            if !writable {
                std::fs::create_dir(dir.path().join("locked_qc.bin.tmp")).unwrap();
            }
            let found = qc(&orch.engine, 65, main[46], true);
            orch.engine.offer_commit(&found);
            assert_eq!(gets(&mut orch, &main, asked), writable, "{asked:?}");
        }
    }
}

/// A member catches up on `top` blocks, each with the CommitQC of its parent in the
/// header; it knows the tip's commit from the start, or follows the headers. Returns
/// the signature checks of headers' certificates, the marker writes and the time.
fn catch_up(top: usize, tip_known: bool) -> (u64, usize, std::time::Duration) {
    use crate::committed_head_resolver::EMBEDDED_CHECKS;
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let store: Store = Arc::default();
    let mut main = vec![identity().genesis_hash];
    let mut qcs = HashMap::new();
    for height in 1..=top {
        main.push(put(&store, main[height - 1], height as u64, 0));
        if height > 1 {
            let of_parent = qc(&probe, height as u64 - 1, main[height - 1], true);
            qcs.insert(main[height], wire(of_parent));
        }
    }
    let all = std::mem::take(&mut *store.lock().unwrap());
    let view = top as u64 + 1;
    let links = || Carrying {
        links: links_of(&store),
        qcs: qcs.clone(),
    };
    store.lock().unwrap().insert(main[1], all[&main[1]].clone());
    let (mut orch, _lanes) = start_on(dir.path(), 2, links);
    commit(&mut orch.engine, 1, main[1]);
    if tip_known {
        let tip = qc(&orch.engine, top as u64, main[top], true);
        orch.engine.adopt_verified_qc(&tip).unwrap();
        assert_eq!(orch.engine.current_view(), view);
    }
    let marker = |dir: &std::path::Path| {
        crate::persistence::load_committed_head(&dir.join("vote_log.bin"))
            .unwrap()
            .map(|qc| qc.view)
    };
    let (mut writes, mut last) = (0, marker(dir.path()));
    let checks = EMBEDDED_CHECKS.get();
    let mut spent = std::time::Duration::ZERO;
    for height in 2..=top {
        store
            .lock()
            .unwrap()
            .insert(main[height], all[&main[height]].clone());
        let started = std::time::Instant::now();
        orch.engine
            .process_event(ConsensusEvent::BlockChecked {
                block_hash: main[height],
                parent_hash: main[height - 1],
            })
            .unwrap();
        import(&mut orch.engine, main[height], main[height - 1]);
        orch.engine.recheck_committed_head().unwrap();
        spent += started.elapsed();
        let now = marker(dir.path());
        writes += usize::from(now != last);
        last = now;
        assert!(!orch.engine.committed_head_diverged());
    }
    let reached = if tip_known { top } else { top - 1 };
    assert_eq!(last, Some(reached as u64));
    (EMBEDDED_CHECKS.get() - checks, writes, spent)
}

/// With the tip's commit known a catch-up checks no signature of a header's certificate
/// and writes the marker once; else at most one check a block.
#[test]
fn a_catch_up_checks_each_headers_commit_once() {
    let (checks, writes, _) = catch_up(150, true);
    assert_eq!((checks, writes), (0, 1));
    let (checks, _, _) = catch_up(150, false);
    assert!(checks <= 149, "{checks}");
}

#[test]
#[ignore = "a measurement"]
fn catch_up_cost() {
    for top in [1_000, 4_000] {
        for tip_known in [true, false] {
            let (checks, writes, spent) = catch_up(top, tip_known);
            println!(
                "COST blocks {top} tip known {tip_known}: {checks} checks, {writes} marker \
                 writes, {:?} a block",
                spent / top as u32
            );
        }
    }
}

/// The header of an imported block carries a commit below the known one's view, for a
/// block that is not on the known one's chain: the halt is on disk before the vote
/// that waits for this import, so nothing is signed, nor after a restart. One that
/// does not verify is no evidence; one on that chain costs no signature check.
#[test]
fn a_lower_commit_in_a_header_on_another_chain_halts_before_the_next_signature() {
    use crate::committed_head_resolver::EMBEDDED_CHECKS;
    for (other_chain, verifies) in [(true, true), (true, false), (false, true)] {
        let (store, main, fork44) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let named = if other_chain { fork44 } else { main[44] };
        let carried = wire(qc(&probe, 58, named, verifies));
        let links = || Carrying {
            links: links_of(&store),
            qcs: HashMap::from([(main[47], carried.clone())]),
        };
        let raw47 = store.lock().unwrap().remove(&main[47]).unwrap();
        let (mut orch, _lanes) = start_on(dir.path(), 60, links);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[45]);
        let lock = qc(&orch.engine, 80, main[46], false);
        orch.engine.adopt_verified_qc(&lock).unwrap();
        let message = proposal(&orch.engine, 81, main[47], lock);
        let event = ConsensusEvent::Message(ConsensusMessage::Proposal(message));
        orch.engine.process_event(event).unwrap();
        while orch.output_rx.try_recv().is_ok() {}
        let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
        assert!(!flag.exists());

        let checks = EMBEDDED_CHECKS.get();
        store.lock().unwrap().insert(main[47], raw47);
        import(&mut orch.engine, main[47], main[46]);
        let halted = other_chain && verifies;
        assert_eq!(EMBEDDED_CHECKS.get() - checks, u64::from(other_chain));
        assert_eq!(flag.exists(), halted, "{other_chain} {verifies}");
        assert_eq!(signed(&mut orch), !halted);
        if halted {
            let recorded = load_divergence_flag(&flag).unwrap().unwrap().1.unwrap();
            assert_eq!((recorded.head, recorded.commit), (main[45], fork44));
            orch.engine.on_timeout().unwrap();
            assert!(orch.output_rx.try_recv().is_err());
            drop(orch);
            let (mut orch, _lanes) = start_on(dir.path(), 82, links);
            orch.engine.on_timeout().unwrap();
            assert!(orch.engine.committed_head_diverged());
            assert!(orch.output_rx.try_recv().is_err());
        }
    }
}

/// The certificate comes in the header of the block voted for itself, and the block
/// it names is not here: it counts for that very vote, which waits for that header.
#[test]
fn a_commit_in_the_voted_blocks_own_header_counts_for_that_vote() {
    for on_the_way in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let named = if on_the_way {
            main[46]
        } else {
            B256::repeat_byte(0x71)
        };
        let carried = wire(qc(&probe, 65, named, true));
        let links = || Carrying {
            links: links_of(&store),
            qcs: HashMap::from([(main[48], carried.clone())]),
        };
        let raw48 = store.lock().unwrap().remove(&main[48]).unwrap();
        let raw46 = store.lock().unwrap().get(&main[46]).unwrap().clone();
        let (mut orch, _lanes) = start_on(dir.path(), 60, links);
        commit(&mut orch.engine, 60, main[45]);
        let lock = qc(&orch.engine, 80, main[47], false);
        orch.engine.adopt_verified_qc(&lock).unwrap();
        let message = proposal(&orch.engine, 81, main[48], lock);
        let event = ConsensusEvent::Message(ConsensusMessage::Proposal(message));
        orch.engine.process_event(event).unwrap();
        store.lock().unwrap().insert(main[48], raw48);
        if on_the_way {
            store.lock().unwrap().remove(&main[46]);
        }
        import(&mut orch.engine, main[48], main[47]);
        assert!(!signed(&mut orch));
        let missing = orch.engine.committed_head_missing_link();
        assert_eq!(missing, Some((named, 65)));
        if on_the_way {
            store.lock().unwrap().insert(main[46], raw46);
            orch.engine.recheck_committed_head().unwrap();
            assert!(signed(&mut orch));
        }
    }
}

/// Commit 46 of view 65 has no header here. A proposal on the other side of the committed
/// head, whose certificate is of a lower view, gets no vote and halts nothing.
#[test]
fn a_proposal_alone_halts_nothing() {
    let (store, main, fork44) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    store.lock().unwrap().remove(&main[46]);
    let (mut orch, _lanes) = start_on(dir.path(), 60, || links_of(&store));
    commit(&mut orch.engine, 60, main[45]);
    let found = qc(&orch.engine, 65, main[46], true);
    orch.engine.offer_commit(&found);
    while orch.output_rx.try_recv().is_ok() {}
    let view = orch.engine.current_view();
    let justify = qc(&orch.engine, 50, main[43], false);
    let message = proposal(&orch.engine, view, fork44, justify);
    let _ =
        (orch.engine).process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)));
    import(&mut orch.engine, fork44, main[43]);
    orch.engine.recheck_committed_head().unwrap();
    assert!(!signed(&mut orch));
    assert!(!orch.engine.committed_head_diverged());
    assert!(!dir.path().join(DIVERGENCE_FLAG_FILE).exists());
}
