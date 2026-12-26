use super::export::{Request as ExportRequest, export};
use super::export_tests::{Ended, tree};
use super::seal::{USED_FILE, read_used};
use super::start::{Plan, Request, START_FILE, check, check_lock, read_begun, refuse_half_begun};
use super::tests::{member, qc};
use super::*;
use crate::first_start::FirstStart;
use crate::persistence::{self as p, FileVoteLog};
use crate::wait_record::{WaitReason, load_wait};
use n42_consensus::{OwnViewRecord, VoteLogWriter};
use std::path::Path;

/// A retired directory, its file and the place of the new directory. The least floor is
/// that for view 565.
struct Moved {
    ended: Ended,
}

const FLOOR: u64 = 568;

impl Moved {
    fn new() -> Self {
        let ended = Ended::new();
        ended.with("file", |request: &ExportRequest<'_>| {
            export(request).unwrap()
        });
        Self { ended }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.ended.root.path().join(name)
    }

    fn check(&self, dir: &str, floor: u64) -> Result<Plan, HandoverError> {
        check(&Request {
            file: &self.at("file"),
            sealed: &self.ended.dir(),
            dir: &self.at(dir),
            member: &member(),
            floor,
        })
    }

    fn take(&self, dir: &str, floor: u64) {
        match self.check(dir, floor).unwrap() {
            Plan::Take(taking) => taking.begin().unwrap(),
            Plan::LeftOut(why) => panic!("{why}"),
        }
    }

    /// Refused, with nothing changed anywhere.
    fn refused(&self, dir: &str, floor: u64) -> String {
        let before = tree(self.ended.root.path());
        let error = self.check(dir, floor).expect_err("refused").to_string();
        assert_eq!(tree(self.ended.root.path()), before, "{error}");
        error
    }

    fn left_out(&self, dir: &str, floor: u64) -> String {
        match self.check(dir, floor).unwrap() {
            Plan::LeftOut(why) => why,
            Plan::Take(_) => panic!("taken"),
        }
    }

    /// The new directory waits with the file's lock.
    fn assert_waits(&self, dir: &str, floor: u64) {
        let log = self.at(dir).join("vote_log.bin");
        let wait = load_wait(&log).unwrap().unwrap();
        assert_eq!((wait.reason, wait.given), (WaitReason::Handed, floor));
        assert_eq!(p::load_durable_lock(&log).unwrap().unwrap().view, 563);
        let begun = read_begun(&self.at(dir)).unwrap().unwrap();
        let used = read_used(&self.ended.dir()).unwrap().unwrap();
        assert_eq!((begun.file, begun.token), (used.file, used.token));
        check_lock(&log).unwrap();
        refuse_half_begun(&log).unwrap();
        // The note stays as the first start with the file wrote it, whatever comes later.
        let kind = || {
            let note = crate::first_start::load(&self.at(dir)).unwrap().unwrap();
            note.first_start
        };
        let first = kind();
        assert!(
            matches!(first, FirstStart::Handover { file, floor: FLOOR } if file == begun.file),
            "{first:?}"
        );
        let key = member()
            .validators
            .get_public_key(member().index)
            .unwrap()
            .to_bytes();
        let later = FirstStart::of(None, None);
        crate::first_start::begin(&self.at(dir), member().genesis_hash, &key, later, "2").unwrap();
        assert_eq!(kind(), first);
    }

    fn log(&self, dir: &str) -> FileVoteLog {
        FileVoteLog::open(self.at(dir).join("vote_log.bin")).unwrap()
    }
}

