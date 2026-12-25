//! What the vote log holds while a member waits, over stops at every write.

use super::*;
use crate::persistence as p;
use crate::wait_record::{WaitReason, load_signer_state, load_wait};

/// Where the child process of a test works.
const DIR: &str = "N42_TEST_WAIT_DIR";
/// Set: it stays alive once its floor is collected.
const STAY: &str = "N42_TEST_WAIT_STAY";
/// The highest certificate that the reports show.
const SHOWN: u64 = 5;

fn log_of(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("vote_log.bin")
}

/// A round of reports from three members; returns the floor.
async fn round_of(member: &mut Node) -> u64 {
    round_that_shows(member, SHOWN).await
}

async fn round_that_shows(member: &mut Node, view: u64) -> u64 {
    collect_from(member, &mut three_reporters(view)).await;
    collected(member).expect("collected")
}

/// The commit of `view` comes, and everything that had arrived is handled.
fn commit_and_look(member: &mut Node, view: u64) {
    commit(member, view);
    if let Some(asked) = ticket(member) {
        for data in [false, true] {
            member.orch.note_arrivals_handed_up(asked, data, true, true);
        }
        member.orch.drive_abstention_end();
    }
}

/// A collected floor on the disk is the least value of the next one: after a restart no
/// commit ends the wait by it.
#[tokio::test]
async fn a_collected_floor_ends_no_wait_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(dir.path());
    let mut member = started_in(dir.path()).unwrap();
    round_of(&mut member).await;
    // The next round of this process gave more than its certificates show.
    member.orch.engine.allow_floor_from_reports();
    let floor = member.orch.engine.adopt_view_report_floor(70).unwrap();
    let floor = floor.expect("it waits");
    let wait = load_wait(&path).unwrap().expect("it waits");
    assert_eq!((wait.given, wait.least), (0, floor));
    assert_eq!(wait.reason, WaitReason::Lost);
    drop(member);

    let mut member = started_in(dir.path()).unwrap();
    for view in [floor + 1, floor + 9] {
        commit_and_look(&mut member, view);
        assert!(member.orch.engine.is_abstaining(), "commit {view}");
        assert_eq!(member.orch.engine.vote_floor(), 0);
    }
    assert_eq!(load_wait(&path).unwrap().map(|wait| wait.given), Some(0));
    assert_eq!(load_signer_state(&path).unwrap(), None);
    drop(member);
    // The next round shows less and does not go below it; then a commit ends the wait.
    let mut member = started_in(dir.path()).unwrap();
    let again = round_that_shows(&mut member, 0).await;
    assert!(again >= floor, "{again} below {floor}");
    commit_and_look(&mut member, again + 1);
    assert!(!member.orch.engine.is_abstaining());
}

/// The key's own Vote of `view` comes back.
fn own_vote(member: &mut Node, view: u64) {
    let key = test_key(0);
    let block_hash = B256::repeat_byte(0x77);
    let message =
        n42_primitives::consensus::h2_v4_vote_signing_message(identity(), view, block_hash);
    let vote = n42_primitives::consensus::Vote {
        view,
        block_hash,
        voter: 0,
        signature: key.sign_h2_v4(&message),
    };
    member
        .orch
        .engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
        .unwrap();
}

/// An own old message says that the key signed there, not that it signed nowhere above:
/// without a floor no commit above it ends the wait, before and after a restart.
#[test]
fn an_own_message_without_a_floor_lets_no_commit_end_the_wait() {
    for restart in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(dir.path());
        let mut member = started_in(dir.path()).unwrap();
        own_vote(&mut member, 20);
        let wait = load_wait(&path).unwrap().unwrap();
        assert_eq!((wait.own_view, wait.given), (20, 0));
        if restart {
            drop(member);
            member = started_in(dir.path()).unwrap();
        }
        for view in [21, 60] {
            commit_and_look(&mut member, view);
            assert!(member.orch.engine.is_abstaining(), "{restart}: {view}");
        }
        assert_eq!(load_wait(&path).unwrap().unwrap().own_view, 20);
    }
}

