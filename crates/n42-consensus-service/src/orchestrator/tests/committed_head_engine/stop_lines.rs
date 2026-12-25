//! Each line that people look for after a stop is printed where the stop happens.

use super::restored_lock::ErrorLines;
use super::*;
use crate::committed_head_resolver::{
    DIVERGENCE_FLAG_FILE, FORK_EVIDENCE_FILE, load_divergence_flag,
};
use crate::halt::{HALT_FILE, Halt, HaltEvidence, HaltReason};
use crate::stop_lines::*;

fn reasons() -> [HaltReason; 5] {
    let carried = HaltReason::CarriedFields {
        block: B256::repeat_byte(1),
        parent: B256::repeat_byte(2),
        field: "stateRoot".to_owned(),
        carried: serde_json::Value::Null,
        own: serde_json::Value::Null,
    };
    let conflict = HaltReason::ConflictingCommit {
        number: 7,
        committed: B256::repeat_byte(1),
        conflicting: B256::repeat_byte(2),
    };
    let unexecutable = HaltReason::Unexecutable {
        block: B256::repeat_byte(1),
        error: "gas".to_owned(),
    };
    let second = HaltReason::SecondSigner {
        view: 9,
        count: 2,
        written: true,
    };
    let double = HaltReason::OwnDoubleSignature {
        view: 9,
        signed: "vote".to_owned(),
        own: B256::repeat_byte(1),
        heard: B256::repeat_byte(2),
        heard_message: String::new(),
        heard_signature: String::new(),
    };
    [carried, conflict, unexecutable, second, double]
}

/// What the lines of a halt must say: which halt it is, and whom to ask. None tells
/// anybody to take the evidence away.
fn tells(lines: &ErrorLines, line: &str, reason: &HaltReason) {
    assert_eq!(
        lines.with(&format!("{line}{}. ", reason.text())),
        1,
        "{line}"
    );
    assert_eq!(
        lines.with("Leave the evidence file where it is"),
        1,
        "{line}"
    );
    let which = match reason {
        HaltReason::CarriedFields { .. } => "this node's own execution differs",
        HaltReason::ConflictingCommit { .. } => "conflicts with this node's committed chain",
        HaltReason::Unexecutable { .. } => "own execution refuses a committed block",
        HaltReason::SecondSigner { .. } => "not for the first time",
        HaltReason::OwnDoubleSignature { .. } => "two blocks in one view",
        HaltReason::Unreadable { .. } => "cannot be read",
    };
    assert_eq!(lines.with(which), 1, "{line}");
    for word in ["move", "remove", "resume"] {
        assert_eq!(lines.with(word), 0, "{line}: {word}");
    }
}

#[tokio::test]
async fn a_halt_is_told_when_it_happens_each_minute_and_at_a_start() {
    for reason in reasons() {
        let dir = tempfile::tempdir().unwrap();
        let halt = Arc::new(Halt::open(dir.path()).unwrap());
        {
            let (lines, _listens) = ErrorLines::listen();
            halt.trip(HaltEvidence {
                reason: reason.clone(),
                view: 9,
                commit_qc: None,
                at_unix_ms: 1,
            });
            tells(&lines, HALTED, &reason);
        }
        {
            let (orch, _lanes) = super::restored_lock::start(dir.path(), 1, &Store::default());
            let mut orch = orch.with_halt(halt);
            // The loop ends when a channel closes.
            let (_open, events) = mpsc::channel(1);
            orch.net_event_rx = events;
            let (lines, _listens) = ErrorLines::listen();
            let first = std::time::Duration::from_millis(100);
            let halted = tokio::time::timeout(first, orch.idle_halted()).await;
            assert!(halted.is_err(), "the loop ended");
            tells(&lines, HALTED, &reason);
        }
        let (lines, _listens) = ErrorLines::listen();
        Halt::open(dir.path()).unwrap().log_start();
        tells(&lines, STARTING_HALTED, &reason);
    }
}

/// Evidence that cannot be read halts, and is not told as one halt or the other.
#[test]
fn unreadable_halt_evidence_is_told_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let (lines, _listens) = ErrorLines::listen();
    Halt::open(dir.path()).unwrap().log_start();
    assert_eq!(lines.with(STARTING_HALTED), 0, "not halted");
    std::fs::write(dir.path().join(HALT_FILE), b"{not json").unwrap();
    let halt = Halt::open(dir.path()).unwrap();
    halt.log_start();
    let reason = halt.evidence().unwrap().reason;
    assert!(matches!(reason, HaltReason::Unreadable { .. }));
    tells(&lines, STARTING_HALTED, &reason);
    let (orch, _lanes) = super::restored_lock::start(dir.path(), 1, &Store::default());
    assert!(orch.with_halt(Arc::new(halt)).safety_halted());
}

#[test]
fn a_halt_that_is_not_on_disk_is_told_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let halt = Halt::open(dir.path()).unwrap();
    std::fs::create_dir(dir.path().join(format!("{HALT_FILE}.tmp"))).unwrap();
    let [reason, ..] = reasons();
    let evidence = HaltEvidence {
        reason,
        view: 9,
        commit_qc: None,
        at_unix_ms: 1,
    };
    let ((), told) = ErrorLines::count(HALT_UNWRITTEN, || halt.trip(evidence));
    assert_eq!(told, 1);
    let (written, told) = ErrorLines::count(HALT_STILL_UNWRITTEN, || halt.ensure_written());
    assert_eq!((written, told), (false, 1));
}

#[test]
fn a_fork_whose_files_cannot_be_written_is_told_as_such() {
    use std::os::unix::fs::PermissionsExt;
    let (store, main, fork44) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (mut orch, _lanes) = super::restored_lock::start(dir.path(), 59, &store);
    orch.engine.on_timeout().unwrap();
    commit(&mut orch.engine, 60, main[45]);
    let blocker = dir.path().join(format!("{FORK_EVIDENCE_FILE}.tmp"));
    std::fs::create_dir(&blocker).unwrap();
    let ((), told) = ErrorLines::count(FORK_UNWRITTEN, || {
        commit(&mut orch.engine, 61, fork44);
    });
    assert_eq!(told, 1);
    drop(orch);

    // The flag is there and the evidence is not; the start can write nothing.
    std::fs::remove_dir(&blocker).unwrap();
    let _ = std::fs::remove_file(dir.path().join(FORK_EVIDENCE_FILE));
    let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
    let mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(dir.path(), mode).unwrap();
    };
    mode(0o555);
    let (lines, _listens) = ErrorLines::listen();
    let found = load_divergence_flag(&flag);
    mode(0o755);
    assert!(found.unwrap().is_some());
    assert_eq!(lines.with(FORK_EVIDENCE_UNWRITTEN), 1);
    assert_eq!(lines.with(FOUND_FORK), 1);
}
