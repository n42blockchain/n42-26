//! A durable lock whose vote record is gone: the member keeps the lock and waits.

use super::*;
use crate::persistence as p;

/// The view of the lock.
const LOCK: u64 = 12;

/// The ways a vote log can be lost.
const LOST: [&str; 4] = ["absent", "0 bytes", "32 zero bytes", "marked: found no log"];

/// A lock, and a vote log that is `lost`.
fn lock_beside(lost: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.record_lock(&vote_qc(LOCK)).unwrap();
    drop(log);
    std::fs::remove_file(&path).unwrap();
    match lost {
        "absent" => {}
        "0 bytes" => std::fs::write(&path, b"").unwrap(),
        "32 zero bytes" => std::fs::write(&path, [0; 32]).unwrap(),
        _ => p::record_started(&path).unwrap(),
    }
    dir
}

/// Every file of `dir` with its bytes.
fn files(dir: &std::path::Path) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
    let entries = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap());
    entries
        .map(|entry| (entry.file_name(), std::fs::read(entry.path()).unwrap()))
        .collect()
}

/// It waits over any number of starts, with the lock in force. Its floor is above the
/// lock's view, whatever the reports say, and a commit above the floor ends the wait.
#[tokio::test]
async fn a_member_whose_lock_lost_its_vote_record_keeps_the_lock_and_waits() {
    for lost in LOST {
        let dir = lock_beside(lost);
        let path = dir.path().join("vote_log.bin");
        let lock = std::fs::read(p::durable_lock_path(&path)).unwrap();
        for start in 0..3 {
            let member = started_in(dir.path()).unwrap_or_else(|error| panic!("{lost}: {error}"));
            let engine = &member.orch.engine;
            assert!(engine.is_abstaining(), "{lost}, start {start}");
            assert_eq!(engine.locked_qc().view, LOCK, "{lost}, start {start}");
            assert_eq!(load_vote_log(&path).unwrap().vote_floor, VOTE_FLOOR_UNKNOWN);
            let wait = crate::wait_record::load_wait(&path).unwrap().unwrap();
            assert!(wait.least >= LOCK, "{lost}, start {start}: {}", wait.least);
            assert_eq!(std::fs::read(p::durable_lock_path(&path)).unwrap(), lock);
        }
        let mut member = started_in(dir.path()).unwrap();
        collect_from(&mut member, &mut three_reporters(5)).await;
        let floor = collected(&member).expect("collected");
        assert!(floor > LOCK, "{lost}: floor {floor}");
        commit(&mut member, floor);
        assert_eq!(ticket(&mut member), None, "{lost}: not above the floor");
        commit(&mut member, floor + 1);
        let asked = ticket(&mut member).expect("the end is due");
        for data in [false, true] {
            assert!(member.orch.engine.is_abstaining(), "{lost}");
            member.orch.note_arrivals_handed_up(asked, data, true, true);
        }
        member.orch.drive_abstention_end();
        assert!(!member.orch.engine.is_abstaining(), "{lost}");
        assert!(load_vote_log(&path).unwrap().vote_floor > floor, "{lost}");
    }
}

/// With a floor from the operator, 0 included, the start is refused, and so is one of a
/// node that cannot wait. Nothing is written.
#[test]
fn a_lock_alone_takes_no_floor_and_only_a_member_waits_with_it() {
    for lost in LOST {
        let dir = lock_beside(lost);
        let path = dir.path().join("vote_log.bin");
        let before = files(dir.path());
        for floor in [0, 9, 1000] {
            let refused = started_with(dir.path(), Some(floor)).err().expect(lost);
            assert!(refused.contains("Start here WITHOUT a floor"), "{refused}");
            assert!(refused.contains("Do not delete or move locked_qc.bin"));
        }
        for floor in [None, Some(0)] {
            let refused = p::classify_journal_at_start(&path, floor, false).unwrap_err();
            assert!(refused.to_string().contains("partial (AM43)"), "{refused}");
        }
        assert_eq!(files(dir.path()), before, "{lost}");
    }
}

/// A damaged lock or a cut log beside it is refused, not waited with.
#[test]
fn a_damaged_file_is_no_lost_record() {
    let dir = lock_beside("absent");
    let path = dir.path().join("vote_log.bin");
    std::fs::write(&path, [0; 24]).unwrap();
    assert!(started_in(dir.path()).is_err(), "a cut log");
    std::fs::remove_file(&path).unwrap();
    std::fs::write(p::durable_lock_path(&path), b"no lock").unwrap();
    assert!(started_in(dir.path()).is_err(), "a damaged lock");
}

/// Only the plan to wait goes on beside a lock alone.
#[test]
fn a_start_beside_a_lock_alone_never_signs() {
    use VoteFloorPlan::{Abstain, Floor, None as Signs};
    for plan in [Signs, Floor(0), Floor(LOCK + 1)] {
        assert!(p::refuse_signing_with_a_lock_alone(Some(LOCK), plan).is_err());
        assert!(p::refuse_signing_with_a_lock_alone(None, plan).is_ok());
    }
    assert!(p::refuse_signing_with_a_lock_alone(Some(LOCK), Abstain).is_ok());
}
