//! AM48 step 3: the 1.5b restart view and the 1.6 repair (V-AM48 rows).
//!
//! The ruling is `AM48-FINAL-lock-below-view.md` (n42-52, 2026-12-09),
//! sections 1.5b, 1.6, 4, 6 and 8. Every row restores an engine the way the
//! node does (`with_recovered_state_and_vote_log`, the E7a timeout floor, the
//! entry record) with real BLS certificates over four validators, then runs
//! [`ConsensusEngine::restore_restart_view`].
//!
//! The restart rows of the shared vote-order table (rs main fa0ba9c98,
//! `crates/n42/h2-consensus/testdata/profile1/AM48/vote_order.json`,
//! sha256 a1138061a7e40e8f180648d56ee699747af4dfce9c5448aaaad4bf243b7f761b)
//! are inlined below with their values. n42-26 refuses a snapshot with
//! `C.view > L.view` at load (`ConsensusSnapshot::validate`), so the three
//! rows with C above L are reached only here, on the engine alone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use alloy_primitives::{Address, B256};
use n42_chainspec::ValidatorInfo;
use n42_primitives::BlsSecretKey;
use n42_primitives::consensus::{
    ConsensusMessage, H2V4ChainIdentity, PrepareQC, QuorumCertificate, ViewNumber,
};
use tokio::sync::mpsc;

use super::quorum::{ConsensusSigningProfile, VoteCollector};
use super::restart_view::{RestartView, RestartViewSource};
use super::state_machine::{ConsensusEngine, ConsensusEvent, EngineOutput};
use super::view_entry::EntryCertificate;
use crate::EpochManager;
use crate::error::ConsensusResult;
use crate::validator::ValidatorSet;
use crate::vote_log::VoteLogWriter;

fn keys(seed: u8) -> Vec<BlsSecretKey> {
    (0..4u8)
        .map(|i| BlsSecretKey::key_gen(&[seed + i; 32]).unwrap())
        .collect()
}

fn set(sks: &[BlsSecretKey]) -> ValidatorSet {
    let infos: Vec<_> = sks
        .iter()
        .enumerate()
        .map(|(i, sk)| ValidatorInfo {
            address: Address::with_last_byte(i as u8),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&infos, 1)
}

fn hash(view: ViewNumber) -> B256 {
    B256::with_last_byte(view as u8)
}

/// A prepare-domain QC of `view` signed by validators 0, 1, 2 of `sks`
/// under `profile` (a QC built from other keys has the same bitmap and does
/// not verify against the node's set).
fn prepare_qc_p(
    view: ViewNumber,
    sks: &[BlsSecretKey],
    profile: ConsensusSigningProfile,
) -> QuorumCertificate {
    if view == 0 {
        return QuorumCertificate::genesis();
    }
    let message = profile.vote_message(view, hash(view));
    let mut collector = VoteCollector::new(view, hash(view), sks.len() as u32);
    for i in 0..3u32 {
        collector
            .add_vote(i, profile.sign(&sks[i as usize], &message))
            .unwrap();
    }
    collector
        .build_qc_with_profile_message(&set(sks), &message, profile)
        .unwrap()
}

fn prepare_qc(view: ViewNumber, sks: &[BlsSecretKey]) -> QuorumCertificate {
    prepare_qc_p(view, sks, ConsensusSigningProfile::Native)
}

/// A commit-domain QC of `view` over `changes` under `profile`, as
/// [`prepare_qc_p`].
fn commit_qc_p(
    view: ViewNumber,
    sks: &[BlsSecretKey],
    profile: ConsensusSigningProfile,
    changes: B256,
) -> QuorumCertificate {
    if view == 0 {
        return QuorumCertificate::genesis();
    }
    let message = profile.commit_message(view, hash(view), changes);
    let mut collector = VoteCollector::new(view, hash(view), sks.len() as u32);
    for i in 0..3u32 {
        collector
            .add_vote(i, profile.sign(&sks[i as usize], &message))
            .unwrap();
    }
    collector
        .build_qc_with_profile_message(&set(sks), &message, profile)
        .unwrap()
}

/// The H2-v4 profile the table runs under (its commit domain is always the
/// zero changes hash, so a failed re-verification is decidable).
fn h2_v4() -> ConsensusSigningProfile {
    ConsensusSigningProfile::H2V4(H2V4ChainIdentity {
        chain_id: 4386,
        genesis_hash: B256::repeat_byte(0x42),
    })
}

/// The journal calls in order; entry writes fail while `fail_entry` is set.
#[derive(Debug, Default)]
struct Journal {
    calls: Mutex<Vec<String>>,
    fail_entry: AtomicBool,
}

impl Journal {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    /// Signature records (Round-1, CommitVote, Timeout).
    fn signed(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| !c.starts_with("entry:") && !c.starts_with("floor:"))
            .collect()
    }
}

