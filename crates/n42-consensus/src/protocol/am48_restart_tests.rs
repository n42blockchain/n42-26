//! AM48 step 3: the 1.5b restart view and the 1.6 repair (V-AM48 rows).
//!
//! The ruling is `AM48-FINAL-lock-below-view.md` (n42-52, 2026-12-09),
//! sections 1.5b, 1.6, 4, 6 and 8. Every row restores an engine the way the
//! node does (`with_recovered_state_and_vote_log`, the E7a timeout floor, the
//! entry record) with real BLS certificates over four validators, then runs
//! [`ConsensusEngine::restore_restart_view`].
//!
//! The restart rows of the shared vote-order table are read from its file
//! ([`vote_order_vector`]). n42-26 refuses a snapshot with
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
use super::restart_view::{
    RESTORE_MARKER_UNWRITTEN, RESTORED_QC_FAILED, RestartView, RestartViewSource,
};
use super::state_machine::{ConsensusEngine, ConsensusEvent, EngineOutput};
use super::view_entry::EntryCertificate;
use super::vote_order_vector;
use crate::EpochManager;
use crate::error::ConsensusResult;
use crate::validator::ValidatorSet;
use crate::vote_log::VoteLogWriter;

fn keys(seed: u8) -> Vec<BlsSecretKey> {
    (0..4u8)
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
    /// The AM50 restore-corruption marker write fails while set.
    fail_marker: AtomicBool,
}

impl Journal {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    /// Signature records (Round-1, CommitVote, Timeout).
    fn signed(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| {
                !c.starts_with("entry:")
                    && !c.starts_with("floor:")
                    && !c.starts_with("corruption:")
            })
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
    fn record_restore_corruption(&self, view: u64, _reason: &str) -> ConsensusResult<()> {
        if self.fail_marker.load(Ordering::SeqCst) {
            return Err(crate::error::ConsensusError::VoteLogFsync(
                "injected marker write failure".into(),
            ));
        }
        self.calls
            .lock()
            .unwrap()
            .push(format!("corruption:{view}"));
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
            // AM48's invariant, also for a lock kept unverified (AM50 item 2).
            assert!(self.engine.locked_qc().view <= restart.view);
            if matches!(
                restart.source,
                RestartViewSource::Certificate | RestartViewSource::UnverifiedLock
            ) {
                assert!(self.engine.durable_entry_enter() >= restart.view, "F8");
            }
        }
        result
    }
}

/// One restart row of the shared table: `None` = refuse to start.
struct Row {
    name: String,
    r: Restored,
    restart_view: Option<ViewNumber>,
}

/// The restart rows of the shared vote-order table. A record the row says
/// nothing about (`lock_verifies` / `committed_verifies` absent) doesn't
/// verify here, so a check the row doesn't ask for would show.
fn table() -> Vec<Row> {
    let verifies = |row: &serde_json::Value, field: &str| match &row[field] {
        serde_json::Value::Null => false,
        value => value.as_bool().expect(field),
    };
    vote_order_vector::section("restart_rows", 10)
        .iter()
        .map(|row| {
            let (lvv, lcvv, tv) = vote_order_vector::watermarks(row);
            Row {
                name: vote_order_vector::name(row),
                r: Restored {
                    persisted: vote_order_vector::view(row, "persisted_view"),
                    lock: vote_order_vector::view(row, "lock_view"),
                    committed: vote_order_vector::view(row, "committed_view"),
                    entry: Some(vote_order_vector::view(row, "entry_view")),
                    lvv,
                    lcvv,
                    tv,
                    lock_verifies: verifies(row, "lock_verifies"),
                    committed_verifies: verifies(row, "committed_verifies"),
                },
                restart_view: match row.get("restart_view").expect("restart_view") {
                    serde_json::Value::Null => None,
                    view => Some(view.as_u64().expect("a view")),
                },
            }
        })
        .collect()
}

/// The table's merge of the persisted view and the entry view. This node
/// keeps each in one record, so the two sides are its snapshot and its entry
/// record: whichever is ahead, it restarts at the row's result.
#[test]
fn shared_table_merge_view_and_entry() {
    let rows = vote_order_vector::section("merge_rows", 3);
    let row = rows
        .iter()
        .find(|row| vote_order_vector::name(row) == "merge_view_and_entry")
        .unwrap();
    let view = vote_order_vector::view;
    let result = &row["result"];
    assert_eq!(view(result, "persisted_view"), view(result, "entry_view"));
    for (snapshot, entry) in [(&row["a"], &row["b"]), (&row["b"], &row["a"])] {
        let r = Restored {
            entry: Some(view(entry, "entry_view")),
            ..Restored::at(view(snapshot, "persisted_view"))
        };
        let mut node = Node::restored_with(0, r, h2_v4(), EpochManager::new);
        let restart = node.restart().unwrap();
        assert_eq!(restart.view, view(result, "persisted_view"), "{r:?}");
    }
}

