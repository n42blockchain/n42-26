//! AM50 1b (FINAL sha256
//! c905a263d95851a17bdfc1ad890b830474d6b70745aa08a2aaa4cb01900d625f) and 1c
//! (FINAL sha256
//! d97cc5d8fd9418bae8b75da33b19efe28d23f0428a46719044595c39440ee309) on
//! n42-26, with n42-52's ruling on the `locked_qc.bin` extension (conditions
//! 1-5), through the real files: `FileVoteLog`, `load_durable_lock_record`,
//! the view-entry journal and the engine's restore.
//!
//! - Condition 1: Profile 1 (H2-v4) writes the pin's layout byte for byte;
//!   a Profile-1 engine reading an extension ignores its fields, but the
//!   start guard sees the mark.
//! - Condition 2: the pin's decoder reads an extended file (checksum, QC,
//!   trailing bytes ignored).
//! - Condition 3: the mark is durable before the entry of L.view + 1; a
//!   crash between them; a failed mark write refuses the start.
//! - Condition 4: the mark is cleared only after a verified re-check, and
//!   durably before the lock is held.
//! - Condition 5: an unknown extension version: unverified, no hash, never
//!   FAIL.
//! - D1: case 2 verified (or FAILED) from the hash persisted with L, with no
//!   hand-written cache.
//! - D2 / LOW-D: the mark and the carried flag survive a second restart.

use alloy_primitives::{Address, B256};
use n42_chainspec::ValidatorInfo;
use n42_consensus::protocol::quorum::{ConsensusSigningProfile, VoteCollector};
use n42_consensus::{
    ConsensusEngine, ConsensusEvent, DurableLockExt, EpochManager, RestartView, RestartViewSource,
    RestoredLockExt, ValidatorSet, VoteLogWriter,
};
use n42_consensus_service::persistence::{
    FileVoteLog, classify_journal, encode_durable_lock, load_durable_lock, load_durable_lock_record,
};
use n42_consensus_service::view_entry::restore_view_entry;
use n42_primitives::BlsSecretKey;
use n42_primitives::consensus::{
    ConsensusMessage, Decide, H2V4ChainIdentity, PrepareQC, QuorumCertificate,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[path = "support/pin_675a9448_durable_lock.rs"]
mod pin_durable_lock;

const CHANGES: B256 = B256::repeat_byte(7);

fn keys(seed: u8) -> Vec<BlsSecretKey> {
    keys_n(seed, 4)
}

fn keys_n(seed: u8, n: u8) -> Vec<BlsSecretKey> {
    (0..n)
        .map(|i| BlsSecretKey::key_gen(&[seed + i; 32]).unwrap())
        .collect()
}

fn infos(sks: &[BlsSecretKey]) -> Vec<ValidatorInfo> {
    sks.iter()
        .enumerate()
        .map(|(i, sk)| ValidatorInfo {
            address: Address::with_last_byte(i as u8),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        })
        .collect()
}

fn set(sks: &[BlsSecretKey]) -> ValidatorSet {
    ValidatorSet::new(&infos(sks), 1)
}

fn hash(view: u64) -> B256 {
    B256::with_last_byte(view as u8)
}

fn h2_v4() -> ConsensusSigningProfile {
    ConsensusSigningProfile::H2V4(H2V4ChainIdentity {
        chain_id: 4386,
        genesis_hash: B256::repeat_byte(0x42),
    })
}

fn qc_over(
    view: u64,
    sks: &[BlsSecretKey],
    profile: ConsensusSigningProfile,
    message: &[u8],
) -> QuorumCertificate {
    let mut collector = VoteCollector::new(view, hash(view), sks.len() as u32);
    for i in 0..3u32 {
        collector
            .add_vote(i, profile.sign(&sks[i as usize], message))
            .unwrap();
    }
    collector
        .build_qc_with_profile_message(&set(sks), message, profile)
        .unwrap()
}

fn prepare_qc(
    view: u64,
    sks: &[BlsSecretKey],
    profile: ConsensusSigningProfile,
) -> QuorumCertificate {
    qc_over(view, sks, profile, &profile.vote_message(view, hash(view)))
}

fn commit_qc(
    view: u64,
    sks: &[BlsSecretKey],
    profile: ConsensusSigningProfile,
    changes: B256,
) -> QuorumCertificate {
    qc_over(
        view,
        sks,
        profile,
        &profile.commit_message(view, hash(view), changes),
    )
}

/// The pin 675a9448's `load_durable_lock`, frozen verbatim (identical at
/// main d29f7f70; its text is hash-checked in `view_entry_journal.rs`): the
/// decoder a rollback runs. It was also run from the pin's and main's own
/// trees on the checked-in extended file (devlog-280).
fn pin_675a9448_load_durable_lock(path: &Path) -> std::io::Result<Option<QuorumCertificate>> {
    pin_durable_lock::load_durable_lock(&path.with_file_name("vote_log.bin"))
}

fn testdata(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(rel)
}

/// The extended record checked in for the pin-tree run: the `ahead`
/// fixture's QC with an extension (changes hash, marked, carried).
fn checked_in_ext() -> (QuorumCertificate, DurableLockExt) {
    let qc = load_durable_lock(&testdata("am48/pin-675a9448/ahead/vote_log.bin"))
        .unwrap()
        .unwrap();
    (
        qc,
        DurableLockExt {
            changes_hash: Some(CHANGES),
            unverified_at_restore: true,
            epoch_carried: true,
            never_fails: false,
        },
    )
}

/// Regenerates `testdata/am50-1b/locked_qc.bin` (run once, by hand).
#[test]
#[ignore]
fn write_checked_in_extended_record() {
    let (qc, ext) = checked_in_ext();
    let dir = testdata("am50-1b");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("locked_qc.bin"),
        encode_durable_lock(&qc, Some(&ext)).unwrap(),
    )
    .unwrap();
}