impl VoteLogWriter for Journal {
    fn record_vote(&self, view: u64) -> ConsensusResult<()> {
        self.calls.lock().unwrap().push(format!("vote:{view}"));
        Ok(())
    }
    fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
        self.calls.lock().unwrap().push(format!("commit:{view}"));
        Ok(())
    }
    fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
        self.calls.lock().unwrap().push(format!("timeout:{view}"));
        Ok(())
    }
    fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
        self.calls.lock().unwrap().push(format!("floor:{view}"));
        Ok(())
    }
    fn record_view_entry(&self, cert: &EntryCertificate) -> ConsensusResult<()> {
        if self.fail_entry.load(Ordering::SeqCst) {
            return Err(crate::error::ConsensusError::VoteLogFsync(
                "injected entry write failure".into(),
            ));
        }
        let entry = match cert {
            EntryCertificate::Qc(qc) => format!("entry:qc:{}", qc.view),
            EntryCertificate::Tc(tc) => format!("entry:tc:{}", tc.view),
            EntryCertificate::Jc(_) => "entry:jc".to_string(),
        };
        self.calls.lock().unwrap().push(entry);
        Ok(())
    }
}

/// The restored state of one row (abstract views).
#[derive(Clone, Copy, Debug)]
struct Restored {
    persisted: ViewNumber,
    lock: ViewNumber,
    committed: ViewNumber,
    /// The view the journalled entry record enters (`None`: no record).
    entry: Option<ViewNumber>,
    lvv: ViewNumber,
    lcvv: ViewNumber,
    tv: ViewNumber,
    lock_verifies: bool,
    committed_verifies: bool,
}

impl Restored {
    const fn at(persisted: ViewNumber) -> Self {
        Self {
            persisted,
            lock: 0,
            committed: 0,
            entry: None,
            lvv: 0,
            lcvv: 0,
            tv: 0,
            lock_verifies: true,
            committed_verifies: true,
        }
    }
}

/// The back-off count every row restores with: kept = 2, reset = 0.
const C: u32 = 2;

struct Node {
    engine: ConsensusEngine,
    journal: Arc<Journal>,
    rx: mpsc::Receiver<EngineOutput>,
    sks: Vec<BlsSecretKey>,
}

impl Node {
    /// Validator `index` restored from `r` as the node binary does, before
    /// the 1.5b step (native profile, no epochs).
    fn restored(index: u32, r: Restored) -> Self {
        Self::restored_with(index, r, ConsensusSigningProfile::Native, EpochManager::new)
    }

    /// As [`Self::restored`] under `profile` (the records are signed under
    /// it, the engine verifies under it), with the epoch manager `epochs`
    /// builds from the set.
    fn restored_with(
        index: u32,
        r: Restored,
        profile: ConsensusSigningProfile,
        epochs: impl FnOnce(ValidatorSet) -> EpochManager,
    ) -> Self {
        let sks = keys(0x48);
        let vs = set(&sks);
        // A record signed by another committee: it does not verify against
        // `vs` (a planted record).
        let forged = keys(0x90);
        let lock = prepare_qc_p(
            r.lock,
            if r.lock_verifies { &sks } else { &forged },
            profile,
        );
        let committed = commit_qc_p(
            r.committed,
            if r.committed_verifies { &sks } else { &forged },
            profile,
            B256::ZERO,
        );
        Self::with_records(index, r, profile, epochs(vs), lock, committed)
    }

