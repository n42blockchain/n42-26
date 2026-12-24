//! Floor 0, "no key of this chain ever signed": one write, and what lies beside it.

use super::*;
use crate::persistence::{self as p, JournalState};

const DIR: &str = "N42_TEST_NEW_KEY_DIR";
const POINTS: [&str; 3] = [
    "vote_log_replacement_written",
    "vote_log_replaced",
    "vote_floor_persisted",
];

fn plan(path: &std::path::Path, floor: Option<u64>, stored: StoredViews) -> VoteFloorPlan {
    let journal = p::classify_journal_at_start(path, floor, true)
        .unwrap()
        .state;
    let checked = check_stored_views(path, journal, floor, true, || Ok(stored)).unwrap();
    checked.hold(plan_vote_floor(checked.journal, floor, true))
}

/// Blocks beside the mark were followed: the first signature ends the mark. Nothing is
/// voted up to the highest view that is stored or was reached, and later starts go on.
#[test]
fn a_new_key_that_followed_blocks_signs_above_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    p::record_started(&path).unwrap();
    FileVoteLog::open(path.clone())
        .unwrap()
        .mark_new_key()
        .unwrap();
    let stored = |block, named, snapshot| StoredViews {
        block: Some(block),
        named,
        snapshot: Some(snapshot),
        ..Default::default()
    };
    for (views, highest) in [
        (stored(5, 4, 3), 5),
        (stored(5, 9, 3), 9),
        (stored(5, 4, 12), 12),
    ] {
        for floor in [None, Some(0)] {
            assert_eq!(plan(&path, floor, views), VoteFloorPlan::Floor(highest));
        }
        assert_eq!(plan(&path, Some(40), views), VoteFloorPlan::Floor(40));
    }
    // The floor is written; it follows on, stops again without a signature.
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.record_vote_floor(12).unwrap();
    assert_eq!(
        plan(&path, None, stored(30, 30, 31)),
        VoteFloorPlan::Floor(31)
    );
    // With a signature the record says it all.
    log.record_timeout(32).unwrap();
    assert_eq!(
        plan(&path, None, stored(50, 50, 50)),
        VoteFloorPlan::Floor(12)
    );
}

/// What cannot be read whole may name any view: such a start waits.
#[test]
fn a_new_key_beside_what_cannot_be_read_waits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    drop(FileVoteLog::open(path.clone()).unwrap());
    record_new_key(&path).unwrap();
    let journal = classify_journal(&path).unwrap();
    assert!(matches!(journal, JournalState::Present(record) if record.is_empty()));
    let damaged = || StoredViews {
        block: Some(5),
        damaged: true,
        ..Default::default()
    };
    for stored in [Ok(damaged()), Err("no header".to_owned())] {
        let checked = check_stored_views(&path, journal, None, true, || stored).unwrap();
        let plan = checked.hold(plan_vote_floor(checked.journal, None, true));
        assert_eq!(plan, VoteFloorPlan::Abstain);
    }
    assert!(!journal.rules_out_abstention());
}

/// Starts in `dir` with floor 0, as the node does it.
fn start_new(dir: &std::path::Path) -> Result<Node, String> {
    p::record_started(&dir.join("vote_log.bin")).unwrap();
    started_with(dir, Some(0))
}

/// A stop at any write leaves a start that signs, or one whose record is lost: nothing
/// else. Floor 0 may be given again then.
#[test]
fn a_stop_while_floor_0_is_written_leaves_a_new_key_or_a_lost_record() {
    if let Some(dir) = std::env::var_os(DIR) {
        drop(start_new(std::path::Path::new(&dir)).unwrap());
        return;
    }
    let name = format!(
        "{}::a_stop_while_floor_0_is_written_leaves_a_new_key_or_a_lost_record",
        module_path!().split_once("::").unwrap().1
    );
    // The first case: a member that waited in view 1 is told that its key is new.
    for waited in [false, true] {
        for point in POINTS {
            let at = format!("{point}, waited: {waited}");
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            match waited {
                true => FileVoteLog::open(path.clone())
                    .unwrap()
                    .begin_wait(1)
                    .unwrap(),
                false => p::record_started(&path).unwrap(),
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact"])
                .env(DIR, dir.path())
                .env("N42_QUALIFICATION_ABORT_AT", point)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{at}: {output:?}");
            let new = p::load_new_key(&path).unwrap();
            assert_eq!(new, point != POINTS[0], "{at}");
            let log = load_vote_log(&path).unwrap();
            assert!(new || log.is_empty() || log.vote_floor == VOTE_FLOOR_UNKNOWN);
            let _ = p::finish_vote_floor_request(&path);
            let plain = started_in(dir.path()).unwrap();
            assert_eq!(plain.orch.engine.is_abstaining(), !new, "{at}");
        }
    }
}