/// Condition 1: for every pin-written `locked_qc.bin` (the four fixture
/// cases), the plain encoding of its QC is the pin's file byte for byte,
/// and it reads back with no extension.
#[test]
fn the_plain_record_is_the_pins_bytes() {
    for case in ["term", "kill", "r2", "ahead"] {
        let path = testdata(&format!("am48/pin-675a9448/{case}/vote_log.bin"));
        let pin_bytes = std::fs::read(path.with_file_name("locked_qc.bin")).unwrap();
        let (qc, ext) = load_durable_lock_record(&path).unwrap().unwrap();
        assert_eq!(ext, RestoredLockExt::Absent, "{case}");
        assert_eq!(encode_durable_lock(&qc, None).unwrap(), pin_bytes, "{case}");
    }
}

/// Condition 2: the pin's decoder (verbatim) on an extended record:
/// checksum accepted, the QC decoded, the extension ignored. The checked-in
/// file is the one the pin's own tree reads too.
#[test]
fn the_pin_decoder_reads_an_extended_record() {
    let (qc, ext) = checked_in_ext();
    let file = testdata("am50-1b/locked_qc.bin");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        encode_durable_lock(&qc, Some(&ext)).unwrap(),
        "the checked-in file is this encoder's output"
    );
    assert_eq!(
        pin_675a9448_load_durable_lock(&file).unwrap(),
        Some(qc.clone())
    );
    let read = load_durable_lock_record(&file.with_file_name("vote_log.bin"))
        .unwrap()
        .unwrap();
    assert_eq!(read, (qc, RestoredLockExt::Present(ext)));
}

/// Condition 5 and frame damage: an unknown extension version or a
/// damaged extension reads as Unreadable (the QC is kept); a damaged frame
/// is still an error.
#[test]
fn an_unknown_extension_version_is_unreadable() {
    let (qc, ext) = checked_in_ext();
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let lock = dir.path().join("locked_qc.bin");
    let reframe = |payload: &[u8]| {
        let mut bytes = b"N42L".to_vec();
        bytes.extend_from_slice(blake3::hash(payload).as_bytes());
        bytes.extend_from_slice(payload);
        bytes
    };
    let full = encode_durable_lock(&qc, Some(&ext)).unwrap();
    let payload = &full[36..];
    let plain_len = bincode::serialize(&qc).unwrap().len();
    // Version byte (right after "N42X") set to 2.
    let mut v2 = payload.to_vec();
    v2[plain_len + 4] = 2;
    std::fs::write(&lock, reframe(&v2)).unwrap();
    assert_eq!(
        load_durable_lock_record(&vote_log).unwrap(),
        Some((qc.clone(), RestoredLockExt::Unreadable))
    );
    assert_eq!(
        pin_675a9448_load_durable_lock(&lock).unwrap(),
        Some(qc.clone())
    );
    // Trailing bytes without the tag.
    let mut junk = payload[..plain_len].to_vec();
    junk.extend_from_slice(b"????");
    std::fs::write(&lock, reframe(&junk)).unwrap();
    assert_eq!(
        load_durable_lock_record(&vote_log).unwrap(),
        Some((qc.clone(), RestoredLockExt::Unreadable))
    );
    // A truncated extension.
    std::fs::write(&lock, reframe(&payload[..plain_len + 5])).unwrap();
    assert_eq!(
        load_durable_lock_record(&vote_log).unwrap(),
        Some((qc.clone(), RestoredLockExt::Unreadable))
    );
    // A bad checksum is a damaged frame.
    let mut bad = full.clone();
    *bad.last_mut().unwrap() ^= 1;
    std::fs::write(&lock, bad).unwrap();
    assert!(load_durable_lock_record(&vote_log).is_err());
}

/// The restored state of one node (a datadir in `dir`).
struct Start {
    snapshot_view: u64,
    lvv: u64,
    lcvv: u64,
    profile: ConsensusSigningProfile,
    epoch_length: u64,
}