/// Under H2-v4 (gov5's commit domain is the zero hash too): every row as
/// the shared table has it. For `restart_committed_above_view_unverifiable` a
/// client may refuse or start without installing C; this node refuses.
#[test]
fn shared_table_restart_rows() {
    for row in table() {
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

// ── AM50 (FINAL sha256 a5fa0323…7f816): a lock that cannot be checked ──

/// The view a node restored from `r` enters per AM50 item 2 when L cannot
/// be checked.
fn am50_view(r: &Restored) -> ViewNumber {
    r.persisted
        .max(r.lvv)
        .max(r.lcvv)
        .max(r.tv)
        .max(r.entry.unwrap_or(0))
        .max(r.lock + 1)
}

/// The shared table on the native profile: a signature that fails in both
/// domains with a well-formed bitmap cannot be told from a commit QC over
/// validator changes (AM50 item 1, case 2). The unverifiable lock row
/// enters L.view + 1 with L kept and marked (journalled, c reset); the
/// unverifiable C row does not move the view (item 7a), C marked, c kept.
/// Every other row is as under H2-v4.
#[test]
fn shared_table_restart_rows_native() {
    for row in table() {
        let mut node = Node::restored(0, row.r);
        let restart = node
            .restart()
            .unwrap_or_else(|e| panic!("{}: native starts: {e}", row.name));
        let name = &row.name;
        match row.restart_view {
            Some(view) => {
                assert_eq!(restart.view, view, "{name}");
                assert_eq!(restart.unverified_lock, None, "{name}");
                assert_eq!(restart.unverified_committed, None, "{name}");
            }
            None if row.r.lock > row.r.persisted => {
                assert_eq!(
                    (restart.view, restart.source, restart.unverified_lock),
                    (
                        am50_view(&row.r),
                        RestartViewSource::UnverifiedLock,
                        Some(row.r.lock)
                    ),
                    "{name}"
                );
                assert_eq!(node.engine.consecutive_timeouts(), 0, "{name}: c reset");
                assert!(
                    node.journal
                        .calls()
                        .contains(&format!("entry:qc:{}", row.r.lock)),
                    "{name}: entry journalled"
                );
            }
            None => {
                let journals = row.r.persisted.max(row.r.lvv).max(row.r.lcvv).max(row.r.tv);
                assert_eq!(
                    restart.view,
                    journals.max(row.r.entry.unwrap_or(0)),
                    "{name}"
                );
                assert_eq!(
                    restart.unverified_committed,
                    Some(row.r.committed),
                    "{name}"
                );
                assert_eq!(node.engine.consecutive_timeouts(), C, "{name}: c kept");
                assert!(
                    node.journal
                        .calls()
                        .iter()
                        .all(|c| !c.starts_with("entry:")),
                    "{name}"
                );
            }
        }
    }
}

/// A native node with epochs (length 30, membership not fixed; epoch 0 =
/// views 1..=30), restored in 30 with locked_qc.bin QC(31).
fn native_epoch_boundary(r: Restored, index: u32) -> Node {
    let node = Node::restored_with(index, r, ConsensusSigningProfile::Native, |vs| {
        EpochManager::with_epoch_length(vs, 30)
    });
    assert!(
        node.engine
            .epoch_manager
            .known_validator_set_for_view(r.lock.max(r.committed))
            .is_none(),
        "the row needs the epoch above V unstaged"
    );
    node
}

const BOUNDARY: Restored = Restored {
    lock: 31,
    committed: 29,
    lvv: 30,
    lcvv: 30,
    ..Restored::at(30)
};

/// AM50 item 1, case 1 (the #170 reviewer's probe): the set governing 31 is
/// not known at restart. Not refused: the node enters 32 = L.view + 1 (item
/// 2; lvv and lcvv are below L, as the write order allows), journals QC(31)
/// as the entry first, resets c, signs nothing, keeps QC(31) as its lock
/// marked unverified (item 3).
#[test]
fn am50_case1_lock_in_the_next_unstaged_epoch_enters_l_plus_one() {
    for (lvv, lcvv) in [(30, 30), (31, 30), (31, 31)] {
        let r = Restored {
            lvv,
            lcvv,
            ..BOUNDARY
        };
        let mut node = native_epoch_boundary(r, 0);
        let restart = node.restart().unwrap();
        assert_eq!(
            (restart.view, restart.source, restart.unverified_lock),
            (32, RestartViewSource::UnverifiedLock, Some(31)),
            "lvv={lvv} lcvv={lcvv}"
        );
        assert_eq!(node.engine.locked_qc().view, 31, "the lock is kept");
        assert_eq!(node.engine.unverified_lock_view(), Some(31));
        assert_eq!(node.engine.consecutive_timeouts(), 0);
        assert_eq!(node.journal.calls(), vec!["entry:qc:31".to_string()]);
    }
}

/// AM50 item 1, case 2: a native commit-domain lock over validator changes
/// (a follower that committed on Decide(8) without its CommitVote writes the
/// CommitQC as the lock): its changes hash is not restored. The node enters
/// 9 with QC(8) kept and marked.
#[test]
fn am50_case2_native_commit_domain_lock_over_changes_enters_l_plus_one() {
    let mut node = native_changes_lock(0);
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source, restart.unverified_lock),
        (9, RestartViewSource::UnverifiedLock, Some(8))
    );
    assert_eq!(node.journal.calls(), vec!["entry:qc:8".to_string()]);
}

