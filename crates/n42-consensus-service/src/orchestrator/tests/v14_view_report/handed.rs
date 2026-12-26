//! A member that waits with the record that its old directory handed on.

use super::*;
use crate::handover::start::{START_FILE, check_lock, write_begun_for_test};
use crate::persistence as p;
use crate::wait_record::{WaitReason, WaitRecord, load_wait};

const FLOOR: u64 = 22;
const LOCK: u64 = 20;
const SIGNED: u64 = 21;

/// The directory after [`crate::handover::start::Taking::begin`].
fn taken(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("vote_log.bin");
    let lock = vote_qc(LOCK);
    write_begun_for_test(dir, SIGNED, lock.view, lock.block_hash);
    p::write_durable_lock(&path, &lock).unwrap();
    let record = WaitRecord {
        reason: WaitReason::Handed,
        given: FLOOR,
        unproven: true,
        ..WaitRecord::after(&[0; 32], false)
    };
    std::fs::write(&path, record.encode()).unwrap();
    path
}

fn plain(dir: &std::path::Path, floor: Option<u64>) -> Node {
    check_lock(&dir.join("vote_log.bin")).unwrap();
    started_by(dir, floor, false).unwrap()
}

fn import(member: &mut Node, view: u64) {
    member
        .orch
        .engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: vote_qc(view).block_hash,
            parent_hash: identity().genesis_hash,
        })
        .unwrap();
}

/// What had arrived is handled.
fn settle(member: &mut Node, checked: bool) -> bool {
    if let Some(asked) = ticket(member) {
        for data in [false, true] {
            member
                .orch
                .note_arrivals_handed_up(asked, data, checked, true);
        }
        member.orch.drive_abstention_end();
    }
    !member.orch.engine.is_abstaining()
}

/// Over any number of starts nothing is signed before the lock's block is here. Then the
/// member votes above the floor, with the handed lock.
#[test]
fn the_block_of_the_handed_lock_ends_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    let path = taken(dir.path());
    for floor in [Some(FLOOR), None] {
        let mut member = plain(dir.path(), floor);
        assert_eq!(member.orch.engine.given_floor(), Some(FLOOR));
        assert_eq!(member.orch.engine.locked_qc().view, LOCK);
        // Another block, and a commit below the lock.
        import(&mut member, LOCK - 1);
        assert!(!settle(&mut member, true));
        commit(&mut member, LOCK - 1);
        assert!(!settle(&mut member, true));
        assert_eq!(
            load_wait(&path).unwrap().unwrap().reason,
            WaitReason::Handed
        );
    }
    let mut member = plain(dir.path(), None);
    import(&mut member, LOCK);
    assert!(settle(&mut member, true));
    let engine = &member.orch.engine;
    assert!(engine.vote_floor() >= FLOOR);
    assert!(engine.locked_qc().view >= LOCK);
    drop(member);
    assert!(load_wait(&path).unwrap().is_none());
    assert!(load_durable_lock(&path).unwrap().unwrap().view >= LOCK);
    let member = plain(dir.path(), None);
    assert!(!member.orch.engine.is_abstaining());
    assert!(member.orch.engine.vote_floor() >= FLOOR);
}

/// A commit above the handed lock is a higher lock. It ends the wait with its own block, at
/// the floor too, and not before that block is here.
#[test]
fn a_commit_above_the_handed_lock_takes_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = taken(dir.path());
    let mut member = plain(dir.path(), None);
    decide(&mut member, FLOOR, vote_qc(FLOOR).block_hash);
    assert!(!settle(&mut member, true));
    drop(member);
    let mut member = plain(dir.path(), None);
    commit(&mut member, FLOOR);
    assert!(settle(&mut member, true));
    assert_eq!(member.orch.engine.locked_qc().view, FLOOR);
    assert!(member.orch.engine.vote_floor() >= FLOOR);
    assert_eq!(load_durable_lock(&path).unwrap().unwrap().view, FLOOR);
}