/// The node's restore, as `bin/n42-node` runs it: the durable lock record,
/// the engine restored in the snapshot view with the higher lock, the entry
/// journal, the signing profile, then AM48 1.5b.
fn start(
    dir: &Path,
    s: &Start,
    snapshot_lock: QuorumCertificate,
    vote_log: FileVoteLog,
) -> (
    ConsensusEngine,
    Result<RestartView, n42_consensus::N42ConsensusError>,
) {
    let vote_log_path = dir.join("vote_log.bin");
    // The vote journal this node wrote before it stopped (a durable lock
    // with an empty journal is a partial journal, AM43).
    let journal_log = open_log(dir);
    journal_log.record_vote(s.lvv).unwrap();
    journal_log.record_commit_vote(s.lcvv).unwrap();
    drop(journal_log);
    let journal = classify_journal(&vote_log_path).unwrap();
    let record = load_durable_lock_record(&vote_log_path).unwrap();
    let durable = record.as_ref().map(|(qc, _)| qc.clone());
    let sks = keys(0x48);
    let epochs = if s.epoch_length == 0 {
        EpochManager::new(set(&sks))
    } else {
        EpochManager::from_epoch(
            set(&sks),
            s.epoch_length,
            s.snapshot_view.saturating_sub(1) / s.epoch_length,
        )
    };
    let (tx, rx) = tokio::sync::mpsc::channel(1024);
    std::mem::forget(rx);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        1,
        sks[1].clone(),
        epochs,
        60_000,
        120_000,
        tx,
        s.snapshot_view,
        n42_consensus_service::persistence::higher_lock(snapshot_lock, durable),
        QuorumCertificate::genesis(),
        0,
        s.lvv,
        s.lcvv,
        Arc::new(vote_log),
    );
    if let Some((qc, ext)) = record {
        engine.restore_durable_lock_record(qc, ext);
    }
    let _ = restore_view_entry(&mut engine, &vote_log_path, journal);
    if let ConsensusSigningProfile::H2V4(identity) = s.profile {
        engine.enable_h2_v4_signing(identity);
    }
    let restart = engine.restore_restart_view();
    (engine, restart)
}

fn open_log(dir: &Path) -> FileVoteLog {
    FileVoteLog::open(dir.join("vote_log.bin")).unwrap()
}

fn record(dir: &Path) -> (QuorumCertificate, RestoredLockExt) {
    load_durable_lock_record(&dir.join("vote_log.bin"))
        .unwrap()
        .unwrap()
}

fn ext_of(dir: &Path) -> DurableLockExt {
    match record(dir).1 {
        RestoredLockExt::Present(ext) => ext,
        other => panic!("{other:?}"),
    }
}

const NATIVE_CASE2: Start = Start {
    snapshot_view: 5,
    lvv: 8,
    lcvv: 7,
    profile: ConsensusSigningProfile::Native,
    epoch_length: 0,
};

/// D1 via 1b source (b): a native commit-domain lock over validator changes
/// written with its changes hash (as `advance_durable_lock_on_commit`
/// writes it after a verified Decide) is CHECKABLE at the next start: the
/// restart verifies it (the 1.5b repair, no mark). With a hash that does
/// not match, the check is authoritative (exact set, the record's own hash)
/// and FAILS: the start is refused. Nothing writes a cache by hand.
#[test]
fn case2_is_checkable_from_the_hash_persisted_with_l() {
    let sks = keys(0x48);
    let lock = commit_qc(8, &sks, ConsensusSigningProfile::Native, CHANGES);
    for (changes, verified) in [(Some(CHANGES), true), (Some(B256::repeat_byte(9)), false)] {
        let dir = tempfile::tempdir().unwrap();
        let log = open_log(dir.path());
        let ext = DurableLockExt {
            changes_hash: changes,
            ..DurableLockExt::default()
        };
        log.record_lock_ext(&lock, Some(&ext)).unwrap();
        let (engine, restart) = start(dir.path(), &NATIVE_CASE2, QuorumCertificate::genesis(), log);
        if verified {
            let restart = restart.unwrap();
            assert_eq!(
                (restart.view, restart.source, restart.unverified_lock),
                (9, RestartViewSource::Certificate, None)
            );
            assert!(!engine.unverified_at_restore(engine.locked_qc()));
        } else {
            assert!(restart.is_err(), "an authoritative mismatch FAILS");
        }
    }
    // Without a hash (a pre-1b record): case 2 stays uncheckable (1b-ii).
    let dir = tempfile::tempdir().unwrap();
    let log = open_log(dir.path());
    log.record_lock(&lock).unwrap();
    let (_engine, restart) = start(dir.path(), &NATIVE_CASE2, QuorumCertificate::genesis(), log);
    assert_eq!(restart.unwrap().source, RestartViewSource::UnverifiedLock);
}

