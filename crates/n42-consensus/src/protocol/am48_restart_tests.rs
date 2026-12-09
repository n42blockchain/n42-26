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
use n42_primitives::consensus::{ConsensusMessage, PrepareQC, QuorumCertificate, ViewNumber};
use tokio::sync::mpsc;

use super::quorum::{VoteCollector, commit_signing_message, signing_message};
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

/// A prepare-domain QC of `view` signed by validators 0, 1, 2 of `sks` (a
/// QC built from other keys has the same bitmap and does not verify against
/// the node's set).
fn prepare_qc(view: ViewNumber, sks: &[BlsSecretKey]) -> QuorumCertificate {
    if view == 0 {
        return QuorumCertificate::genesis();
    }
    let mut collector = VoteCollector::new(view, hash(view), sks.len() as u32);
    for i in 0..3u32 {
        collector
            .add_vote(i, sks[i as usize].sign(&signing_message(view, &hash(view))))
            .unwrap();
    }
    collector.build_qc(&set(sks)).unwrap()
}

/// A commit-domain QC of `view` (zero changes hash), as [`prepare_qc`].
fn commit_qc(view: ViewNumber, sks: &[BlsSecretKey]) -> QuorumCertificate {
    if view == 0 {
        return QuorumCertificate::genesis();
    }
    let message = commit_signing_message(view, &hash(view), &B256::ZERO);
    let mut collector = VoteCollector::new(view, hash(view), sks.len() as u32);
    for i in 0..3u32 {
        collector
            .add_vote(i, sks[i as usize].sign(&message))
            .unwrap();
    }
    collector
        .build_qc_with_message(&set(sks), &message)
        .unwrap()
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
    /// the 1.5b step.
    fn restored(index: u32, r: Restored) -> Self {
        let sks = keys(0x48);
        let vs = set(&sks);
        // A record signed by another committee: it does not verify against
        // `vs` (a planted record).
        let forged = keys(0x90);
        let lock = if r.lock_verifies {
            prepare_qc(r.lock, &sks)
        } else {
            prepare_qc(r.lock, &forged)
        };
        let committed = if r.committed_verifies {
            commit_qc(r.committed, &sks)
        } else {
            commit_qc(r.committed, &forged)
        };
        let (tx, rx) = mpsc::channel(1024);
        let journal = Arc::new(Journal::default());
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            index,
            sks[index as usize].clone(),
            EpochManager::new(vs.clone()),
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
            assert!(self.engine.locked_qc().view <= restart.view);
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

#[test]
fn shared_table_restart_rows() {
    for row in TABLE {
        let mut node = Node::restored(0, row.r);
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