fn native_changes_lock(index: u32) -> Node {
    let r = Restored {
        lvv: 8,
        lcvv: 7,
        ..Restored::at(5)
    };
    let sks = keys(0x48);
    Node::with_records(
        index,
        r,
        ConsensusSigningProfile::Native,
        EpochManager::new(set(&sks)),
        commit_qc_p(8, &sks, ConsensusSigningProfile::Native, CHANGES),
        commit_qc_p(4, &sks, ConsensusSigningProfile::Native, B256::ZERO),
    )
}

const CHANGES: B256 = B256::repeat_byte(7);

/// #172 follow-up: the changes hash persisted with this exact lock (AM50 1b
/// source (b)) takes precedence over a block-keyed decided entry for the
/// same block from another CommitQC: the restart verifies L from its own
/// record. Control: with the record's hash absent, the decided entry is
/// authoritative and the mismatch FAILS.
#[test]
fn am50_the_hash_bound_to_l_wins_over_a_block_keyed_decided_entry() {
    use crate::vote_log::{DurableLockExt, RestoredLockExt};
    for with_record in [true, false] {
        let mut node = native_changes_lock(0);
        let lock = node.engine.locked_qc().clone();
        let ext = DurableLockExt {
            changes_hash: with_record.then_some(CHANGES),
            ..DurableLockExt::default()
        };
        node.engine
            .restore_durable_lock_record(lock, RestoredLockExt::Present(ext));
        node.engine
            .decided_changes_hashes
            .insert(hash(8), B256::repeat_byte(9));
        let restart = node.restart();
        if with_record {
            let restart = restart.unwrap();
            assert_eq!(
                (restart.view, restart.source, restart.unverified_lock),
                (9, RestartViewSource::Certificate, None)
            );
        } else {
            assert!(restart.is_err(), "the decided entry is authoritative");
        }
    }
}

/// AM50 items 3 and 4: while marked, the lock is no held certificate (the
/// "already verified" shortcut does not apply, it is not offered as an
/// entry certificate), the node does not propose on it, and its own Timeout
/// carries it as high_qc (receivers verify).
#[test]
fn am50_an_unverified_lock_is_not_held_and_justifies_no_proposal() {
    // The leader of 32 (the restart view), so only the AM50 rule refuses.
    let probe = native_epoch_boundary(BOUNDARY, 0);
    let leader = probe.engine.leader_index_for_view(32);
    let mut node = native_epoch_boundary(BOUNDARY, leader);
    node.restart().unwrap();
    let lock = node.engine.locked_qc().clone();
    assert!(node.engine.unverified_at_restore(&lock));
    assert_eq!(
        node.engine.may_propose(32),
        Err(super::propose_gate::ProposeRefusal::UnverifiedLock { lock_view: 31 })
    );
    // The entry record written at restore is QC(31); the view-report and
    // view-cert servers offer the best entry certificate, which is not the
    // marked lock (second review N3).
    if let Some(EntryCertificate::Qc(qc)) = node.engine.best_entry_certificate() {
        assert!(!node.engine.unverified_at_restore(qc), "{qc:?}");
    }
    node.engine.on_timeout().unwrap();
    let timeout = node
        .drain()
        .into_iter()
        .find_map(|o| match o {
            EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) => Some(t),
            _ => None,
        })
        .expect("a Timeout");
    assert_eq!(timeout.high_qc, lock, "the own Timeout carries L");

    // Case 2: the set is known, so the shortcut alone would have passed it.
    let mut node = native_changes_lock(0);
    node.restart().unwrap();
    let lock = node.engine.locked_qc().clone();
    assert!(node.engine.verify_qc_any_domain_or_known(&lock).is_err());
}

