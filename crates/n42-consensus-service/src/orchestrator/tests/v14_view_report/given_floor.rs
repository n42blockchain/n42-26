//! A floor from the operator: a member waits with it, and where it is taken.

use super::*;
use crate::given_floor::{given_floor_of_a_start, prove_given_floor};
use crate::persistence::{self as p, JournalState};
use crate::wait_record::{load_signer_state, load_wait};

const DIR: &str = "N42_TEST_GIVEN_DIR";
const STAY: &str = "N42_TEST_GIVEN_STAY";
const FLOOR: u64 = 22;

fn log_of(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("vote_log.bin")
}

/// A start whose command allows no floor from reports.
fn plain(dir: &std::path::Path, floor: Option<u64>) -> Result<Node, String> {
    started_by(dir, floor, false)
}

/// The commit of `view` comes, and what had arrived is handled, `checked` or not.
fn commit_after(member: &mut Node, view: u64, checked: bool) -> bool {
    commit(member, view);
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

/// In a new directory the member signs nothing with the floor alone, over any number of
/// starts, with the floor in the command and without. A commit above it ends the wait.
#[test]
fn a_given_floor_waits_for_a_commit_above_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(dir.path());
    for floor in [Some(FLOOR), Some(FLOOR), None] {
        let mut member = plain(dir.path(), floor).unwrap();
        assert!(member.orch.engine.is_abstaining());
        assert_eq!(member.orch.engine.given_floor(), Some(FLOOR));
        assert!(!commit_after(&mut member, FLOOR, true), "not above it");
        assert!(dir.path().join("consensus_state.json").exists());
        assert!(!p::vote_floor_request_path(&path).exists());
    }
    for lower in [0, 1, FLOOR - 1] {
        assert!(plain(dir.path(), Some(lower)).is_err(), "{lower}");
    }
    assert_eq!(load_wait(&path).unwrap().unwrap().given, FLOOR);
    // The flag changes nothing beside a floor that was given.
    let allowed = started_by(dir.path(), None, true).unwrap();
    assert!(allowed.orch.engine.may_collect_floor());
    assert!(!allowed.orch.view_report_collecting());
    drop(allowed);
    // A higher one goes to the disk first and counts.
    let mut member = plain(dir.path(), Some(30)).unwrap();
    assert_eq!(load_wait(&path).unwrap().unwrap().given, 30);
    assert!(!commit_after(&mut member, 30, true));
    assert!(commit_after(&mut member, 31, true));
    assert!(member.orch.engine.vote_floor() >= 30);
    assert!(load_signer_state(&path).unwrap().unwrap().floor >= 30);
    drop(member);
    assert!(!plain(dir.path(), None).unwrap().orch.engine.is_abstaining());
}

/// A directory that was used takes no floor, whatever is left of it, and nothing is
/// written. A record with a signature, or the marker of a new key, goes on as before.
#[test]
fn a_used_directory_takes_no_floor() {
    let files = |dir: &std::path::Path| {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), std::fs::read(path).unwrap()))
            .collect();
        names.sort();
        names
    };
    for (name, bytes) in [
        ("vote_log.bin", vec![]),
        ("vote_log.bin", vec![0; 32]),
        ("vote_log.tmp", vec![1]),
        ("blocks.journal", vec![]),
        ("view_entry.bin.aside", vec![]),
        ("timeout_count.bin", vec![]),
        ("equivocations.jsonl", vec![]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), bytes).unwrap();
        let before = files(dir.path());
        let refused = plain(dir.path(), Some(FLOOR)).err().expect(name);
        assert!(
            refused.contains("No floor is accepted"),
            "{name}: {refused}"
        );
        assert_eq!(files(dir.path()), before, "{name}");
    }
    // Lost and waiting, without a floor collected.
    let dir = tempfile::tempdir().unwrap();
    drop(plain(dir.path(), None).unwrap());
    let refused = plain(dir.path(), Some(1_000)).err().unwrap();
    assert!(refused.contains("holds no floor collected"), "{refused}");
    // What an import leaves is no use of the directory.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("cp1-anchor.json"), b"{}").unwrap();
    std::fs::write(dir.path().join("native_headers.bin"), b"").unwrap();
    assert!(
        plain(dir.path(), Some(FLOOR))
            .unwrap()
            .orch
            .engine
            .is_abstaining()
    );
    // A record that says what the key signed.
    let dir = tempfile::tempdir().unwrap();
    drop(started_with(dir.path(), Some(0)).unwrap());
    let member = plain(dir.path(), Some(FLOOR)).unwrap();
    assert!(!member.orch.engine.is_abstaining());
    assert_eq!(member.orch.engine.vote_floor(), FLOOR);
}