    fn with_records(
        index: u32,
        r: Restored,
        profile: ConsensusSigningProfile,
        epoch_manager: EpochManager,
        lock: QuorumCertificate,
        committed: QuorumCertificate,
    ) -> Self {
        let sks = keys(0x48);
        let (tx, rx) = mpsc::channel(1024);
        let journal = Arc::new(Journal::default());
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            index,
            sks[index as usize].clone(),
            epoch_manager,
            60_000,
            120_000,
            tx,
            r.persisted,
            lock,
            committed,
            C,
            r.lvv,
            r.lcvv,
            journal.clone(),
        );
        engine.set_timeout_floor(r.tv);
        if let ConsensusSigningProfile::H2V4(identity) = profile {
            engine.enable_h2_v4_signing(identity);
        }
        let record = r.entry.map(|enter| {
            // Any certificate entering `enter`; the record is read, not
            // re-verified (1.5b).
            let mut qc = QuorumCertificate::genesis();
            qc.view = enter - 1;
            qc.block_hash = hash(enter - 1);
            EntryCertificate::Qc(qc)
        });
        engine.restore_view_entry(record, true);
        Self {
            engine,
            journal,
            rx,
            sks,
        }
    }

    fn drain(&mut self) -> Vec<EngineOutput> {
        std::iter::from_fn(|| self.rx.try_recv().ok()).collect()
    }

    /// Runs 1.5b and checks what holds for every outcome: nothing signed,
    /// the lock not above the view, and a repaired view backed by a durable
    /// entry record written before the move.
    fn restart(&mut self) -> ConsensusResult<RestartView> {
        let result = self.engine.restore_restart_view();
        assert!(self.journal.signed().is_empty(), "entering signs nothing");
        let outputs = self.drain();
        assert!(
            !outputs.iter().any(|o| matches!(
                o,
                EngineOutput::BroadcastMessage(_) | EngineOutput::SendToValidator(..)
            )),
            "entering sends nothing: {outputs:?}"
        );
        if let Ok(restart) = result {
            assert_eq!(self.engine.current_view(), restart.view);
            // The lock is not above the view, unless it did not count
            // (missing data: the journals set the view).
            assert!(
                self.engine.locked_qc().view <= restart.view
                    || restart.missing_data == Some(self.engine.locked_qc().view)
            );
            if restart.source == RestartViewSource::Certificate {
                assert!(self.engine.durable_entry_enter() >= restart.view, "F8");
            }
        }
        result
    }
}

/// One restart row of the shared table: `None` = refuse to start.
struct Row {
    name: &'static str,
    r: Restored,
    restart_view: Option<ViewNumber>,
}

/// The restart rows of the shared vote-order table, inlined (sha256
/// a1138061…761b). Each row's `entry_view` is the persisted view or above.
const TABLE: [Row; 10] = {
    const fn r(
        persisted: ViewNumber,
        lock: ViewNumber,
        committed: ViewNumber,
        entry: ViewNumber,
        (lvv, lcvv, tv): (ViewNumber, ViewNumber, ViewNumber),
        lock_verifies: bool,
        committed_verifies: bool,
    ) -> Restored {
        Restored {
            persisted,
            lock,
            committed,
            entry: Some(entry),
            lvv,
            lcvv,
            tv,
            lock_verifies,
            committed_verifies,
        }
    }
    [
        Row {
            name: "restart_checkpoint_lags_vote",
            r: r(15, 14, 13, 15, (16, 14, 0), true, true),
            restart_view: Some(16),
        },
        Row {
            name: "restart_checkpoint_lags_timeout",
            r: r(15, 14, 13, 15, (15, 14, 16), true, true),
            restart_view: Some(16),
        },
        Row {
            name: "restart_entry_journal_ahead",
            r: r(15, 14, 13, 17, (15, 15, 0), true, true),
            restart_view: Some(17),
        },
        Row {
            name: "restart_lock_above_view_verified",
            r: r(5, 8, 4, 5, (5, 5, 0), true, true),
            restart_view: Some(9),
        },
        Row {
            name: "restart_lock_above_view_unverifiable",
            r: r(5, 8, 4, 5, (5, 5, 0), false, true),
            restart_view: None,
        },
        Row {
            name: "restart_no_repair_no_reverify",
            // Neither L nor C is above V: a record that would not verify is
            // never re-verified.
            r: r(15, 14, 13, 15, (15, 14, 0), false, false),
            restart_view: Some(15),
        },
        Row {
            name: "restart_commit_vote_highest",
            r: r(15, 14, 13, 15, (15, 16, 0), true, true),
            restart_view: Some(16),
        },
        Row {
            name: "restart_committed_above_view_verified",
            r: r(5, 4, 8, 5, (5, 5, 0), true, true),
            restart_view: Some(9),
        },
        Row {
            name: "restart_committed_above_view_unverifiable",
            r: r(5, 4, 8, 5, (5, 5, 0), true, false),
            restart_view: None,
        },
        Row {
            name: "restart_lock_and_committed_above",
            r: r(5, 8, 9, 5, (5, 5, 0), true, true),
            restart_view: Some(10),
        },
    ]
};