/// AM50 item 3a, case 1: entering L.view + 1 enters L's epoch; the engine
/// carries the set forward by its live rule (nothing staged), so the set
/// lookup for 31 is known after the restore, and the first event re-checks
/// QC(31) with the restore lookup: verified, the mark is cleared, the node
/// may propose on it.
#[test]
fn am50_set_becomes_known_then_verified_and_the_mark_is_cleared() {
    let mut node = native_epoch_boundary(BOUNDARY, 0);
    node.restart().unwrap();
    assert_eq!(node.engine.unverified_lock_view(), Some(31));
    assert!(
        node.engine
            .epoch_manager
            .known_validator_set_for_view(31)
            .is_some(),
        "epoch 1 entered"
    );
    let _ = node
        .engine
        .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)));
    assert_eq!(node.engine.unverified_lock_view(), None, "mark cleared");
    assert!(node.engine.restore_corruption().is_none());
    let lock = node.engine.locked_qc().clone();
    assert!(!node.engine.unverified_at_restore(&lock));
    assert!(node.engine.verify_qc_any_domain_or_known(&lock).is_ok());
}

/// AM50 1c (FINAL sha256 d97cc5d8…e309) item (i), required test: the set
/// of 31 becomes known only by carrying epoch 0's set forward (the restart
/// enters 32). A GENUINE lock of another committee size (five members: the
/// committed change that made epoch 1 five members is missing from the
/// restored state) does not fit the carried set: not failed, no marker,
/// still marked. Once the committed set of epoch 1 is restored, the lock
/// verifies and the mark is cleared. Under H2-v4 without fixed membership,
/// a lock of another committee of the same size is likewise only marked
/// while the set is carried; under the settled (exact) set it FAILS: stop,
/// marker, every later event refused, nothing signed.
#[test]
fn am50_a_carried_set_never_fails_a_lock_and_the_committed_set_decides() {
    let five: Vec<_> = (0..5u8)
        .map(|i| BlsSecretKey::key_gen(&[0xa0 + i; 32]).unwrap())
        .collect();
    let five_infos: Vec<_> = five
        .iter()
        .enumerate()
        .map(|(i, sk)| ValidatorInfo {
            address: Address::with_last_byte(0x50 + i as u8),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    let five_set = ValidatorSet::new(&five_infos, 1);
    let mut native = Node::with_records(
        0,
        BOUNDARY,
        ConsensusSigningProfile::Native,
        EpochManager::with_epoch_length(set(&keys(0x48)), 30),
        {
            // A genuine QC(31) of the five-member committee (quorum 4).
            let message = ConsensusSigningProfile::Native.vote_message(31, hash(31));
            let mut collector = VoteCollector::new(31, hash(31), 5);
            for i in 0..4u32 {
                collector
                    .add_vote(i, five[i as usize].sign(&message))
                    .unwrap();
            }
            collector.build_qc(&five_set).unwrap()
        },
        commit_qc_p(29, &keys(0x48), ConsensusSigningProfile::Native, B256::ZERO),
    );
    let restart = native.restart().unwrap();
    assert_eq!(restart.unverified_lock, Some(31));
    assert!(native.engine.epoch_manager.is_carried_epoch(1));
    assert!(
        native
            .engine
            .epoch_manager
            .exact_validator_set_for_view(31)
            .is_none()
    );
    let event = native
        .engine
        .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)));
    assert!(event.is_ok(), "{event:?}");
    assert!(native.engine.restore_corruption().is_none(), "not failed");
    assert_eq!(
        native.engine.unverified_lock_view(),
        Some(31),
        "still marked"
    );
    assert!(
        !native
            .journal
            .calls()
            .iter()
            .any(|c| c.starts_with("corruption:")),
        "no marker"
    );
    // The committed change is restored: epoch 1 is the five-member set.
    assert!(
        native
            .engine
            .settle_carried_epoch_set(1, &five_infos, 1)
            .unwrap()
    );
    assert_eq!(
        native.engine.unverified_lock_view(),
        None,
        "verified, cleared"
    );
    assert!(native.engine.restore_corruption().is_none());

    // H2-v4, a lock of another committee of the same size.
    let mut h2 = Node::restored_with(
        0,
        Restored {
            lock_verifies: false,
            ..BOUNDARY
        },
        h2_v4(),
        |vs| EpochManager::with_epoch_length(vs, 30),
    );
    assert_eq!(h2.restart().unwrap().unverified_lock, Some(31));
    assert!(
        h2.engine
            .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)))
            .is_ok()
    );
    assert_eq!(
        h2.engine.unverified_lock_view(),
        Some(31),
        "carried: marked"
    );
    assert!(
        h2.journal
            .calls()
            .iter()
            .all(|c| !c.starts_with("corruption:"))
    );
    let sks = h2.sks.clone();
    assert!(
        h2.engine
            .settle_carried_epoch_set(1, &infos(&sks), 1)
            .is_err(),
        "the exact set: the forged lock FAILS"
    );
    assert!(h2.engine.restore_corruption().is_some());
    assert!(h2.journal.calls().contains(&"corruption:31".to_string()));
    assert!(h2.engine.on_timeout().is_err(), "no Timeout either");
    let pqc = PrepareQC {
        view: 32,
        block_hash: hash(32),
        qc: prepare_qc_p(32, &h2.sks, h2_v4()),
    };
    assert!(
        h2.engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(pqc)))
            .is_err(),
        "every later event is refused"
    );
    assert!(h2.journal.signed().is_empty(), "nothing signed");
}