/// With a floor the commit lies above both, before and after a restart.
#[tokio::test]
async fn an_own_message_above_the_floor_asks_for_a_commit_above_both() {
    for restart in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut member = started_in(dir.path()).unwrap();
        own_vote(&mut member, 40);
        if restart {
            drop(member);
            member = started_in(dir.path()).unwrap();
        }
        let floor = round_of(&mut member).await;
        assert!(floor < 30, "{floor}");
        for view in [30, 40] {
            commit_and_look(&mut member, view);
            assert!(member.orch.engine.is_abstaining(), "{restart}: {view}");
        }
        commit_and_look(&mut member, 41);
        assert!(!member.orch.engine.is_abstaining(), "{restart}");
    }
}

/// A floor that cannot be written is not taken: nothing would hold the next one above it.
#[test]
fn a_collected_floor_is_taken_only_once_it_is_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let mut member = started_in(dir.path()).unwrap();
    // The replacement cannot be created.
    std::fs::create_dir(dir.path().join("vote_log.tmp")).unwrap();
    assert!(member.orch.engine.adopt_view_report_floor(70).is_err());
    assert_eq!(collected(&member), None);
    std::fs::remove_dir(dir.path().join("vote_log.tmp")).unwrap();
    assert_eq!(
        member.orch.engine.adopt_view_report_floor(70).unwrap(),
        Some(70)
    );
    let wait = load_wait(&log_of(dir.path())).unwrap().unwrap();
    assert_eq!(wait.least, 70);
    // The next start knows it, and nothing else here names such a view.
    drop(member);
    let mut member = started_in(dir.path()).unwrap();
    member.orch.engine.allow_floor_from_reports();
    let next = member.orch.engine.adopt_view_report_floor(5).unwrap();
    assert_eq!(next, Some(70));
}

/// While the log says that the member waits it takes no record of a signature. The end is
/// one record, and the log takes them again.
#[test]
fn a_log_that_waits_takes_no_signature() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(dir.path());
    let log = FileVoteLog::open(path.clone()).unwrap();
    for (record, view) in [(0, 7), (1, 6), (2, 8)] {
        match record {
            0 => log.record_vote(view),
            1 => log.record_commit_vote(view),
            _ => log.record_timeout(view),
        }
        .unwrap();
    }
    log.begin_wait(9).unwrap();
    let before = std::fs::read(&path).unwrap();
    // No reader of 8, 16, 24, 32 or 40 bytes takes it for its own form.
    assert_eq!(before.len(), 104);
    assert_eq!(before[24..32], [0xff; 8]);
    assert!(log.record_vote(20).is_err());
    assert!(log.record_commit_vote(20).is_err());
    assert!(log.record_timeout(20).is_err());
    assert!(log.record_vote_floor(8).is_err(), "below the least floor");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    p::record_started(&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let kept = p::VoteLogRecord {
        last_voted_view: 7,
        last_commit_voted_view: 6,
        last_timeout_view: 8,
        vote_floor: VOTE_FLOOR_UNKNOWN,
    };
    assert_eq!(load_vote_log(&path).unwrap(), kept);

    log.end_wait(12, &commit_qc_for(13, B256::repeat_byte(13)))
        .unwrap();
    let ended = std::fs::read(&path).unwrap();
    assert_eq!(ended.len(), 40);
    assert_eq!(&ended[32..], b"N42STRT1");
    assert_eq!(load_vote_log(&path).unwrap().vote_floor, 12);
    let state = load_signer_state(&path).unwrap().unwrap();
    assert_eq!(
        (state.floor, state.lock_view, state.lock_hash),
        (12, 13, B256::repeat_byte(13))
    );
    log.record_vote(20).unwrap();
    assert_eq!(load_vote_log(&path).unwrap().last_voted_view, 20);
}