#[test]
fn a_file_is_taken_once_and_the_same_start_goes_on() {
    let moved = Moved::new();
    assert!(moved.refused("new", FLOOR - 1).contains("too low"));
    moved.take("new", FLOOR);
    moved.assert_waits("new", FLOOR);
    // The same command again, and one with a higher floor; never a lower one.
    moved.take("new", FLOOR);
    moved.assert_waits("new", FLOOR);
    moved.take("new", FLOOR + 8);
    moved.assert_waits("new", FLOOR + 8);
    assert!(moved.refused("new", FLOOR).contains("is below"));
    // Another directory, and one made anew at the same path.
    assert!(moved.refused("other", FLOOR).contains("dead"));
    std::fs::rename(moved.at("new"), moved.at("aside")).unwrap();
    assert!(moved.refused("new", FLOOR + 8).contains("dead"));
    // Nor does the retired directory give the file again.
    let error = moved
        .ended
        .with("again", |request| export(request).unwrap_err());
    assert!(matches!(error, HandoverError::Used), "{error}");
}

#[test]
fn a_stop_at_each_step_is_made_good_by_the_same_start() {
    for stop in ["noted", "token", "note", "lock", "log", "end"] {
        let moved = Moved::new();
        let Plan::Take(taking) = moved.check("new", FLOOR).unwrap() else {
            panic!("left out")
        };
        let stopped = taking.begin_with(&|step| match step == stop {
            true => Err(HandoverError::Start("stop".to_owned())),
            false => Ok(()),
        });
        stopped.unwrap_err();
        let log = moved.at("new").join("vote_log.bin");
        // Without the file nothing starts here in between; no floor is there without the lock.
        let begun = moved.at("new").join(START_FILE).exists();
        assert_eq!(
            refuse_half_begun(&log).is_err(),
            begun && stop != "end",
            "{stop}"
        );
        assert_eq!(log.exists(), stop == "end");
        check_lock(&log).unwrap();
        moved.take("new", FLOOR);
        moved.assert_waits("new", FLOOR);
    }
}

#[test]
fn a_directory_that_was_in_use_does_not_take_the_file() {
    let moved = Moved::new();
    // An ordinary record below the file, and one that passed the floor with a lower lock.
    let log = moved.at("new").join("vote_log.bin");
    std::fs::create_dir(moved.at("new")).unwrap();
    let record = moved.log("new");
    record.record_vote(100).unwrap();
    assert!(moved.refused("new", FLOOR).contains("does not cover"));
    record
        .record_lock(&qc(400, B256::repeat_byte(4), Domain::Prepare))
        .unwrap();
    record.record_vote(FLOOR + 2).unwrap();
    assert!(moved.refused("new", FLOOR).contains("lock of view 400"));
    // The same view, another block.
    record
        .record_lock(&qc(563, B256::repeat_byte(4), Domain::Prepare))
        .unwrap();
    assert!(moved.refused("new", FLOOR).contains("does not cover"));
    // A higher one covers the file.
    record
        .record_lock(&qc(570, B256::repeat_byte(4), Domain::Prepare))
        .unwrap();
    assert!(moved.left_out("new", FLOOR).contains("left out"));
    // Lost beside other files.
    std::fs::remove_file(&log).unwrap();
    assert!(moved.refused("new", FLOOR).contains("in use before"));
    std::fs::remove_file(moved.at("new").join("locked_qc.bin")).unwrap();
    // It waits for another reason.
    let record = moved.log("new");
    record.begin_wait(9).unwrap();
    assert!(moved.refused("new", FLOOR).contains("which waits"));
}

/// The wait ended: the member's own record covers the file from then on.
#[test]
fn after_the_wait_the_file_is_left_out() {
    let moved = Moved::new();
    moved.take("new", FLOOR);
    let lock = p::load_durable_lock(&moved.at("new").join("vote_log.bin"));
    moved
        .log("new")
        .end_wait(FLOOR, &lock.unwrap().unwrap())
        .unwrap();
    assert!(moved.left_out("new", FLOOR).contains("covers it"));
    // Also when the retired directory is gone.
    std::fs::remove_file(moved.ended.dir().join(USED_FILE)).unwrap();
    assert!(moved.left_out("new", FLOOR).contains("covers it"));
    assert!(moved.refused("new", FLOOR + 8).contains("does not cover"));
}