/// The hash reaches the record by the live path: a native follower that
/// commits on a verified Decide writes the CommitQC as its durable lock
/// with the Decide's changes hash (and, under H2-v4, the pin's bytes).
#[test]
fn a_verified_decide_writes_its_changes_hash_with_the_lock() {
    let sks = keys(0x48);
    for profile in [ConsensusSigningProfile::Native, h2_v4()] {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(1024);
        std::mem::forget(rx);
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            1,
            sks[1].clone(),
            EpochManager::new(set(&sks)),
            60_000,
            120_000,
            tx,
            8,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            Arc::new(open_log(dir.path())),
        );
        if let ConsensusSigningProfile::H2V4(identity) = profile {
            engine.enable_h2_v4_signing(identity);
        }
        // H2-v4 signs a zero changes hash (note 1a).
        let changes = if profile == ConsensusSigningProfile::Native {
            CHANGES
        } else {
            B256::ZERO
        };
        let qc = commit_qc(8, &sks, profile, changes);
        let decide = ConsensusMessage::Decide(Decide {
            view: 8,
            block_hash: hash(8),
            commit_qc: qc.clone(),
            validator_changes_hash: changes,
        });
        let _ = engine.process_event(ConsensusEvent::Message(decide));
        assert_eq!(engine.durable_locked_qc(), &qc, "{profile:?}");
        let bytes = std::fs::read(dir.path().join("locked_qc.bin")).unwrap();
        if profile == ConsensusSigningProfile::Native {
            assert_eq!(
                record(dir.path()),
                (
                    qc,
                    RestoredLockExt::Present(DurableLockExt {
                        changes_hash: Some(CHANGES),
                        unverified_at_restore: false,
                        epoch_carried: false,
                        never_fails: false,
                    })
                )
            );
        } else {
            assert_eq!(bytes, encode_durable_lock(&qc, None).unwrap(), "pin layout");
        }
    }
}

/// Condition 1, the R2 path: an H2-v4 follower's lock written before its
/// CommitVote (`persist_before_commit_vote`) is the pin's layout byte for
/// byte; a native follower's carries the extension.
#[test]
fn the_commit_vote_lock_write_keeps_the_pin_layout_on_h2_v4() {
    let sks = keys(0x48);
    for profile in [h2_v4(), ConsensusSigningProfile::Native] {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(1024);
        std::mem::forget(rx);
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            1,
            sks[1].clone(),
            EpochManager::new(set(&sks)),
            60_000,
            120_000,
            tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            Arc::new(open_log(dir.path())),
        );
        if let ConsensusSigningProfile::H2V4(identity) = profile {
            engine.enable_h2_v4_signing(identity);
        }
        let qc = prepare_qc(1, &sks, profile);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                PrepareQC {
                    view: 1,
                    block_hash: hash(1),
                    qc: qc.clone(),
                },
            )))
            .unwrap();
        assert_eq!(engine.last_commit_voted_view(), 1, "{profile:?}");
        let bytes = std::fs::read(dir.path().join("locked_qc.bin")).unwrap();
        if profile == ConsensusSigningProfile::Native {
            assert!(
                matches!(record(dir.path()), (lock, RestoredLockExt::Present(_)) if lock == qc)
            );
        } else {
            assert_eq!(bytes, encode_durable_lock(&qc, None).unwrap(), "pin layout");
        }
    }
}

/// Condition 1, reading: an H2-v4 (Profile 1) engine ignores an extension's
/// fields (a wrong changes hash and a carried flag change nothing: the lock
/// is verified and repaired), but `restored_lock_record_marked` reports the
/// mark for the node's Profile-1 start guard.
#[test]
fn an_h2_v4_engine_ignores_the_extension_but_reports_the_mark() {
    let sks = keys(0x48);
    let lock = prepare_qc(8, &sks, h2_v4());
    for marked in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let log = open_log(dir.path());
        let ext = DurableLockExt {
            changes_hash: Some(B256::repeat_byte(9)),
            unverified_at_restore: marked,
            epoch_carried: true,
            never_fails: false,
        };
        log.record_lock_ext(&lock, Some(&ext)).unwrap();
        // Epochs on (length 30, lock in epoch 0): a carried flag applied
        // would make the lock uncheckable.
        let s = Start {
            profile: h2_v4(),
            epoch_length: 30,
            ..NATIVE_CASE2
        };
        let (engine, restart) = start(dir.path(), &s, QuorumCertificate::genesis(), log);
        let restart = restart.unwrap();
        assert_eq!(
            (restart.source, restart.unverified_lock),
            (RestartViewSource::Certificate, None)
        );
        assert_eq!(engine.restored_lock_record_marked(), marked);
        // Profile 1 writes nothing new: the record is as it was.
        assert_eq!(record(dir.path()).1, RestoredLockExt::Present(ext));
    }
    // A lock of another committee under H2-v4 FAILS (refused start); the
    // carried flag of an extension must not turn that into Uncheckable.
    let other = prepare_qc(8, &keys(0x90), h2_v4());
    let dir = tempfile::tempdir().unwrap();
    let carried = DurableLockExt {
        epoch_carried: true,
        ..DurableLockExt::default()
    };
    open_log(dir.path())
        .record_lock_ext(&other, Some(&carried))
        .unwrap();
    let s = Start {
        profile: h2_v4(),
        epoch_length: 30,
        ..NATIVE_CASE2
    };
    let (_engine, restart) = start(
        dir.path(),
        &s,
        QuorumCertificate::genesis(),
        open_log(dir.path()),
    );
    assert!(
        restart.is_err(),
        "Profile 1 ignores the carried flag: FAILED"
    );
}