/// A given floor and a collected one are two fields.
#[test]
fn a_floor_that_was_collected_is_not_taken_for_a_given_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(dir.path());
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.begin_wait(3).unwrap();
    let begun = std::fs::read(&path).unwrap();
    log.raise_least_floor(40).unwrap();
    let raised = std::fs::read(&path).unwrap();
    assert_eq!(raised[..52], begun[..52]);
    assert_eq!(raised[52..60], 40u64.to_le_bytes());
    assert_eq!(raised[60..72], begun[60..72]);
    log.raise_least_floor(12).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), raised, "never lowered");
}

/// Any byte that is not as it was written refuses the start, and so does another length.
#[test]
fn a_damaged_wait_refuses_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(dir.path());
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.begin_wait(9).unwrap();
    drop(log);
    let whole = std::fs::read(&path).unwrap();
    let refused = |bytes: &[u8], what: &str| {
        std::fs::write(&path, bytes).unwrap();
        assert!(load_vote_log(&path).is_err(), "{what}: read");
        assert!(FileVoteLog::open(path.clone()).is_err(), "{what}: opened");
        assert!(
            p::classify_journal(&path).is_err(),
            "{what}: taken at a start"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{what}: written");
    };
    for at in 0..whole.len() {
        let mut bytes = whole.clone();
        bytes[at] ^= 1;
        refused(&bytes, &format!("byte {at}"));
    }
    for len in [41, 72, 103] {
        refused(&whole[..len], &format!("{len} bytes"));
    }
    refused(&[&whole[..], &[0]].concat(), "105 bytes");
    // Whole, and yet not known: a later version, another reason, a bit without a meaning.
    for (at, value) in [(40, 2), (42, 0), (42, 4), (43, 16)] {
        let mut bytes = whole.clone();
        bytes[at] = value;
        let sum = blake3::hash(&bytes[..72]);
        bytes[72..].copy_from_slice(sum.as_bytes());
        refused(&bytes, &format!("byte {at} = {value}"));
    }
    std::fs::write(&path, &whole).unwrap();
    assert!(started_in(dir.path()).unwrap().orch.engine.is_abstaining());
}

/// The floors and the lock of an earlier wait hold the next one up, and a record of them
/// that cannot be read refuses the start.
#[tokio::test]
async fn a_second_loss_stays_above_the_first_ones_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(dir.path());
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.begin_wait(1).unwrap();
    log.end_wait(50, &commit_qc_for(61, B256::repeat_byte(61)))
        .unwrap();
    drop(log);
    std::fs::remove_file(&path).unwrap();
    let mut member = started_in(dir.path()).unwrap();
    assert!(load_wait(&path).unwrap().unwrap().least >= 61);
    assert!(round_of(&mut member).await >= 61);
    drop(member);
    let state = crate::wait_record::signer_state_path(&path);
    let mut bytes = std::fs::read(&state).unwrap();
    bytes[10] ^= 1;
    std::fs::write(&state, bytes).unwrap();
    assert!(started_in(dir.path()).is_err());
}