#[test]
fn a_waiting_member_without_its_lock_ends_the_start() {
    let moved = Moved::new();
    moved.take("new", FLOOR);
    let log = moved.at("new").join("vote_log.bin");
    let lock = moved.at("new").join("locked_qc.bin");
    let kept = std::fs::read(&lock).unwrap();
    std::fs::remove_file(&lock).unwrap();
    check_lock(&log).unwrap_err();
    moved.refused("new", FLOOR);
    p::write_durable_lock(&log, &qc(562, B256::repeat_byte(4), Domain::Prepare)).unwrap();
    check_lock(&log).unwrap_err();
    std::fs::write(&lock, kept).unwrap();
    check_lock(&log).unwrap();
    std::fs::remove_file(moved.at("new").join(START_FILE)).unwrap();
    check_lock(&log).unwrap_err();
    moved.refused("new", FLOOR);
}

/// A message of the own key above the floor: the wait has another reason, and the file
/// says nothing more.
#[test]
fn after_a_message_of_the_own_key_the_file_is_left_out() {
    let moved = Moved::new();
    moved.take("new", FLOOR);
    let own = OwnViewRecord {
        view: 600,
        count: 1,
        signed_elsewhere: true,
    };
    moved.log("new").raise_own_view(&own).unwrap();
    assert!(moved.left_out("new", FLOOR).contains("above view 600"));
}

#[test]
fn the_retired_directory_has_to_be_as_it_was() {
    let moved = Moved::new();
    let sealed = moved.ended.dir();
    let mark = std::fs::read(sealed.join(p::RETIRED_FILE)).unwrap();
    std::fs::write(sealed.join("timeout_count.bin"), "x").unwrap();
    assert!(
        moved
            .refused("new", FLOOR)
            .contains("timeout_count.bin has changed")
    );
    std::fs::remove_file(sealed.join("timeout_count.bin")).unwrap();
    std::fs::remove_file(sealed.join(p::RETIRED_FILE)).unwrap();
    assert!(moved.refused("new", FLOOR).contains("is not retired"));
    std::fs::write(sealed.join(p::RETIRED_FILE), mark).unwrap();
    // A note of another start.
    std::fs::write(sealed.join(USED_FILE), "x").unwrap();
    moved.refused("new", FLOOR);
    std::fs::remove_file(sealed.join(USED_FILE)).unwrap();
    // The new directory around the file, or the retired one itself.
    let inside = |dir: &Path| {
        check(&Request {
            file: &moved.at("file"),
            sealed: &sealed,
            dir,
            member: &member(),
            floor: FLOOR,
        })
        .unwrap_err()
    };
    inside(moved.ended.root.path());
    inside(&sealed);
    moved.take("new", FLOOR);
}

/// A file that was cut off while it was written is no use of the directory.
#[test]
fn the_part_of_a_cut_off_write_is_no_dead_end() {
    for (stop, part) in [
        ("token", "handover_start.tmp"),
        ("lock", "locked_qc.bin.tmp"),
        ("log", "vote_log.tmp"),
    ] {
        let moved = Moved::new();
        let Plan::Take(taking) = moved.check("new", FLOOR).unwrap() else {
            panic!("left out")
        };
        taking
            .begin_with(&|step| match step == stop {
                true => Err(HandoverError::Start("stop".to_owned())),
                false => Ok(()),
            })
            .unwrap_err();
        std::fs::write(moved.at("new").join(part), [7; 5]).unwrap();
        moved.take("new", FLOOR);
        moved.assert_waits("new", FLOOR);
    }
}

/// The head may have moved since the floor was held against it: a raise asks for no new proof.
#[test]
fn a_raised_floor_stays_proven() {
    let moved = Moved::new();
    moved.take("new", FLOOR);
    let log = moved.at("new").join("vote_log.bin");
    let unproven = || load_wait(&log).unwrap().unwrap().unproven;
    assert!(unproven());
    crate::given_floor::prove_given_floor(&log, || Ok(0)).unwrap();
    assert!(!unproven());
    moved.take("new", FLOOR + 8);
    moved.assert_waits("new", FLOOR + 8);
    assert!(!unproven());
}