/// D2 and condition 3: a case-2 lock with no hash (pre-1b) is marked at the
/// first restart, the mark written to `locked_qc.bin` before the entry of
/// L.view + 1. At a second restart (now L <= V: the snapshot and the entry
/// are at 9) the record still marks L: it is checked again and stays
/// marked, never trusted as held.
#[test]
fn a_mark_survives_a_second_restart() {
    let sks = keys(0x48);
    let lock = commit_qc(8, &sks, ConsensusSigningProfile::Native, CHANGES);
    let dir = tempfile::tempdir().unwrap();
    let log = open_log(dir.path());
    log.record_lock(&lock).unwrap();
    let (engine, restart) = start(dir.path(), &NATIVE_CASE2, QuorumCertificate::genesis(), log);
    let restart = restart.unwrap();
    assert_eq!(restart.unverified_lock, Some(8));
    assert!(ext_of(dir.path()).unverified_at_restore, "mark written");
    assert!(engine.durable_entry_enter() >= 9);
    drop(engine);

    let second = Start {
        snapshot_view: 9,
        lvv: 9,
        lcvv: 7,
        ..NATIVE_CASE2
    };
    let (engine, restart) = start(dir.path(), &second, lock.clone(), open_log(dir.path()));
    let restart = restart.unwrap();
    assert_eq!(restart.view, 9);
    assert_eq!(restart.unverified_lock, Some(8), "still marked");
    assert!(engine.unverified_at_restore(engine.locked_qc()));
    assert!(ext_of(dir.path()).unverified_at_restore);
}

/// Condition 3, the crash point: the mark is durable, then the entry write
/// fails (the start is refused; the process stops there). The next start
/// reads the marked record, takes the same path and completes.
#[test]
fn a_crash_between_the_mark_and_the_entry_restarts_cleanly() {
    let sks = keys(0x48);
    let lock = commit_qc(8, &sks, ConsensusSigningProfile::Native, CHANGES);
    let dir = tempfile::tempdir().unwrap();
    open_log(dir.path()).record_lock(&lock).unwrap();
    // The entry journal's file is a directory: its write fails.
    let entry_path =
        n42_consensus_service::view_entry::view_entry_path(&dir.path().join("vote_log.bin"));
    std::fs::create_dir_all(&entry_path).unwrap();
    let (_engine, restart) = start(
        dir.path(),
        &NATIVE_CASE2,
        QuorumCertificate::genesis(),
        open_log(dir.path()),
    );
    assert!(restart.is_err(), "the entry write failed: start refused");
    assert!(
        ext_of(dir.path()).unverified_at_restore,
        "the mark was written first"
    );
    std::fs::remove_dir(&entry_path).unwrap();

    let (engine, restart) = start(
        dir.path(),
        &NATIVE_CASE2,
        QuorumCertificate::genesis(),
        open_log(dir.path()),
    );
    let restart = restart.unwrap();
    assert_eq!(
        (restart.view, restart.source, restart.unverified_lock),
        (9, RestartViewSource::UnverifiedLock, Some(8))
    );
    assert!(engine.durable_entry_enter() >= 9);
}

/// Condition 3: a mark that cannot be written refuses the start, and
/// nothing else is written (no entry of L.view + 1).
#[test]
fn a_failed_mark_write_refuses_the_start() {
    use std::os::unix::fs::PermissionsExt;
    let sks = keys(0x48);
    let lock = commit_qc(8, &sks, ConsensusSigningProfile::Native, CHANGES);
    let dir = tempfile::tempdir().unwrap();
    open_log(dir.path()).record_lock(&lock).unwrap();
    let log = open_log(dir.path());
    // The data directory is read-only: the atomic rewrite cannot create its
    // temp file.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let (engine, restart) = start(dir.path(), &NATIVE_CASE2, QuorumCertificate::genesis(), log);
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(restart.is_err(), "refused");
    assert_eq!(engine.durable_entry_enter(), 0, "no entry written");
    assert_eq!(
        record(dir.path()),
        (lock, RestoredLockExt::Absent),
        "L kept as it was"
    );
}