/// AM50 1c item (i), required test: under fixed membership the set is
/// exact, so a lock with a bitmap of the wrong width still FAILS: the start
/// is refused (no marker at restore: the start refusal is the outcome).
/// The same lock marked at a re-check FAILS with the marker.
#[test]
fn am50_fixed_membership_wrong_width_bitmap_still_fails() {
    let sks = keys(0x48);
    let mut wide = prepare_qc(31, &sks);
    wide.signers.push(true);
    let fixed = |vs| {
        let mut epochs = EpochManager::with_epoch_length(vs, 30);
        epochs.set_fixed_membership(true);
        epochs
    };
    let mut node = Node::with_records(
        0,
        BOUNDARY,
        ConsensusSigningProfile::Native,
        fixed(set(&sks)),
        wide.clone(),
        commit_qc_p(29, &sks, ConsensusSigningProfile::Native, B256::ZERO),
    );
    assert!(
        node.engine
            .epoch_manager
            .exact_validator_set_for_view(31)
            .is_some()
    );
    assert!(node.restart().is_err(), "refused at start");

    // Marked, then re-checked against the exact set (the mark stands in for
    // a lock marked before this node's set was fixed): FAIL with marker.
    let mut node = Node::with_records(
        0,
        BOUNDARY,
        ConsensusSigningProfile::Native,
        EpochManager::with_epoch_length(set(&sks), 30),
        wide,
        commit_qc_p(29, &sks, ConsensusSigningProfile::Native, B256::ZERO),
    );
    assert_eq!(node.restart().unwrap().unverified_lock, Some(31));
    node.engine.epoch_manager.set_fixed_membership(true);
    assert!(
        node.engine
            .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)))
            .is_err()
    );
    assert!(node.engine.restore_corruption().is_some());
    assert!(node.journal.calls().contains(&"corruption:31".to_string()));
}

/// AM50 3a, case 2, with #170 Delta 2 HIGH-2 and AM50 1c (ii): the
/// changes-hash cache fills for L's block from a proposal → verified when
/// it matches, mark cleared. A proposal hash that does not match is not
/// authoritative: still marked, no stop, no marker. A hash from a verified
/// Decide that does not match FAILS: stop and marker.
#[test]
fn am50_native_changes_cache_fills_then_verified_or_stops() {
    let mut node = native_changes_lock(0);
    node.restart().unwrap();
    node.engine.pending_changes_hashes.insert(hash(8), CHANGES);
    let _ = node
        .engine
        .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)));
    assert_eq!(node.engine.unverified_lock_view(), None);

    let mut node = native_changes_lock(0);
    node.restart().unwrap();
    node.engine
        .pending_changes_hashes
        .insert(hash(8), B256::repeat_byte(9));
    assert!(
        node.engine
            .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)))
            .is_ok()
    );
    assert!(node.engine.restore_corruption().is_none());
    assert_eq!(node.engine.unverified_lock_view(), Some(8));
    assert!(
        node.journal
            .calls()
            .iter()
            .all(|c| !c.starts_with("corruption:"))
    );

    node.engine
        .decided_changes_hashes
        .insert(hash(8), B256::repeat_byte(9));
    assert!(
        node.engine
            .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)))
            .is_err()
    );
    assert!(node.engine.restore_corruption().is_some());
    assert!(node.journal.calls().contains(&"corruption:8".to_string()));
}