/// Under H2-v4 (gov5's commit domain is the zero hash too): every row as
/// the shared table has it.
#[test]
fn shared_table_restart_rows() {
    for row in TABLE {
        let mut node = Node::restored_with(0, row.r, h2_v4(), EpochManager::new);
        let result = node.restart();
        match row.restart_view {
            Some(view) => {
                let restart = result.unwrap_or_else(|e| panic!("{}: {e}", row.name));
                assert_eq!(restart.view, view, "{}", row.name);
                assert_eq!(restart.persisted, row.r.persisted, "{}", row.name);
                let repaired = row.r.lock.max(row.r.committed) + 1 == view
                    && row.r.lock.max(row.r.committed) > row.r.persisted;
                let want_c = if repaired { 0 } else { C };
                assert_eq!(
                    node.engine.consecutive_timeouts(),
                    want_c,
                    "{}: c",
                    row.name
                );
            }
            None => {
                assert!(result.is_err(), "{}: refuses to start", row.name);
                assert_eq!(node.engine.current_view(), row.r.persisted, "{}", row.name);
                assert!(
                    node.journal
                        .calls()
                        .iter()
                        .all(|c| !c.starts_with("entry:")),
                    "{}: a refused repair journals nothing",
                    row.name
                );
            }
        }
    }
}

// ── V-AM48 1.5b rows (section 6) ──

/// "checkpoint 15 with a vote log at 16 -> restart at 16, c kept, AM46a
/// restart arm".
#[test]
fn checkpoint_15_with_a_vote_log_at_16_restarts_at_16_with_c_kept() {
    for profile1 in [false, true] {
        let mut node = Node::restored(
            0,
            Restored {
                lvv: 16,
                lock: 14,
                committed: 13,
                ..Restored::at(15)
            },
        );
        if profile1 {
            node.engine.set_vote_rules(crate::VoteRules::PROFILE1);
        }
        let restart = node.restart().unwrap();
        assert_eq!(
            (restart.view, restart.source),
            (16, RestartViewSource::Watermark),
            "profile1={profile1}"
        );
        assert_eq!(node.engine.consecutive_timeouts(), C, "c kept");
        let pacemaker = node.engine.pacemaker();
        let want = if profile1 {
            // AM46a restart arm: base, whatever c.
            pacemaker.timeout_duration(0)
        } else {
            pacemaker.timeout_duration(C)
        };
        assert_eq!(pacemaker.armed_timeout(), want, "profile1={profile1}");
        // No certificate entered 16: nothing is journalled as its entry.
        assert!(
            node.journal.calls().is_empty(),
            "{:?}",
            node.journal.calls()
        );
    }
}

/// The repair: a lock QC(8) in locked_qc.bin above the snapshot view 5 (the
/// state the pin writes when it crashes between the lock write and the
/// snapshot). The QC re-verifies: journalled as the entry, the view is 9,
/// c resets, the lock stays QC(8).
#[test]
fn lock_above_view_is_repaired_after_reverification() {
    let mut node = Node::restored(
        0,
        Restored {
            lock: 8,
            committed: 4,
            lvv: 5,
            lcvv: 5,
            ..Restored::at(5)
        },
    );
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source),
        (9, RestartViewSource::Certificate)
    );
    assert_eq!(node.engine.locked_qc().view, 8);
    assert_eq!(node.engine.consecutive_timeouts(), 0, "c reset (1.6)");
    assert_eq!(node.journal.calls(), vec!["entry:qc:8".to_string()]);
}

/// A tie between the lock's view + 1 and a watermark: the watermark sets the
/// view, so c is kept and the lock is not re-verified (a forged lock at the
/// tie still starts).
#[test]
fn a_watermark_at_the_lock_view_plus_one_keeps_c_and_does_not_reverify() {
    let mut node = Node::restored(
        0,
        Restored {
            lock: 8,
            lvv: 9,
            lock_verifies: false,
            ..Restored::at(5)
        },
    );
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source),
        (9, RestartViewSource::Watermark)
    );
    assert_eq!(node.engine.consecutive_timeouts(), C);
}