/// What the child does: it starts in `dir`, collects a floor and sees a commit above it.
async fn wait_through(dir: &std::path::Path) {
    let mut member = started_in(dir).unwrap();
    let floor = round_of(&mut member).await;
    if std::env::var_os(STAY).is_some() {
        std::fs::write(dir.join("collected"), floor.to_string()).unwrap();
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    commit_and_look(&mut member, floor + 1);
    assert!(!member.orch.engine.is_abstaining());
}

fn child(test: &str, dir: &std::path::Path) -> std::process::Command {
    let name = format!("{}::{test}", module_path!().split_once("::").unwrap().1);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([name.as_str(), "--exact"])
        .env(DIR, dir)
        .env_remove(STAY)
        .env_remove("N42_QUALIFICATION_ABORT_AT");
    child
}

/// The process stops at every write of the beginning, of a collected floor and of the
/// end. The next start waits, or finds the end whole: the floor, and the lock above it.
#[tokio::test]
async fn a_stop_at_any_write_leaves_a_wait_or_its_whole_end() {
    if let Some(dir) = std::env::var_os(DIR) {
        return wait_through(std::path::Path::new(&dir)).await;
    }
    const REPLACED: [&str; 3] = [
        "vote_log_replacement_written",
        "vote_log_replaced",
        "vote_wait_persisted",
    ];
    // How far the member had come before: not at all, waiting, with a floor collected.
    for (before, points) in [
        (0, &REPLACED[..]),
        (1, &REPLACED[..]),
        (
            2,
            &[
                "signer_state_written",
                "signer_state_persisted",
                "vote_log_replacement_written",
                "vote_log_replaced",
                "vote_floor_persisted",
                "",
            ],
        ),
    ] {
        for point in points {
            let at = format!("{before}, {point}");
            let dir = tempfile::tempdir().unwrap();
            let path = log_of(dir.path());
            if before > 0 {
                let mut member = started_in(dir.path()).unwrap();
                if before > 1 {
                    round_of(&mut member).await;
                }
            }
            let least = load_wait(&path).unwrap().map_or(0, |wait| wait.least);
            let output = child(
                "a_stop_at_any_write_leaves_a_wait_or_its_whole_end",
                dir.path(),
            )
            .env("N42_QUALIFICATION_ABORT_AT", point)
            .output()
            .unwrap();
            assert_eq!(
                output.status.success(),
                point.is_empty(),
                "{at}: {output:?}"
            );
            let ended =
                before == 2 && ["vote_log_replaced", "vote_floor_persisted", ""].contains(point);
            let mut member = started_in(dir.path()).unwrap_or_else(|error| panic!("{at}: {error}"));
            assert_eq!(member.orch.engine.is_abstaining(), !ended, "{at}");
            if ended {
                let floor = load_vote_log(&path).unwrap().vote_floor;
                let state = load_signer_state(&path).unwrap().unwrap();
                assert!(floor >= least, "{at}");
                assert_eq!(state.floor, floor, "{at}");
                let lock = load_durable_lock(&path).unwrap().unwrap();
                assert_eq!(
                    (lock.view, lock.block_hash),
                    (state.lock_view, state.lock_hash)
                );
                assert!(member.orch.engine.vote_floor() >= floor, "{at}");
                continue;
            }
            assert!(load_wait(&path).unwrap().unwrap().least >= least, "{at}");
            commit_and_look(&mut member, 40);
            assert!(member.orch.engine.is_abstaining(), "{at}");
            let floor = round_of(&mut member).await;
            assert!(floor >= least, "{at}");
            commit_and_look(&mut member, floor.max(40) + 1);
            assert!(!member.orch.engine.is_abstaining(), "{at}");
        }
    }
}

/// The process is killed while the member waits with its floor collected. The next one
/// waits too, over a commit above that floor.
#[tokio::test]
async fn a_wait_outlives_the_process() {
    if let Some(dir) = std::env::var_os(DIR) {
        return wait_through(std::path::Path::new(&dir)).await;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(dir.path());
    let mut process = child("a_wait_outlives_the_process", dir.path())
        .env(STAY, "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready = dir.path().join("collected");
    let mut floor = None;
    for _ in 0..600 {
        floor = std::fs::read_to_string(&ready)
            .ok()
            .and_then(|text| text.parse::<u64>().ok());
        if floor.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    process.kill().unwrap();
    process.wait().unwrap();
    let floor = floor.expect("the child collected a floor");
    let mut member = started_in(dir.path()).unwrap();
    assert!(member.orch.engine.is_abstaining());
    assert_eq!(load_wait(&path).unwrap().unwrap().least, floor);
    commit_and_look(&mut member, floor + 1);
    assert!(member.orch.engine.is_abstaining());
    assert_eq!(
        member
            .orch
            .engine
            .sign_view_report(1, B256::ZERO, B256::ZERO),
        None
    );
}