/// #172 review LOW-2: a marked record whose lock is above the journals'
/// view and verifies at restart: the restart repairs to L + 1 and the
/// cleared mark is on disk (written before the entry).
#[test]
fn a_marked_lock_that_verifies_at_restart_is_cleared_durably() {
    let sks = keys(0x48);
    let lock = prepare_qc(8, &sks, ConsensusSigningProfile::Native);
    let marked = DurableLockExt {
        unverified_at_restore: true,
        ..DurableLockExt::default()
    };
    let dir = tempfile::tempdir().unwrap();
    open_log(dir.path())
        .record_lock_ext(&lock, Some(&marked))
        .unwrap();
    let (engine, restart) = start(
        dir.path(),
        &NATIVE_CASE2,
        QuorumCertificate::genesis(),
        open_log(dir.path()),
    );
    let restart = restart.unwrap();
    assert_eq!(
        (restart.view, restart.source, restart.unverified_lock),
        (9, RestartViewSource::Certificate, None)
    );
    assert!(!engine.unverified_at_restore(engine.locked_qc()));
    assert!(!ext_of(dir.path()).unverified_at_restore, "cleared durably");
}

/// Condition 4: a marked lock (case 1, the set of 31 unknown at restart)
/// verifies at the first event (epoch 1 entered by carrying the set
/// forward: a verification, not a FAIL, may use it). The cleared mark is
/// written before the lock is held; with the write refused it stays marked.
#[test]
fn the_mark_is_cleared_durably_before_the_lock_is_held() {
    use std::os::unix::fs::PermissionsExt;
    let sks = keys(0x48);
    let lock = prepare_qc(31, &sks, ConsensusSigningProfile::Native);
    let s = Start {
        snapshot_view: 30,
        lvv: 30,
        lcvv: 30,
        profile: ConsensusSigningProfile::Native,
        epoch_length: 30,
    };
    for writable in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        open_log(dir.path()).record_lock(&lock).unwrap();
        let (mut engine, restart) = start(
            dir.path(),
            &s,
            QuorumCertificate::genesis(),
            open_log(dir.path()),
        );
        assert_eq!(restart.unwrap().unverified_lock, Some(31));
        assert!(ext_of(dir.path()).unverified_at_restore);
        if !writable {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        let _ = engine.process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)));
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        if writable {
            assert_eq!(engine.unverified_lock_view(), None, "verified, cleared");
            assert!(!ext_of(dir.path()).unverified_at_restore, "cleared durably");
        } else {
            assert_eq!(engine.unverified_lock_view(), Some(31), "kept marked");
            assert!(ext_of(dir.path()).unverified_at_restore);
            assert!(engine.restore_corruption().is_none());
        }
    }
}

/// LOW-D: the carried flag written with the mark makes the lock's epoch
/// carried again at the second restart. The lock is a commit QC of another
/// committee over changes whose hash was persisted with it: under an exact
/// set and that authoritative hash it FAILS; with its epoch carried it is
/// uncheckable (still marked, no refusal). Control: the same record with
/// the flag cleared refuses the start.
#[test]
fn the_carried_flag_survives_a_restart() {
    let other = keys(0x90);
    let lock = commit_qc(31, &other, ConsensusSigningProfile::Native, CHANGES);
    let first = Start {
        snapshot_view: 30,
        lvv: 30,
        lcvv: 30,
        profile: ConsensusSigningProfile::Native,
        epoch_length: 30,
    };
    // Restart 2: the snapshot is in epoch 1 (view 32), restored as exact.
    let second = Start {
        snapshot_view: 32,
        lvv: 32,
        ..first
    };
    for keep_flag in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let with_hash = DurableLockExt {
            changes_hash: Some(CHANGES),
            ..DurableLockExt::default()
        };
        open_log(dir.path())
            .record_lock_ext(&lock, Some(&with_hash))
            .unwrap();
        // Restart 1: the set of epoch 1 (view 31) is carried forward.
        let (engine, restart) = start(
            dir.path(),
            &first,
            QuorumCertificate::genesis(),
            open_log(dir.path()),
        );
        assert_eq!(restart.unwrap().unverified_lock, Some(31));
        let written = ext_of(dir.path());
        assert!(written.epoch_carried && written.unverified_at_restore);
        assert_eq!(written.changes_hash, Some(CHANGES));
        drop(engine);
        if !keep_flag {
            let cleared = DurableLockExt {
                epoch_carried: false,
                ..written
            };
            open_log(dir.path())
                .record_lock_ext(&lock, Some(&cleared))
                .unwrap();
        }
        let (engine, restart) = start(dir.path(), &second, lock.clone(), open_log(dir.path()));
        if keep_flag {
            let restart = restart.expect("a carried set never FAILS a lock");
            assert_eq!(restart.unverified_lock, Some(31));
            assert!(engine.restore_corruption().is_none());
        } else {
            assert!(restart.is_err(), "exact set and persisted hash: FAILED");
        }
    }
}