/// F8: the repair's entry write fails: the start is refused and the view
/// does not move.
#[test]
fn a_failed_repair_entry_write_moves_nothing() {
    let mut node = Node::restored(
        0,
        Restored {
            lock: 8,
            ..Restored::at(5)
        },
    );
    node.journal.fail_entry.store(true, Ordering::SeqCst);
    assert!(node.restart().is_err());
    assert_eq!(node.engine.current_view(), 5);
    assert_eq!(node.engine.consecutive_timeouts(), C);
}

/// A fresh engine (no snapshot): nothing moves.
#[test]
fn a_fresh_start_stays_in_its_view() {
    let mut node = Node::restored(0, Restored::at(0));
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source),
        (0, RestartViewSource::Persisted)
    );
}

// ── Missing data (#170 review HIGH-1, MEDIUM-2; n42-52) ──

/// The table on the native profile: a signature that fails in both domains
/// with a well-formed bitmap cannot be told from a commit QC over validator
/// changes (whose changes hash is not restored), so the unverifiable rows
/// start at the journals' view with the term skipped, c kept, nothing
/// journalled. Every other row is as under H2-v4.
#[test]
fn shared_table_restart_rows_native() {
    for row in TABLE {
        let mut node = Node::restored(0, row.r);
        let restart = node
            .restart()
            .unwrap_or_else(|e| panic!("{}: native starts: {e}", row.name));
        match row.restart_view {
            Some(view) => {
                assert_eq!(restart.view, view, "{}", row.name);
                assert_eq!(restart.missing_data, None, "{}", row.name);
            }
            None => {
                let journals = row
                    .r
                    .persisted
                    .max(row.r.lvv)
                    .max(row.r.lcvv)
                    .max(row.r.tv)
                    .max(row.r.entry.unwrap_or(0));
                assert_eq!(restart.view, journals, "{}", row.name);
                assert_ne!(
                    restart.source,
                    RestartViewSource::Certificate,
                    "{}",
                    row.name
                );
                let skipped = if row.r.lock_verifies {
                    row.r.committed
                } else {
                    row.r.lock
                };
                assert_eq!(restart.missing_data, Some(skipped), "{}", row.name);
                assert_eq!(
                    node.engine.consecutive_timeouts(),
                    C,
                    "{}: c kept",
                    row.name
                );
                assert!(
                    node.journal
                        .calls()
                        .iter()
                        .all(|c| !c.starts_with("entry:")),
                    "{}",
                    row.name
                );
            }
        }
    }
}

/// HIGH-1 (the reviewer's probe): a native chain with epochs (length 30,
/// membership not fixed; epoch 0 = views 1..=30), restored in 30 with
/// locked_qc.bin QC(31), the first view of epoch 1, nothing staged: the set
/// governing 31 is not known at restart. The node starts at the journals'
/// view (lvv 31 >= lcvv), not refused.
#[test]
fn native_lock_in_the_next_unstaged_epoch_starts_at_the_journals() {
    let r = Restored {
        lock: 31,
        committed: 29,
        lvv: 31,
        lcvv: 30,
        ..Restored::at(30)
    };
    let mut node = Node::restored_with(0, r, ConsensusSigningProfile::Native, |vs| {
        EpochManager::with_epoch_length(vs, 30)
    });
    assert!(
        node.engine
            .epoch_manager
            .known_validator_set_for_view(31)
            .is_none(),
        "the row needs the next epoch unstaged"
    );
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source, restart.missing_data),
        (31, RestartViewSource::Watermark, Some(31))
    );
    assert!(restart.view >= r.lcvv);
    assert_eq!(node.engine.locked_qc().view, 31, "the lock is kept");
    assert_eq!(node.engine.consecutive_timeouts(), C);
    assert!(node.journal.calls().is_empty());
}

/// The write order does not give lcvv >= L.view: `persist_before_commit_vote`
/// writes the lock before lcvv, and `advance_durable_lock_on_commit` writes a
/// CommitQC lock with no commit vote. With the set unknown the node then
/// starts one view below its lock (the pin's behaviour for that term): the
/// lock is kept and still enforced, and the next certificate moves the view.
#[test]
fn native_unstaged_epoch_lock_above_every_journal_starts_below_it() {
    let r = Restored {
        lock: 31,
        committed: 29,
        lvv: 30,
        lcvv: 30,
        ..Restored::at(30)
    };
    let mut node = Node::restored_with(0, r, ConsensusSigningProfile::Native, |vs| {
        EpochManager::with_epoch_length(vs, 30)
    });
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source, restart.missing_data),
        (30, RestartViewSource::Persisted, Some(31))
    );
    assert_eq!(node.engine.locked_qc().view, 31);
}

