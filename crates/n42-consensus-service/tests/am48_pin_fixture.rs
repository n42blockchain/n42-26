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
//! - `ahead`: member SIGKILLed as soon as a vote-log watermark was above its
//!   snapshot view (the case 1.5b changes: the pin restarts at the snapshot
//!   view, 1.5b at the watermark).
//!
//! The restart view is taken through the node's restore sequence (the engine
//! restored as `bin/n42-node` restores it, then AM48 1.5b
//! `restore_restart_view`), next to the abstract 1.5b formula and the pin's
//! rule (the snapshot view).

use n42_consensus::{ConsensusEngine, EntryCertificate, EpochManager, RestartView, ValidatorSet};
use n42_consensus_service::persistence::{
    FileVoteLog, JournalState, classify_journal, higher_lock, load_consensus_state,
    load_durable_lock, load_timeout_count, load_vote_log,
};
use n42_consensus_service::view_entry::{load_view_entry, restore_view_entry};
use n42_primitives::BlsSecretKey;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

/// The cell genesis' `epochLength` (all four cases).
const CELL_EPOCH_LENGTH: u64 = 21;

/// What one fixture restores through this tree's load paths.
#[derive(Debug)]
struct Restored {
    snapshot_view: u64,
    lvv: u64,
    lcvv: u64,
    tv: u64,
    lock_view: Option<u64>,
    committed_view: u64,
    /// The journalled entry record: its certificate's kind and view.
    entry_record: Option<(&'static str, u64)>,
    /// The view the record enters (the engine's `durable_entry_enter`, what
    /// 1.5b reads).
    entry_view: Option<u64>,
    /// The restart view through the node's restore sequence and 1.5b.
    restart: RestartView,
}

/// Restores the engine the way `bin/n42-node` does (snapshot view, the max
/// of the snapshot's and the vote log's watermarks, the higher lock, the E7a
/// timeout floor, the timeout count, the entry record), then runs AM48 1.5b.
/// The engine holds the fixture's validator set (from the snapshot), a key
/// made up for the test (nothing is signed) and, when given, the H2-v4
/// signing identity the node sets before 1.5b (the re-verification of a lock
/// above the view uses it).
fn restore_engine(
    dir: &Path,
    identity: Option<n42_primitives::consensus::H2V4ChainIdentity>,
) -> Result<(RestartView, u64), n42_consensus::N42ConsensusError> {
    let vote_log_path = dir.join("vote_log.bin");
    let snapshot = load_consensus_state(&dir.join("consensus_state.json"))
        .unwrap()
        .unwrap();
    let journal = classify_journal(&vote_log_path).unwrap();
    let record = load_vote_log(&vote_log_path).unwrap();
    let durable_lock = load_durable_lock(&vote_log_path).unwrap();
    let (_, infos, f) = snapshot
        .current_epoch_validators
        .clone()
        .expect("the pin writes its validator set");
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let vote_log = FileVoteLog::open(vote_log_path.clone()).unwrap();
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        0,
        BlsSecretKey::key_gen(&[0x5a; 32]).unwrap(),
        {
            // As `build_epoch_manager_for` builds it for the cell genesis
            // (epoch_length 21, Profile 1: fixed membership): the epoch of
            // the snapshot view.
            let mut epochs = EpochManager::from_epoch(
                ValidatorSet::new(&infos, f),
                CELL_EPOCH_LENGTH,
                snapshot.current_view.saturating_sub(1) / CELL_EPOCH_LENGTH,
            );
            epochs.set_fixed_membership(true);
            epochs
        },
        8_000,
        32_000,
        tx,
        snapshot.current_view,
        higher_lock(snapshot.locked_qc.clone(), durable_lock),
        snapshot.last_committed_qc.clone(),
        snapshot.consecutive_timeouts,
        snapshot.last_voted_view.max(record.last_voted_view),
        snapshot
            .last_commit_voted_view
            .max(record.last_commit_voted_view),
        Arc::new(vote_log),
    );
    engine.set_proposal_floor(snapshot.current_view);
    engine.set_timeout_floor(record.last_timeout_view);
    engine.restore_timeout_count(
        Some(snapshot.timeout_count_view),
        load_timeout_count(&vote_log_path),
    );
    let _ = restore_view_entry(&mut engine, &vote_log_path, journal);
    let entry_enter = engine.durable_entry_enter();
    if let Some(identity) = identity {
        engine.enable_h2_v4_signing(identity);
    }
    let restart = engine.restore_restart_view()?;
    assert_eq!(engine.current_view(), restart.view);
    assert!(
        engine.locked_qc().view <= restart.view,
        "no lock above the view"
    );
    Ok((restart, entry_enter))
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
    let (restart, entry_enter) =
        restore_engine(dir, h2_v4_identity(case)).expect("1.5b restart view");
    assert!(
        entry.read_error.is_none(),
        "{case}: entry journal {:?}",
        entry.read_error
    );
    Restored {
        snapshot_view: snapshot.current_view,
        lvv: record.last_voted_view,
        lcvv: record.last_commit_voted_view,
        tv: record.last_timeout_view,
        lock_view: lock.as_ref().map(|qc| qc.view),
        committed_view: snapshot.last_committed_qc.view,
        entry_record: entry.certificate().map(|cert| match cert {
            EntryCertificate::Qc(qc) => ("QC", qc.view),
            EntryCertificate::Tc(tc) => ("TC", tc.view),
            EntryCertificate::Jc(jc) => ("JC", jc.enter()),
        }),
        entry_view: (entry_enter > 0).then_some(entry_enter),
        restart,
    }
}

