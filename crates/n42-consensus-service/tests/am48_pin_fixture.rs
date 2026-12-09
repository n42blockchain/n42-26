//! AM48 step 3 acceptance item (1): consensus directories written by the
//! cutover pin 675a9448, byte-exact, loaded through this tree's restore code.
//!
//! The fixtures were captured by the step-3 mini-cell
//! (`/data/n42-build/matrix-n42-26/am48s3cell/cell.sh`, a fresh 4-member
//! Profile-1 test genesis with keys generated for the cell and deleted with
//! it). Each case directory holds only the consensus state files the pin
//! writes (no key or seed material of any kind) and a `SHA256SUMS`.
//!
//! Cases:
//! - `term`: member stopped with SIGTERM;
//! - `kill`: member stopped with SIGKILL;
//! - `r2`:   member SIGKILLed right after its CommitVote(v) was durable and
//!   before Decide(v) was processed (lcvv = v, durable lock = QC(v), last
//!   committed QC below v).
//!
//! What main restores today is asserted as is. The restart view is the one
//! AM48 step 3 (1.5b) changes: those assertions carry `TODO(AM48 step 3)` and
//! the 1.5b value next to them; the step-3 author flips them.

use n42_consensus_service::persistence::{
    JournalState, classify_journal, load_consensus_state, load_durable_lock, load_timeout_count,
    load_vote_log,
};
use n42_consensus_service::view_entry::load_view_entry;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn case_dir(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/am48/pin-675a9448")
        .join(case)
}

/// Copies the case into a scratch directory (loading must not depend on, or
/// change, the checked-in bytes) after checking every file against SHA256SUMS.
fn checked_copy(case: &str) -> tempfile::TempDir {
    let src = case_dir(case);
    let sums = std::fs::read_to_string(src.join("SHA256SUMS")).expect("SHA256SUMS");
    let tmp = tempfile::tempdir().unwrap();
    let mut listed = 0;
    for line in sums.lines().filter(|l| !l.trim().is_empty()) {
        let (hash, name) = line.split_once("  ").expect("sha256sum format");
        let bytes = std::fs::read(src.join(name)).unwrap_or_else(|e| panic!("{case}/{name}: {e}"));
        let got = hex::encode(Sha256::digest(&bytes));
        assert_eq!(got, hash, "{case}/{name} differs from SHA256SUMS");
        std::fs::write(tmp.path().join(name), &bytes).unwrap();
        listed += 1;
    }
    let on_disk = std::fs::read_dir(&src).unwrap().count() - 1; // minus SHA256SUMS
    assert_eq!(
        listed, on_disk,
        "{case}: every file is listed in SHA256SUMS"
    );
    tmp
}

/// What one fixture restores through this tree's load paths.
#[derive(Debug)]
struct Restored {
    snapshot_view: u64,
    lvv: u64,
    lcvv: u64,
    tv: u64,
    lock_view: Option<u64>,
    committed_view: u64,
    entry_view: Option<u64>,
}

fn restore(case: &str) -> Restored {
    let tmp = checked_copy(case);
    let dir = tmp.path();
    let vote_log = dir.join("vote_log.bin");
    let snapshot = load_consensus_state(&dir.join("consensus_state.json"))
        .expect("snapshot loads")
        .expect("snapshot present");
    let record = match classify_journal(&vote_log).expect("journal classifies") {
        JournalState::Present(record) => record,
        JournalState::Missing => panic!("{case}: the pin's journal reads as missing"),
    };
    assert_eq!(record, load_vote_log(&vote_log).unwrap());
    let lock = load_durable_lock(&vote_log).expect("durable lock loads");
    let entry = load_view_entry(&vote_log);
    assert!(
        entry.read_error.is_none(),
        "{case}: entry journal {:?}",
        entry.read_error
    );
    let _ = load_timeout_count(&vote_log);
    Restored {
        snapshot_view: snapshot.current_view,
        lvv: record.last_voted_view,
        lcvv: record.last_commit_voted_view,
        tv: record.last_timeout_view,
        lock_view: lock.as_ref().map(|qc| qc.view),
        committed_view: snapshot.last_committed_qc.view,
        entry_view: entry.best.as_ref().map(|(_, view, _)| *view),
    }
}

/// The restart view main computes today (`restart_entry_view` in
/// bin/n42-node/src/main.rs): the snapshot view, nothing else.
fn main_restart_view(r: &Restored) -> u64 {
    r.snapshot_view
}

/// AM48 FINAL 1.5b: max(persisted V, L.view + 1 if L.view > V,
/// C.view + 1 if C.view > V, the highest journalled entry view, lvv, lcvv, tv).
fn am48_restart_view(r: &Restored) -> u64 {
    let v = r.snapshot_view;
    let mut out = v.max(r.lvv).max(r.lcvv).max(r.tv);
    if let Some(l) = r.lock_view.filter(|l| *l > v) {
        out = out.max(l + 1);
    }
    if r.committed_view > v {
        out = out.max(r.committed_view + 1);
    }
    if let Some(e) = r.entry_view {
        out = out.max(e);
    }
    out
}

include!("../testdata/am48/pin-675a9448/expected.rs");

#[test]
fn pin_fixtures_load_through_this_tree() {
    for (case, want) in EXPECTED {
        let r = restore(case);
        assert_eq!(r.snapshot_view, want.snapshot_view, "{case}: snapshot view");
        assert_eq!((r.lvv, r.lcvv, r.tv), want.watermarks, "{case}: watermarks");
        assert_eq!(r.lock_view, want.lock_view, "{case}: durable lock view");
        assert_eq!(
            r.committed_view, want.committed_view,
            "{case}: committed QC view"
        );
        assert_eq!(
            r.entry_view, want.entry_view,
            "{case}: journalled entry view"
        );
        // TODO(AM48 step 3): main restarts at the snapshot view. Step 3 replaces
        // `main_restart_view` with 1.5b; then assert
        // `restart_view == want.am48_restart_view` here instead.
        assert_eq!(
            main_restart_view(&r),
            want.main_restart_view,
            "{case}: main restart view"
        );
        assert_eq!(
            am48_restart_view(&r),
            want.am48_restart_view,
            "{case}: 1.5b restart view"
        );
    }
}

#[test]
fn r2_fixture_is_after_the_commit_vote_and_before_the_decide() {
    let r = restore("r2");
    assert_eq!(
        r.lock_view,
        Some(r.lcvv),
        "the CommitVote's QC is the durable lock"
    );
    assert!(r.committed_view < r.lcvv, "Decide(lcvv) was not processed");
    // TODO(AM48 step 3): 1.5b must restart at or above lcvv so no R1 or R2 is
    // signed at or below the pin's watermarks; main restarts at the snapshot view.
    assert!(am48_restart_view(&r) >= r.lcvv.max(r.lvv).max(r.tv));
}