/// Condition 5: an unknown extension version on native: L restored
/// unverified with no hash and never FAILED, even where the check fails
/// under an exact set (a lock of a five-member committee: its bitmap does
/// not fit the four-member set). Control: the same lock in a plain record
/// refuses the start.
#[test]
fn an_unreadable_extension_never_fails_the_lock() {
    let five = keys_n(0x90, 5);
    let message = ConsensusSigningProfile::Native.vote_message(8, hash(8));
    let mut collector = VoteCollector::new(8, hash(8), 5);
    for i in 0..4u32 {
        collector
            .add_vote(
                i,
                ConsensusSigningProfile::Native.sign(&five[i as usize], &message),
            )
            .unwrap();
    }
    let lock = collector
        .build_qc_with_profile_message(&set(&five), &message, ConsensusSigningProfile::Native)
        .unwrap();
    for unreadable in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        if unreadable {
            let mut bytes = encode_durable_lock(
                &lock,
                Some(&DurableLockExt {
                    changes_hash: Some(CHANGES),
                    ..DurableLockExt::default()
                }),
            )
            .unwrap();
            let plain_len = bincode::serialize(&lock).unwrap().len();
            bytes[36 + plain_len + 4] = 9;
            let payload = bytes[36..].to_vec();
            bytes[4..36].copy_from_slice(blake3::hash(&payload).as_bytes());
            std::fs::write(dir.path().join("locked_qc.bin"), &bytes).unwrap();
            assert_eq!(record(dir.path()).1, RestoredLockExt::Unreadable);
        } else {
            open_log(dir.path()).record_lock(&lock).unwrap();
        }
        let (engine, restart) = start(
            dir.path(),
            &NATIVE_CASE2,
            QuorumCertificate::genesis(),
            open_log(dir.path()),
        );
        if unreadable {
            let restart = restart.expect("never FAILS");
            assert_eq!(restart.unverified_lock, Some(8));
            assert!(engine.restore_corruption().is_none());
            // The mark is written as a readable (version 1) extension with
            // no changes hash, and keeps the lock never-FAIL.
            let ext = ext_of(dir.path());
            assert!(ext.unverified_at_restore && ext.never_fails);
            assert_eq!(ext.changes_hash, None);
            drop(engine);
            // #172 review MEDIUM-1: the second restart (L <= V now, D2
            // re-check) does not FAIL it either.
            let second = Start {
                snapshot_view: 9,
                lvv: 9,
                ..NATIVE_CASE2
            };
            let (engine, restart) = start(dir.path(), &second, lock.clone(), open_log(dir.path()));
            let restart = restart.expect("never FAILS at the second restart");
            assert_eq!(restart.unverified_lock, Some(8));
            assert!(engine.restore_corruption().is_none());
            assert!(ext_of(dir.path()).never_fails);
        } else {
            assert!(restart.is_err(), "a plain record: the bitmap check FAILS");
        }
    }
}

/// Cell tool (not a test): marks the durable lock record in the consensus
/// directory `N42_AM50_CELL_DIR` unverified at restore, as a native node
/// would, so the step-3 mini-cell can start a Profile-1 node on it and see
/// the start guard refuse (n42-52's condition 1, real start path).
#[test]
#[ignore]
fn cell_mark_lock_record() {
    let Ok(dir) = std::env::var("N42_AM50_CELL_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    let (qc, _) = record(dir);
    let ext = DurableLockExt {
        unverified_at_restore: true,
        ..DurableLockExt::default()
    };
    let tmp = dir.join("locked_qc.bin.cell");
    std::fs::write(&tmp, encode_durable_lock(&qc, Some(&ext)).unwrap()).unwrap();
    std::fs::rename(&tmp, dir.join("locked_qc.bin")).unwrap();
    assert_eq!(record(dir), (qc.clone(), RestoredLockExt::Present(ext)));
    println!("CELL-MARKED view={} block_hash={}", qc.view, qc.block_hash);
}

/// Collects every WARN event's message with the thread that emitted it (a
/// minimal subscriber; the crate has no tracing-subscriber dependency). It
/// is the global default for this test binary: a scoped default races with
/// tracing's callsite interest cache when tests run in parallel.
#[derive(Default, Clone)]
struct WarnLog(Arc<std::sync::Mutex<Vec<(std::thread::ThreadId, String)>>>);

impl WarnLog {
    fn global() -> &'static WarnLog {
        static LOG: std::sync::OnceLock<WarnLog> = std::sync::OnceLock::new();
        LOG.get_or_init(|| {
            let log = WarnLog::default();
            tracing::subscriber::set_global_default(log.clone())
                .expect("the only global subscriber of this test binary");
            log
        })
    }

    /// The WARN messages this thread emitted.
    fn mine(&self) -> Vec<String> {
        let me = std::thread::current().id();
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(thread, _)| *thread == me)
            .map(|(_, message)| message.clone())
            .collect()
    }
}