/// The same lock inside the known epoch is re-verified and repaired.
#[test]
fn native_lock_in_the_current_epoch_is_repaired() {
    let r = Restored {
        lock: 28,
        lvv: 27,
        lcvv: 27,
        ..Restored::at(25)
    };
    let mut node = Node::restored_with(0, r, ConsensusSigningProfile::Native, |vs| {
        EpochManager::with_epoch_length(vs, 30)
    });
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source, restart.missing_data),
        (29, RestartViewSource::Certificate, None)
    );
}

/// MEDIUM-2: a native commit-domain lock over validator changes (a follower
/// that committed on Decide(8) without its CommitVote writes the CommitQC as
/// the lock): its changes hash is not restored, so it does not count; the
/// node starts at the journals' view.
#[test]
fn native_commit_domain_lock_over_changes_starts_at_the_journals() {
    let r = Restored {
        lvv: 8,
        lcvv: 7,
        ..Restored::at(5)
    };
    let sks = keys(0x48);
    let lock = commit_qc_p(
        8,
        &sks,
        ConsensusSigningProfile::Native,
        B256::repeat_byte(7),
    );
    let committed = commit_qc_p(4, &sks, ConsensusSigningProfile::Native, B256::ZERO);
    let mut node = Node::with_records(
        0,
        r,
        ConsensusSigningProfile::Native,
        EpochManager::new(set(&sks)),
        lock,
        committed,
    );
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source, restart.missing_data),
        (8, RestartViewSource::Watermark, Some(8))
    );
}

/// The tripwire stays where the restored state decides: a bitmap that does
/// not fit the known set refuses on the native profile too.
#[test]
fn native_lock_with_a_malformed_bitmap_refuses() {
    let r = Restored {
        lvv: 5,
        ..Restored::at(5)
    };
    let sks = keys(0x48);
    let mut lock = prepare_qc(8, &sks);
    lock.signers.push(true); // five bits for four validators
    let mut node = Node::with_records(
        0,
        r,
        ConsensusSigningProfile::Native,
        EpochManager::new(set(&sks)),
        lock,
        commit_qc_p(4, &sks, ConsensusSigningProfile::Native, B256::ZERO),
    );
    assert!(node.restart().is_err());
    assert_eq!(node.engine.current_view(), 5);
}

// ── Section 8: the F1 tests through the restore path ──

/// "a Round-1 vote, a Timeout, or both in view 16 with the persisted view
/// at 15, then restart and PrepareQC(15) -> no CommitVote(15)". The restart
/// is at 16; PrepareQC(15) is below it. The R2 rule (1.5a) holds as well:
/// checked here with the engine forced back into 15, so the test does not
/// rest on the view alone.
#[test]
fn f1_round1_or_timeout_at_16_then_prepare_qc_15_casts_no_commit_vote() {
    for (lvv, tv) in [(16, 0), (0, 16), (16, 16)] {
        let tag = format!("lvv={lvv} tv={tv}");
        let r = Restored {
            lvv: lvv.max(14),
            lcvv: 14,
            tv,
            lock: 14,
            committed: 13,
            ..Restored::at(15)
        };
        // Through the restore path.
        let mut node = Node::restored(1, r);
        let restart = node.restart().unwrap();
        assert_eq!(restart.view, 16, "{tag}");
        let pqc = PrepareQC {
            view: 15,
            block_hash: hash(15),
            qc: prepare_qc(15, &node.sks),
        };
        let _ = node
            .engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                pqc.clone(),
            )));
        let outputs = node.drain();
        assert!(
            !outputs.iter().any(|o| matches!(
                o,
                EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(cv)) if cv.view == 15
            )),
            "{tag}: {outputs:?}"
        );
        assert!(
            !node.journal.calls().contains(&"commit:15".to_string()),
            "{tag}"
        );

        // On the engine alone (1.5a): restored in 15 without the 1.5b step.
        let mut alone = Node::restored(1, r);
        let _ = alone
            .engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(pqc)));
        let outputs = alone.drain();
        assert!(
            !outputs.iter().any(|o| matches!(
                o,
                EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(cv)) if cv.view == 15
            )),
            "{tag} (engine alone): {outputs:?}"
        );
    }
}
