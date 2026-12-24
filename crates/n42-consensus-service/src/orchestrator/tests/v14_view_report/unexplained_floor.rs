//! A vote log with a floor and no signature: whether anything says how the floor came.

use super::*;
use crate::persistence::{self as p, JournalState};
use crate::wait_record::{WaitReason, load_wait};

const FLOOR: u64 = 200;

fn state(path: &std::path::Path, may_wait: bool) -> JournalState {
    p::classify_journal_at_start(path, None, may_wait)
        .unwrap()
        .state
}

/// A floor alone waits, over any number of starts, and no floor collected later lies
/// below it.
#[tokio::test]
async fn a_floor_that_nothing_explains_is_the_least_one_of_a_wait() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.record_vote_floor(FLOOR).unwrap();
    drop(log);
    assert!(matches!(state(&path, false), JournalState::Present(_)));
    for _ in 0..2 {
        let member = started_in(dir.path()).unwrap();
        assert!(member.orch.engine.is_abstaining());
        let wait = load_wait(&path).unwrap().unwrap();
        assert_eq!((wait.reason, wait.given), (WaitReason::NoSignature, 0));
        assert_eq!(wait.least, FLOOR);
    }
    let mut member = started_in(dir.path()).unwrap();
    collect_from(&mut member, &mut three_reporters(5)).await;
    assert!(collected(&member).unwrap() >= FLOOR);
}

/// Any signature makes it an ordinary record, below or above the floor, a Timeout alone
/// too: the floor binds.
#[test]
fn a_floor_beside_any_signature_is_an_ordinary_record() {
    type Sign = fn(&FileVoteLog, u64) -> n42_consensus::error::ConsensusResult<()>;
    let signs: [Sign; 3] = [
        |log, view| log.record_vote(view),
        |log, view| log.record_commit_vote(view),
        |log, view| log.record_timeout(view),
    ];
    for sign in signs {
        for view in [100, 300] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_vote_floor(FLOOR).unwrap();
            sign(&log, view).unwrap();
            let JournalState::Present(record) = state(&path, true) else {
                panic!("view {view}: lost");
            };
            assert_eq!(record.vote_floor, FLOOR);
            assert_eq!(
                plan_vote_floor(JournalState::Present(record), None, true),
                VoteFloorPlan::Floor(FLOOR)
            );
        }
    }
}

/// The record of the wait that ended explains its floor, beside its lock or a later one.
/// Another floor, a lock below, another block and no lock do not. The marker of a new key
/// explains any floor.
#[test]
fn the_end_of_a_wait_explains_its_floor() {
    let ended = || {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        let commit = commit_qc_for(FLOOR + 1, B256::repeat_byte(7));
        log.begin_wait(9).unwrap();
        log.record_lock(&commit).unwrap();
        log.end_wait(FLOOR, &commit).unwrap();
        (dir, path, log)
    };
    let lost = |path: &std::path::Path| state(path, true) == JournalState::Missing;
    let (_dir, path, log) = ended();
    assert!(!lost(&path));
    log.record_lock(&commit_qc_for(FLOOR + 5, B256::repeat_byte(8)))
        .unwrap();
    assert!(!lost(&path), "a later lock");
    log.record_vote_floor(FLOOR + 6).unwrap();
    assert!(lost(&path), "another floor");

    let lock = p::durable_lock_path;
    let (_dir, path, _log) = ended();
    std::fs::remove_file(lock(&path)).unwrap();
    assert!(lost(&path), "no lock");
    for (view, block) in [(FLOOR, 7), (FLOOR + 1, 9)] {
        let (_dir, path, _log) = ended();
        std::fs::remove_file(lock(&path)).unwrap();
        FileVoteLog::open(path.clone())
            .unwrap()
            .record_lock(&commit_qc_for(view, B256::repeat_byte(block)))
            .unwrap();
        assert!(lost(&path), "lock {view} on block {block}");
    }
    let (_dir, path, _log) = ended();
    std::fs::remove_file(crate::wait_record::signer_state_path(&path)).unwrap();
    assert!(lost(&path), "no record of the end");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.mark_new_key().unwrap();
    log.record_vote_floor(FLOOR).unwrap();
    assert!(!lost(&path), "a new key");
}