impl tracing::Subscriber for WarnLog {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0
                .lock()
                .unwrap()
                .push((std::thread::current().id(), message.0));
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// n42-52 ruling F1: the v1 layout is exactly five fields. The branch-only
/// four-field record of 769b4aad (`version 1, changes_hash, unverified,
/// carried`, no `never_fails`) reads as Unreadable; on native the lock is
/// restored unverified at restore, with no hash, never FAILED (a lock that
/// FAILS in a plain record), and a WARN is logged.
#[test]
fn the_four_field_769b4aad_record_is_unreadable() {
    let five = keys_n(0x90, 5);
    let message = ConsensusSigningProfile::Native.vote_message(8, hash(8));
    let mut collector = VoteCollector::new(8, hash(8), 5);
    for i in 0..4u32 {
        collector
            .add_vote(
                i,
                ConsensusSigningProfile::Native.sign(&five[i as usize], &message),
            )
            .unwrap();
    }
    let lock = collector
        .build_qc_with_profile_message(&set(&five), &message, ConsensusSigningProfile::Native)
        .unwrap();
    // The 769b4aad encoder: bincode(QC) ‖ "N42X" ‖ bincode(LockExtWire with
    // four fields), under one checksum.
    let mut payload = bincode::serialize(&lock).unwrap();
    payload.extend_from_slice(b"N42X");
    payload.extend_from_slice(&bincode::serialize(&(1u8, Some(CHANGES), false, false)).unwrap());
    let mut bytes = b"N42L".to_vec();
    bytes.extend_from_slice(blake3::hash(&payload).as_bytes());
    bytes.extend_from_slice(&payload);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("locked_qc.bin"), &bytes).unwrap();
    assert_eq!(
        record(dir.path()),
        (lock.clone(), RestoredLockExt::Unreadable)
    );
    // The pin's decoder still reads the QC.
    assert_eq!(
        pin_675a9448_load_durable_lock(&dir.path().join("locked_qc.bin")).unwrap(),
        Some(lock.clone())
    );

    let warns = WarnLog::global();
    let (engine, restart) = start(
        dir.path(),
        &NATIVE_CASE2,
        QuorumCertificate::genesis(),
        open_log(dir.path()),
    );
    let restart = restart.expect("never FAILS");
    assert_eq!(restart.unverified_lock, Some(8));
    assert!(engine.unverified_at_restore(engine.locked_qc()));
    assert!(engine.restore_corruption().is_none());
    let warns = warns.mine();
    assert!(
        warns.iter().any(|w| w.contains("extension is unreadable")),
        "{warns:?}"
    );
    // Rewritten as v1 (five fields): marked, no hash, never-FAIL kept.
    let ext = ext_of(dir.path());
    assert!(ext.unverified_at_restore && ext.never_fails);
    assert_eq!(ext.changes_hash, None);
}

/// Child of `a_rewrite_killed_mid_write_keeps_the_old_record` (not a test
/// on its own): rewrites the lock record in `N42_AM50_TORN_DIR` with a long
/// extension, under the file-size limit its parent set with `prlimit`, so
/// the write is cut short and the process is killed (SIGXFSZ) mid-write.
#[test]
#[ignore]
fn torn_child_rewrite() {
    let Ok(dir) = std::env::var("N42_AM50_TORN_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    let log = open_log(dir);
    let lock = commit_qc(9, &keys(0x48), ConsensusSigningProfile::Native, CHANGES);
    let ext = DurableLockExt {
        changes_hash: Some(CHANGES),
        unverified_at_restore: true,
        ..DurableLockExt::default()
    };
    println!("CHILD-READY");
    let result = log.record_lock_ext(&lock, Some(&ext));
    println!("CHILD-RETURNED {result:?}");
}

/// n42-52's condition 3 (#172 follow-up): a rewrite of `locked_qc.bin` cut
/// short by a real crash (the writer killed mid-write by SIGXFSZ under a
/// file-size limit of 64 bytes) leaves the old record whole: the node
/// restarts with L. A rewrite in place (truncate, then write) would leave
/// a torn file that fails its checksum (the non-atomic-rewrite mutation).
#[test]
fn a_rewrite_killed_mid_write_keeps_the_old_record() {
    let dir = tempfile::tempdir().unwrap();
    let old = prepare_qc(8, &keys(0x48), ConsensusSigningProfile::Native);
    let log = open_log(dir.path());
    log.record_vote(8).unwrap();
    log.record_lock_ext(&old, Some(&DurableLockExt::default()))
        .unwrap();
    drop(log);
    let before = std::fs::read(dir.path().join("locked_qc.bin")).unwrap();
    assert!(before.len() > 64);

    let output = std::process::Command::new("prlimit")
        .arg("--fsize=64")
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "torn_child_rewrite", "--nocapture"])
        .env("N42_AM50_TORN_DIR", dir.path())
        .output()
        .expect("prlimit");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("CHILD-READY"), "{stdout}");
    assert!(
        !stdout.contains("CHILD-RETURNED Ok"),
        "the rewrite was not cut short: {stdout}"
    );
    // The cut-short write is real: a temp file of at most 64 bytes, or the
    // process killed by SIGXFSZ.
    use std::os::unix::process::ExitStatusExt;
    assert!(
        output.status.signal() == Some(25) || stdout.contains("CHILD-RETURNED Err"),
        "{:?} {stdout}",
        output.status
    );

    assert_eq!(
        std::fs::read(dir.path().join("locked_qc.bin")).unwrap(),
        before,
        "the old record is whole"
    );
    assert_eq!(
        record(dir.path()),
        (old, RestoredLockExt::Present(DurableLockExt::default()))
    );
}