/// Without the flag nobody is asked and nothing is taken from reports, for every form of a
/// lost record. A floor collected before is the least one that the operator may give.
#[tokio::test]
async fn a_floor_from_reports_needs_the_flag_of_this_start() {
    for lost in [None, Some(vec![]), Some(vec![0; 32])] {
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(dir.path());
        if let Some(bytes) = lost {
            std::fs::write(&path, bytes).unwrap();
        }
        for _ in 0..2 {
            let mut member = plain(dir.path(), None).unwrap();
            assert!(!member.orch.view_report_collecting());
            assert!(member.orch.engine.adopt_view_report_floor(24).is_err());
            assert!(!commit_after(&mut member, 60, true));
            assert!(!load_wait(&path).unwrap().unwrap().collected);
        }
        let mut member = started_with(dir.path(), None).unwrap();
        assert!(member.orch.view_report_collecting());
        collect_from(&mut member, &mut three_reporters(70)).await;
        let floor = collected(&member).unwrap();
        assert!(floor > 70);
        drop(member);
        // The flag of that start is not kept.
        let mut member = plain(dir.path(), None).unwrap();
        assert!(!member.orch.view_report_collecting());
        assert!(!commit_after(&mut member, floor + 1, true));
        drop(member);
        let least = load_wait(&path).unwrap().unwrap().least;
        assert!(least >= floor);
        assert!(plain(dir.path(), Some(least - 1)).is_err());
        let mut member = plain(dir.path(), Some(least)).unwrap();
        assert!(!commit_after(&mut member, least, true));
        assert!(commit_after(&mut member, least + 1, true));
    }
}

/// A lost message says nothing against a given floor. One that may be the own key's does
/// beside an own message above the floor: then only a floor collected since ends the wait,
/// whatever the operator gives.
#[tokio::test]
async fn a_lost_message_bars_a_given_floor_only_beside_an_own_message() {
    let dir = tempfile::tempdir().unwrap();
    let mut member = plain(dir.path(), Some(FLOOR)).unwrap();
    assert!(commit_after(&mut member, FLOOR + 1, false));

    {
        let dir = tempfile::tempdir().unwrap();
        let mut member = plain(dir.path(), Some(FLOOR)).unwrap();
        member.orch.engine.note_own_signed_view(40);
        assert!(!commit_after(&mut member, 40, true), "not above it");
        // One was lost that may be the own key's.
        commit(&mut member, 41);
        let asked = ticket(&mut member).unwrap();
        for data in [false, true] {
            let orch = &mut member.orch;
            orch.note_arrivals_handed_up(asked, data, false, false);
        }
        member.orch.drive_abstention_end();
        assert!(member.orch.engine.is_abstaining());
        assert!(!commit_after(&mut member, 45, true), "for good");
        for floor in [None, Some(50)] {
            drop(member);
            member = plain(dir.path(), floor).unwrap();
            assert!(!commit_after(&mut member, 60, true), "{floor:?}");
        }
        drop(member);
        let mut member = started_with(dir.path(), None).unwrap();
        collect_from(&mut member, &mut three_reporters(5)).await;
        assert!(commit_after(&mut member, 90, true), "collected since");
    }
}

/// An own message of any kind above a given floor asks for a commit above it, also after a
/// restart. Below the floor it asks for nothing.
#[test]
fn an_own_message_above_a_given_floor_shows_that_it_was_too_low() {
    {
        for restart in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut member = plain(dir.path(), Some(FLOOR)).unwrap();
            member.orch.engine.note_own_signed_view(10);
            member.orch.engine.note_own_signed_view(40);
            if restart {
                drop(member);
                member = plain(dir.path(), None).unwrap();
            }
            assert!(!commit_after(&mut member, 30, true), "{restart}");
            assert!(!commit_after(&mut member, 40, true), "{restart}");
            assert!(commit_after(&mut member, 41, true), "{restart}");
        }
    }
}

/// Nobody could check whether this key signed a message that came in: the given floor ends
/// nothing in this process. A restart begins anew.
#[test]
fn an_own_signature_that_nobody_could_check_holds_the_given_floor_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut member = plain(dir.path(), Some(FLOOR)).unwrap();
    commit(&mut member, FLOOR + 1);
    let asked = ticket(&mut member).unwrap();
    for data in [false, true] {
        member
            .orch
            .note_arrivals_handed_up(asked, data, false, false);
    }
    member.orch.drive_abstention_end();
    assert!(member.orch.engine.is_abstaining());
    assert!(
        !commit_after(&mut member, FLOOR + 9, true),
        "not in this process"
    );
    drop(member);
    let mut member = plain(dir.path(), None).unwrap();
    assert!(commit_after(&mut member, FLOOR + 10, true));
}