/// #170 Delta 2 HIGH-2, the reviewer's probe, required test: a valid leader
/// of 9 proposes L's own block (hash(8)) with FORGED validator changes, a
/// valid signature and a verified justify. The forged hash reaches the
/// changes cache, and the re-check after the event does not latch: no
/// stop, no marker, the lock stays marked. A verified Decide carries the
/// authoritative hash: a Decide whose CommitQC verifies over another hash
/// for this node's view is recorded as decided (the source the re-check
/// may fail on).
#[test]
fn am50_a_forged_changes_proposal_for_ls_block_does_not_brick_the_node() {
    let probe = native_changes_lock(0);
    let leader = probe.engine.leader_index_for_view(9);
    let index = (leader + 1) % 4;
    let mut node = native_changes_lock(index);
    node.restart().unwrap();
    assert_eq!(node.engine.current_view(), 9);
    let forged = Some(vec![n42_primitives::consensus::ValidatorChange::Remove {
        address: Address::with_last_byte(3),
    }]);
    let forged_hash = crate::EpochManager::hash_changes(forged.as_ref().unwrap());
    assert_ne!(forged_hash, CHANGES);
    let message = ConsensusSigningProfile::Native.proposal_message(9, hash(8), &forged);
    let proposal = n42_primitives::consensus::Proposal {
        view: 9,
        block_hash: hash(8),
        justify_qc: prepare_qc(8, &node.sks),
        proposer: leader,
        signature: node.sks[leader as usize].sign(&message),
        prepare_qc: None,
        tx_root_hash: None,
        validator_changes: forged,
    };
    let _ = node
        .engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal,
        )));
    assert_eq!(
        node.engine.pending_changes_hashes.get(&hash(8)).copied(),
        Some(forged_hash),
        "the probe reaches the cache"
    );
    assert!(node.engine.restore_corruption().is_none(), "no latch");
    assert!(
        node.journal
            .calls()
            .iter()
            .all(|c| !c.starts_with("corruption:")),
        "no marker"
    );
    assert_eq!(node.engine.unverified_lock_view(), Some(8), "still marked");

    // The source the re-check may fail on: a verified Decide records its
    // hash as decided.
    let decide = ConsensusMessage::Decide(n42_primitives::consensus::Decide {
        view: 9,
        block_hash: hash(9),
        commit_qc: commit_qc_p(9, &node.sks, ConsensusSigningProfile::Native, CHANGES),
        validator_changes_hash: CHANGES,
    });
    let _ = node.engine.process_event(ConsensusEvent::Message(decide));
    assert_eq!(
        node.engine.decided_changes_hashes.get(&hash(9)).copied(),
        Some(CHANGES)
    );
}

/// AM50 item 7a: an uncheckable C (engine only: n42-26's snapshot guard
/// keeps C <= L <= V at load) does not set the view; it is marked and not
/// held.
#[test]
fn am50_uncheckable_committed_does_not_set_the_view_and_is_not_held() {
    let r = Restored {
        lock: 29,
        committed: 31,
        lvv: 30,
        lcvv: 30,
        ..Restored::at(30)
    };
    let mut node = native_epoch_boundary(r, 0);
    let restart = node.restart().unwrap();
    assert_eq!(
        (
            restart.view,
            restart.unverified_lock,
            restart.unverified_committed
        ),
        (30, None, Some(31))
    );
    let committed = node.engine.last_committed_qc().clone();
    assert!(node.engine.unverified_at_restore(&committed));
    assert!(
        node.engine
            .verify_qc_any_domain_or_known(&committed)
            .is_err()
    );
    assert_eq!(node.engine.consecutive_timeouts(), C);
    assert!(node.journal.calls().is_empty());
    // Epoch 1 is not entered (the node is in 30): still uncheckable, still
    // marked after an event.
    let _ = node
        .engine
        .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)));
    assert_eq!(node.engine.unverified_committed_view(), Some(31));
}

/// AM50 item 3a, re-checked after the event too: a Decide(30) moves the node
/// from 30 into 31, epoch 1 (entered, carried forward), so C(31) is checked
/// at the end of that same event and its mark cleared.
#[test]
fn am50_the_event_that_enters_the_epoch_clears_the_mark() {
    let r = Restored {
        lock: 29,
        committed: 31,
        lvv: 30,
        lcvv: 30,
        ..Restored::at(30)
    };
    let mut node = native_epoch_boundary(r, 0);
    node.restart().unwrap();
    assert_eq!(node.engine.unverified_committed_view(), Some(31));
    let decide = ConsensusMessage::Decide(n42_primitives::consensus::Decide {
        view: 30,
        block_hash: hash(30),
        commit_qc: commit_qc_p(30, &node.sks, ConsensusSigningProfile::Native, B256::ZERO),
        validator_changes_hash: B256::ZERO,
    });
    let _ = node.engine.process_event(ConsensusEvent::Message(decide));
    assert!(node.engine.current_view() >= 31, "entered epoch 1");
    assert_eq!(node.engine.unverified_committed_view(), None);
}