/// A commit above the floor ends it too, without the lock's block.
#[test]
fn a_commit_above_the_floor_ends_it_too() {
    let dir = tempfile::tempdir().unwrap();
    taken(dir.path());
    let mut member = plain(dir.path(), None);
    commit(&mut member, FLOOR + 1);
    assert!(settle(&mut member, true));
    assert!(member.orch.engine.locked_qc().view > FLOOR);
}

/// The key was heard above the floor: the handed lock may be lower than one of its own.
/// Only a commit above that message ends the wait, also after another start.
#[test]
fn an_own_message_above_the_floor_bars_the_handed_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = taken(dir.path());
    let mut member = plain(dir.path(), None);
    member.orch.engine.note_own_signed_view(FLOOR + 8);
    import(&mut member, LOCK);
    assert!(!settle(&mut member, true));
    drop(member);
    assert!(load_wait(&path).unwrap().unwrap().own_view >= FLOOR + 8);
    let mut member = plain(dir.path(), None);
    import(&mut member, LOCK);
    assert!(!settle(&mut member, true));
    commit(&mut member, FLOOR + 8);
    assert!(!settle(&mut member, true));
    commit(&mut member, FLOOR + 9);
    assert!(settle(&mut member, true));
}

/// The floor is only the operator's: raised above the message, or above it from the start,
/// it does not make the handed lock the highest one of the key.
#[test]
fn a_higher_floor_does_not_free_the_handed_lock() {
    for (own, first, then) in [
        (FLOOR + 8, FLOOR, FLOOR + 9),
        (SIGNED + 1, FLOOR + 40, FLOOR + 40),
    ] {
        let dir = tempfile::tempdir().unwrap();
        taken(dir.path());
        let mut member = plain(dir.path(), Some(first));
        member.orch.engine.note_own_signed_view(own);
        drop(member);
        let mut member = plain(dir.path(), Some(then));
        assert_eq!(member.orch.engine.given_floor(), Some(then));
        import(&mut member, LOCK);
        assert!(!settle(&mut member, true), "own message in view {own}");
        commit(&mut member, then + 1);
        assert!(settle(&mut member, true));
    }
    // One that the file knows bars nothing.
    let dir = tempfile::tempdir().unwrap();
    taken(dir.path());
    let mut member = plain(dir.path(), None);
    member.orch.engine.note_own_signed_view(SIGNED);
    import(&mut member, LOCK);
    assert!(settle(&mut member, true));
}

/// A lost message leaves the lock to the next question. One that names this key and could
/// not be checked leaves only a commit, after a restart too.
#[test]
fn a_message_that_was_not_checked_holds_the_handed_lock_back() {
    let dir = tempfile::tempdir().unwrap();
    taken(dir.path());
    let mut member = plain(dir.path(), None);
    import(&mut member, LOCK);
    assert!(!settle(&mut member, false));
    drop(member);
    let mut member = plain(dir.path(), None);
    import(&mut member, LOCK);
    let asked = ticket(&mut member).unwrap();
    for data in [false, true] {
        member
            .orch
            .note_arrivals_handed_up(asked, data, false, true);
    }
    member.orch.drive_abstention_end();
    assert!(member.orch.engine.is_abstaining());
    assert!(member.orch.engine.abstention_end_due(), "asks again");
    assert!(member.orch.engine.end_abstention());

    let dir = tempfile::tempdir().unwrap();
    let path = taken(dir.path());
    let mut member = plain(dir.path(), None);
    member.orch.engine.distrust_given_floor();
    drop(member);
    assert!(load_wait(&path).unwrap().unwrap().own_view > SIGNED);
    let mut member = plain(dir.path(), None);
    import(&mut member, LOCK);
    assert!(!settle(&mut member, true));
    commit(&mut member, FLOOR + 1);
    assert!(settle(&mut member, true));
}

/// Without the lock there is no start with the floor alone.
#[test]
fn the_floor_never_stands_without_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = taken(dir.path());
    for name in [START_FILE, "locked_qc.bin"] {
        let kept = std::fs::read(dir.path().join(name)).unwrap();
        std::fs::remove_file(dir.path().join(name)).unwrap();
        check_lock(&path).unwrap_err();
        std::fs::write(dir.path().join(name), kept).unwrap();
    }
    check_lock(&path).unwrap();
}
