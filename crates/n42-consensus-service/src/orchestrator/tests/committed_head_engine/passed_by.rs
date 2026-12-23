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
        assert!(load_divergence_flag(&flag).is_some(), "{asked:?}");
    }
}

/// The commit is on the way: its child names it, whether its header is here or not.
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
            assert!(gets(&mut orch, &main, asked), "{asked:?} {header}");
        }
    }
}

/// A member that joined with an old commit: headers between it and the lock are
/// missing, and so is the commit's. The lock's chain gets what is asked for, before
/// and after the headers are here.
#[test]
fn a_member_with_an_old_commit_goes_on_along_the_locks_chain() {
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
            assert!(gets(&mut orch, &main, asked), "{asked:?} {arrived}");
            assert!(!orch.engine.committed_head_diverged());
        }
    }
}

/// A commit of the committed head's view or an earlier one holds nothing.
#[test]
fn a_commit_at_or_below_the_heads_view_holds_nothing() {
    for asked in EACH {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let mut orch = member(dir.path(), &store, (60, main[45]), &main);
        let found = qc(&orch.engine, 55, B256::repeat_byte(0x71), true);
        orch.engine.offer_commit(&found);
        assert!(gets(&mut orch, &main, asked), "{asked:?}");
    }
}

/// The certificate comes in the header of the block voted for itself, and the block
/// it names is not here: it counts for that very vote.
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
        assert_eq!(signed(&mut orch), on_the_way);
        let missing = orch.engine.committed_head_missing_link();
        assert_eq!(missing, Some((named, 65)));
    }
}