/// AM50 item 7: under fixed membership (Profile 1) the set lookup never
/// returns unknown, so a lock in a later epoch is checked: verified → the
/// repair, never the unverified path.
#[test]
fn am50_fixed_membership_never_takes_the_unverified_path() {
    let r = Restored {
        lock: 22,
        lvv: 21,
        lcvv: 21,
        ..Restored::at(21)
    };
    let mut node = Node::restored_with(0, r, h2_v4(), |vs| {
        let mut epochs = EpochManager::with_epoch_length(vs, 21);
        epochs.set_fixed_membership(true);
        epochs
    });
    for view in [22, 43, 1_000, 1_000_000] {
        assert!(
            node.engine
                .epoch_manager
                .known_validator_set_for_view(view)
                .is_some()
        );
    }
    let restart = node.restart().unwrap();
    assert_eq!(
        (restart.view, restart.source, restart.unverified_lock),
        (23, RestartViewSource::Certificate, None)
    );
}

/// The tripwire stays where the restored state decides (AM50 item 6): a
/// bitmap that does not fit the known set refuses on the native profile too.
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
        (restart.view, restart.source, restart.unverified_lock),
        (29, RestartViewSource::Certificate, None)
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

/// The case-1 node whose lock (QC(31)) FAILS its re-check at the first
/// entry: H2-v4, membership not fixed, the lock signed by another committee
/// of the same size, and epoch 1's committed set held (AM50 1c: exact).
fn failing_h2_lock() -> Node {
    let mut node = Node::restored_with(
        0,
        Restored {
            lock_verifies: false,
            ..BOUNDARY
        },
        h2_v4(),
        |vs| EpochManager::with_epoch_length(vs, 30),
    );
    let restart = node.restart().unwrap();
    assert_eq!(restart.unverified_lock, Some(31));
    // AM50 1c: epoch 1 was carried forward by the restart; the committed
    // set of epoch 1 (the node's own committee) is now held, so the next
    // re-check is authoritative and FAILS (settled directly: no re-check).
    assert!(node.engine.epoch_manager.is_carried_epoch(1));
    let sks = node.sks.clone();
    assert!(
        node.engine
            .epoch_manager
            .settle_carried_epoch(1, &infos(&sks), 1)
            .unwrap()
    );
    node
}

/// A Timeout(32) of validator 1, checked off the consensus loop: the main
/// message path (`process_authenticated_message`).
fn authenticated_timeout(node: &Node) -> super::state_machine::AuthenticatedConsensusMessage {
    let message = h2_v4().timeout_message(32);
    let timeout = n42_primitives::consensus::TimeoutMessage {
        view: 32,
        high_qc: commit_qc_p(29, &node.sks, h2_v4(), B256::ZERO),
        sender: 1,
        signature: node.sks[1].sign_h2_v4(&message),
    };
    let public_key = node.sks[1].public_key().to_bytes();
    node.engine.timeout_checked_off_loop(timeout, public_key)
}

/// The ERROR lines written on this thread.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<String>>>);

impl Lines {
    fn with(&self, text: &str) -> usize {
        let held = self.0.lock().unwrap();
        held.iter().filter(|line| line.contains(text)).count()
    }
}

impl tracing::field::Visit for Lines {
    fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.lock().unwrap().push(format!("{value:?}"));
    }
}

impl tracing::Subscriber for Lines {
    // Asked for each event, so that no other test's thread settles a call site.
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::ERROR
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// PR #170 second review LOW-A: a failed re-check writes the durable
/// restore-corruption marker through the vote-log sink before the error is
/// returned, once; a failed marker write still stops the node.
#[test]
fn am50_a_failed_recheck_writes_the_marker_before_it_stops() {
    // A second listener that stays: while there is only one, a call site that another test's
    // thread registers asks that thread alone, and is silent for this one as well.
    static STAYS: std::sync::LazyLock<tracing::Dispatch> =
        std::sync::LazyLock::new(|| tracing::Dispatch::new(Lines::default()));
    std::sync::LazyLock::force(&STAYS);
    let lines = Lines::default();
    let _listens = tracing::subscriber::set_default(lines.clone());
    let mut node = failing_h2_lock();
    let first = node
        .engine
        .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)));
    assert!(first.is_err());
    assert_eq!(node.journal.calls(), vec!["entry:qc:31", "corruption:31"]);
    // Latched: later entries refuse without writing it again.
    assert!(node.engine.on_timeout().is_err());
    assert_eq!(node.journal.calls(), vec!["entry:qc:31", "corruption:31"]);
    assert_eq!(lines.with(RESTORED_QC_FAILED), 1);
    assert_eq!(lines.with(RESTORE_MARKER_UNWRITTEN), 0);

    let mut node = failing_h2_lock();
    node.journal.fail_marker.store(true, Ordering::SeqCst);
    assert!(
        node.engine
            .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)))
            .is_err(),
        "the node stops although the marker was not written"
    );
    assert!(node.engine.restore_corruption().is_some());
    assert_eq!(node.journal.calls(), vec!["entry:qc:31"]);
    assert_eq!(lines.with(RESTORE_MARKER_UNWRITTEN), 1);
}