/// The floor is held against what is stored once, before the member follows anything.
#[test]
fn a_given_floor_lies_above_what_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(dir.path());
    let given = |floor| {
        crate::given_floor::given_floor_of_a_start(
            &path,
            classify_journal(&path).unwrap(),
            Some(floor),
            None,
        )
        .unwrap()
        .record(&path)
        .unwrap();
    };
    given(FLOOR);
    assert!(prove_given_floor(&path, || Err("no header".to_owned())).is_err());
    for _ in 0..2 {
        let error = prove_given_floor(&path, || Ok(FLOOR)).unwrap_err();
        assert!(
            error.to_string().contains("least accepted floor is 23"),
            "{error}"
        );
    }
    given(FLOOR + 1);
    prove_given_floor(&path, || Ok(FLOOR)).unwrap();
    prove_given_floor(&path, || panic!("once")).unwrap();
}

/// The process stops at every write of the first start and of the end, and is killed while
/// it waits. A plain start then waits with the floor, or finds the end whole.
#[tokio::test]
async fn a_given_floor_outlives_every_stop() {
    if let Some(dir) = std::env::var_os(DIR) {
        let dir = std::path::Path::new(&dir);
        let mut member = plain(dir, Some(FLOOR)).unwrap();
        if std::env::var_os(STAY).is_some() {
            std::fs::write(dir.join("waits"), b"").unwrap();
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        assert!(commit_after(&mut member, FLOOR + 1, true));
        return;
    }
    let child = |dir: &std::path::Path| {
        let name = format!(
            "{}::a_given_floor_outlives_every_stop",
            module_path!().split_once("::").unwrap().1
        );
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([name.as_str(), "--exact"])
            .env(DIR, dir)
            .env_remove(STAY)
            .env_remove("N42_QUALIFICATION_ABORT_AT")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        child
    };
    for (point, waits) in [
        ("vote_log_replaced", Some(true)),
        ("given_floor_persisted", Some(true)),
        ("signer_state_written", Some(true)),
        ("signer_state_persisted", Some(true)),
        ("vote_floor_persisted", Some(false)),
        // Nothing was written: the directory is as new as before.
        ("vote_log_replacement_written", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut stopped = child(dir.path());
        let status = stopped
            .env("N42_QUALIFICATION_ABORT_AT", point)
            .status()
            .unwrap();
        assert!(!status.success(), "{point}");
        let Some(waits) = waits else {
            assert!(!log_of(dir.path()).exists(), "{point}");
            continue;
        };
        let mut member = plain(dir.path(), None).unwrap();
        assert_eq!(member.orch.engine.is_abstaining(), waits, "{point}");
        if waits {
            assert_eq!(member.orch.engine.given_floor(), Some(FLOOR), "{point}");
            assert!(!commit_after(&mut member, FLOOR, true), "{point}");
            assert!(commit_after(&mut member, FLOOR + 5, true), "{point}");
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut process = child(dir.path()).env(STAY, "1").spawn().unwrap();
    let mut waits = false;
    for _ in 0..600 {
        waits = dir.path().join("waits").exists();
        if waits {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    process.kill().unwrap();
    process.wait().unwrap();
    assert!(waits);
    let mut member = plain(dir.path(), None).unwrap();
    assert!(!commit_after(&mut member, FLOOR, true));
    assert!(commit_after(&mut member, FLOOR + 1, true));
}

/// No later floor lies below what the record says, also when one was given before.
#[test]
fn a_higher_given_floor_below_the_least_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    given_floor_of_a_start(&path, JournalState::Missing, Some(20), None)
        .unwrap()
        .record(&path)
        .unwrap();
    let wait = crate::wait_record::WaitRecord {
        least: 30,
        ..load_wait(&path).unwrap().unwrap()
    };
    std::fs::write(&path, wait.encode()).unwrap();
    let start =
        |floor| given_floor_of_a_start(&path, classify_journal(&path).unwrap(), floor, None);
    let refused = start(Some(25)).unwrap_err().to_string();
    assert!(
        refused.contains("least floor of this member is 30"),
        "{refused}"
    );
    for floor in [Some(20), Some(30), None] {
        assert!(start(floor).unwrap().waits);
    }
}