/// The pin's restart view (`restart_entry_view` in the pin's
/// bin/n42-node/src/main.rs): the snapshot view, nothing else.
fn pin_restart_view(r: &Restored) -> u64 {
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
            r.entry_record, want.entry_record,
            "{case}: journalled entry record"
        );
        assert_eq!(
            r.entry_view, want.entry_view,
            "{case}: journalled entry view"
        );
        assert_eq!(
            pin_restart_view(&r),
            want.pin_restart_view,
            "{case}: the pin's restart view"
        );
        assert_eq!(
            am48_restart_view(&r),
            want.am48_restart_view,
            "{case}: 1.5b restart view (formula)"
        );
        assert_eq!(
            r.restart.view, want.am48_restart_view,
            "{case}: 1.5b restart view through the restore path"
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
    // 1.5b restarts at or above every watermark, so no R1 or R2 is signed at
    // or below the pin's watermarks.
    assert!(r.restart.view >= r.lcvv.max(r.lvv).max(r.tv));
}

/// Fixture 4, the case 1.5b changes: the pin's snapshot stopped at 44 while
/// it voted on to 48 and locked QC(48) (`locked_qc.bin`). The pin restarts at
/// 44: below its own lock and its watermarks, so it waits for a certificate
/// to leave a view it has already voted past. 1.5b re-verifies QC(48) under
/// the H2-v4 identity and restarts at 49, the view after its lock.
#[test]
fn ahead_fixture_pin_and_1_5b_differ_and_1_5b_is_correct() {
    let r = restore("ahead");
    assert_eq!(pin_restart_view(&r), 44);
    assert_eq!(r.restart.view, 49);
    assert_eq!(
        r.restart.source,
        n42_consensus::RestartViewSource::Certificate
    );
    // The pin's restart view is wrong by the FINAL text: below the lock
    // (1.5b's invariant is lock.view <= restart view) and below lvv, lcvv
    // and the journalled entry (QC(47), entering 48).
    let lock = r.lock_view.unwrap();
    assert!(pin_restart_view(&r) < lock);
    assert!(pin_restart_view(&r) < r.lvv.max(r.lcvv).max(r.tv));
    assert_eq!(r.entry_record, Some(("QC", 47)));
    assert!(pin_restart_view(&r) < r.entry_view.unwrap());
    // 1.5b: at or above every term, the lock below the view.
    assert!(r.restart.view > lock);
    assert!(r.restart.view >= r.lvv.max(r.lcvv).max(r.tv).max(r.entry_view.unwrap()));
}

/// The corruption tripwire on pin data: QC(48) above the persisted view does
/// not verify under H2-v4 of another genesis, a complete check (H2-v4's
/// commit domain is the zero hash), so the start is refused (AM50 item 6).
/// Under the native domain the failure cannot be told from a commit QC over
/// validator changes (AM50 item 1, case 2): the node enters 49 = L.view + 1
/// and keeps QC(48) as its lock, marked unverified at restore (items 2-3).
#[test]
fn ahead_fixture_refuses_under_another_genesis_and_keeps_l_unverified_on_native() {
    let tmp = checked_copy("ahead");
    let other = n42_primitives::consensus::H2V4ChainIdentity {
        chain_id: 4386,
        genesis_hash: Default::default(),
    };
    assert!(
        restore_engine(tmp.path(), Some(other)).is_err(),
        "another genesis"
    );
    let tmp = checked_copy("ahead");
    let (native, _) = restore_engine(tmp.path(), None).expect("native starts");
    assert_eq!(native.view, 49);
    assert_eq!(
        native.source,
        n42_consensus::RestartViewSource::UnverifiedLock
    );
    assert_eq!(native.unverified_lock, Some(48));
}