/// PR #170 second review N2: the re-check runs on the main message path
/// (`process_authenticated_message`), not only in `process_event`: a
/// failing lock stops the node on an authenticated Timeout, and once
/// latched every engine entry and every signing path refuses.
#[test]
fn am50_the_main_message_path_rechecks_and_every_entry_refuses_once_latched() {
    let mut node = failing_h2_lock();
    let message = authenticated_timeout(&node);
    assert!(node.engine.process_authenticated_message(message).is_err());
    assert!(node.engine.restore_corruption().is_some());
    assert!(node.journal.calls().contains(&"corruption:31".to_string()));
    let message = authenticated_timeout(&node);
    assert!(node.engine.process_authenticated_message(message).is_err());
    assert!(node.engine.check_signing_profile().is_err());
    assert!(node.engine.announce_timeout().is_err());
    assert!(node.engine.revisit_standing_proposal().is_err());
    assert!(node.engine.enter_live(false).is_err());
    assert!(node.engine.enter_live_at_start(false).is_err());
    let qc = commit_qc_p(29, &node.sks, h2_v4(), B256::ZERO);
    assert!(node.engine.adopt_verified_qc(&qc).is_err());
    assert!(node.engine.adopt_view_report_qc(&qc).is_err());
    assert!(node.engine.enter_on_view_cert_qc(&qc).is_err());
    assert!(node.engine.adopt_view_report_floor(40).is_err());
    let signs = super::own_signature::Signs::Timeout(32);
    assert!(node.engine.sign_consensus_message(signs, b"any").is_err());
    assert!(
        node.engine
            .sign_view_report(32, B256::ZERO, B256::ZERO)
            .is_none()
    );
    assert!(node.journal.signed().is_empty(), "nothing signed");
    assert!(
        !node.drain().iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(_) | EngineOutput::SendToValidator(..)
        )),
        "nothing sent"
    );
}

/// PR #170 second review N2: the same path verifies a lock whose set became
/// known and clears its mark (case 1, the set carried into epoch 1).
#[test]
fn am50_the_main_message_path_clears_a_verified_mark() {
    let mut node = Node::restored_with(0, BOUNDARY, h2_v4(), |vs| {
        EpochManager::with_epoch_length(vs, 30)
    });
    assert_eq!(node.restart().unwrap().unverified_lock, Some(31));
    let message = authenticated_timeout(&node);
    let _ = node.engine.process_authenticated_message(message);
    assert_eq!(node.engine.unverified_lock_view(), None);
    assert!(node.engine.restore_corruption().is_none());
}

/// PR #170 second review N3: the start bookkeeping read before the marking
/// does not keep a marked lock. It is not the best entry certificate (not
/// offered), it does not back view reports (lvv 31 is backed only by L's
/// entry, 32), and once it verifies it is held again.
#[test]
fn am50_a_marked_lock_is_no_entry_certificate_and_backs_no_view_report() {
    let r = Restored {
        lvv: 31,
        ..BOUNDARY
    };
    let mut node = native_epoch_boundary(r, 0);
    assert!(
        node.engine.view_reports_backed(),
        "before the restart, L counts"
    );
    let restart = node.restart().unwrap();
    assert_eq!(restart.unverified_lock, Some(31));
    match node.engine.best_entry_certificate() {
        Some(EntryCertificate::Qc(qc)) => {
            assert_eq!(qc.view, 29, "the committed QC, not the marked lock")
        }
        other => panic!("{other:?}"),
    }
    assert!(
        !node.engine.view_reports_backed(),
        "only the marked L backs 31"
    );
    // Verified (epoch 1 entered, the set carried forward): held again.
    let _ = node
        .engine
        .process_event(ConsensusEvent::BlockRefused(B256::repeat_byte(1)));
    assert_eq!(node.engine.unverified_lock_view(), None);
    match node.engine.best_entry_certificate() {
        Some(EntryCertificate::Qc(qc)) => assert_eq!(qc.view, 31),
        other => panic!("{other:?}"),
    }
    assert!(node.engine.view_reports_backed());
}
