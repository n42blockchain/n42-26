//! AM48 1.5b: the view a restarted node enters (`AM48-FINAL-lock-below-view.md`
//! sections 1.5b, 1.6 and 4; n42-52, 2026-12-09), amended by AM50
//! (`AM50-FINAL-unverifiable-lock-restore.md`, sha256
//! a5fa0323db1efdea87fd799b790a24cd6ed31f412794aa85ad6b494b12a7f816).
//!
//! ```text
//! restart view = max(persisted V, L.view + 1 if L.view > V, C.view + 1 if C.view > V,
//!                    the highest journalled entry view, lvv, lcvv, tv)
//! ```
//!
//! - The watermarks and the entry record count as read: a node that signed in
//!   a view, or journalled its entry into it, does not restart below it.
//! - L (the lock, the higher of the snapshot's and `locked_qc.bin`) and C (the
//!   last committed QC) are checked only when they would move the view
//!   (gov5's point 3), against the validator set governing their view under
//!   this node's signing profile, in either domain. One at or below the view
//!   is never checked. n42-26 refuses a snapshot with `C.view > L.view` or a
//!   snapshot lock above its view at load, so C > V does not reach the
//!   engine from the node (C is in the snapshot only); the engine applies the
//!   rule anyway.
//! - Checked and verified: the repair. The QC is journalled as the entry
//!   record before the view moves (F8, section 4), the view is its view + 1
//!   and the back-off count `c` resets (1.6).
//! - Checked and FAILED (AM50 item 6 as amended by AM50 1c, FINAL sha256
//!   d97cc5d8fd9418bae8b75da33b19efe28d23f0428a46719044595c39440ee309):
//!   the start is refused (corruption tripwire, fail closed) only when every
//!   input is authoritative: a bitmap that does not fit a set known EXACTLY
//!   (fixed membership, restored, staged or settled from a committed
//!   change; not carried forward), or a failed signature under such a set
//!   under H2-v4 or gov5 legacy, or on native with a changes hash from a
//!   verified Decide. A mismatch against a carried set or a proposal's
//!   changes hash cannot be checked (marked, no refusal, no marker).
//! - Cannot be CHECKED from restored state (AM50 item 1): the set of the
//!   QC's view is not known or staged (a native chain's next epoch), or, on
//!   native, the signature verifies in neither the prepare nor the
//!   zero-hash commit domain with a well-formed bitmap (a commit QC over
//!   validator changes signs a changes hash that is not restored).
//!   - L (items 2-4): the node enters L.view + 1 like the repair (entry
//!     journalled first, `c` reset, nothing signed) and KEEPS L as its lock,
//!     marked "unverified at restore": never trusted as held or verified,
//!     never offered, never a proposal's justify; the own Timeout may carry
//!     it (receivers verify).
//!   - C (item 7a): does not set the view; marked the same way.
//!   - A WARN with the reason and a counter (item 5). The mark is re-checked
//!     (item 3a) with the same lookup before and after every engine entry
//!     the orchestrator calls (`process_event`, `on_timeout`, the
//!     authenticated message path, the AM42 entries, the view-cert TC and
//!     the adoption paths): once the set is known (an epoch staged or
//!     entered), or on native once the changes-hash cache holds an entry for
//!     the QC's block. Verified: the mark is cleared. FAILED: the engine
//!     writes a durable restore-corruption marker through the vote-log sink
//!     (the next start refuses until an operator clears it), latches the
//!     corruption, refuses every later entry and every signature
//!     (`sign_consensus_message`, `check_signing_profile`), and the
//!     orchestrator stops the node with an ERROR.
//!   - Not reachable under fixed membership (item 7, Profile 1): the set
//!     lookup never returns unknown and the H2-v4 commit domain is zero.
//! - An entry set by a watermark or by the entry record keeps `c`; at a tie
//!   the watermark or the record wins, so `c` is kept and nothing is checked.
//! - Entering signs nothing. The restart view's timer is the AM46a restart
//!   arm.
//!
//! This replaces the pin's rule of restarting at the snapshot view
//! (`restart_entry_view` in the node binary, N26 N2). No format changes.

use alloy_primitives::B256;
use n42_primitives::consensus::{QuorumCertificate, ViewNumber};

use super::quorum::ConsensusSigningProfile;
use super::state_machine::ConsensusEngine;
use super::view_entry::EntryCertificate;
use crate::error::{ConsensusError, ConsensusResult};
use crate::vote_log::{DurableLockExt, RestoredLockExt};

/// The log line of a certificate kept at the restore that fails its check later.
pub const RESTORED_QC_FAILED: &str = "FAILS its check now (corruption); the node stops";
/// The log line of a stop for that reason which the next start would not know of.
pub const RESTORE_MARKER_UNWRITTEN: &str = "the restore-corruption marker could not be written";

/// What set the restart view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartViewSource {
    /// The persisted view: nothing above it.
    Persisted,
    /// A vote-log watermark (lvv, lcvv or tv); `c` kept.
    Watermark,
    /// The journalled entry record; `c` kept.
    EntryRecord,
    /// The re-verified lock or last committed QC (the 1.5b repair); `c` reset.
    Certificate,
    /// AM50 item 2: the lock, which cannot be checked from restored state,
    /// kept and marked unverified; `c` reset.
    UnverifiedLock,
}

/// The outcome of [`ConsensusEngine::restore_restart_view`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartView {
    /// The view the node was restored in (the snapshot's).
    pub persisted: ViewNumber,
    /// The view it entered.
    pub view: ViewNumber,
    pub source: RestartViewSource,
    /// AM50: the lock's view when it is marked unverified at restore.
    pub unverified_lock: Option<ViewNumber>,
    /// AM50 item 7a: the last committed QC's view when it is marked
    /// unverified at restore.
    pub unverified_committed: Option<ViewNumber>,
}

/// AM50: the restored certificates not checked yet, and the corruption
/// latch of a re-check that failed.
#[derive(Debug, Default)]
pub(crate) struct UnverifiedAtRestore {
    lock: Option<QuorumCertificate>,
    committed: Option<QuorumCertificate>,
    /// `(qc view, reason)` of the failed re-check.
    corruption: Option<(ViewNumber, String)>,
    /// AM50 1b: the durable lock record read at start (`locked_qc.bin`)
    /// and its extension, until the restart view consumes it.
    record: Option<(QuorumCertificate, RestoredLockExt)>,
    /// AM50 1b source (b): the changes hash persisted in the same record as
    /// this lock (authoritative for exactly this QC, 1c (ii)).
    lock_changes: Option<(QuorumCertificate, B256)>,
    /// n42-52's condition 5: the lock's extension was unreadable, so a
    /// check of this lock never FAILS.
    lock_never_fails: Option<QuorumCertificate>,
    /// The record's extension marked the lock unverified (read by the
    /// Profile-1 start guard, which ignores the other fields).
    record_marked: bool,
    /// The restored lock, in memory and on disk, whose signature did not verify
    /// at this start, whatever its view: no evidence for the committed-head rule.
    head_rule_unchecked: Vec<QuorumCertificate>,
}

/// The result of checking a restored QC from the state at hand.
enum Checked {
    Verified,
    /// AM50 item 1: the data to check it is not there.
    Uncheckable(String),
    /// Checked and failed.
    Failed(ConsensusError),
}

/// Restored terms in the order 1.5b takes them.
#[derive(Clone, Copy, Debug)]
enum Term {
    Lock,
    Committed,
}

impl Term {
    fn name(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::Committed => "committed",
        }
    }
}

impl ConsensusEngine {
    /// AM48 1.5b at start: moves the restored engine to its restart view.
    ///
    /// Call once, after the engine holds its recovered lock, committed QC,
    /// vote watermarks (with the E7a timeout floor), timeout count and entry
    /// record, and after the signing profile is set (the check uses it),
    /// before the engine processes its first event.
    ///
    /// `Err` refuses the start: a lock or committed QC above the view that
    /// is checked and FAILS (AM50 item 6), or a failed entry write or a full
    /// output channel (the view does not move; nothing is adopted). A QC
    /// that cannot be checked does not refuse (AM50, module docs).
    pub fn restore_restart_view(&mut self) -> ConsensusResult<RestartView> {
        let persisted = self.round_state.current_view();
        let watermark = self
            .round_state
            .last_voted_view()
            .max(self.round_state.last_commit_voted_view())
            .max(self.round_state.last_timeout_view());
        let entry = self.durable_entry_enter();

        let (mut view, mut source) = (persisted, RestartViewSource::Persisted);
        if watermark > view {
            (view, source) = (watermark, RestartViewSource::Watermark);
        }
        if entry > view {
            (view, source) = (entry, RestartViewSource::EntryRecord);
        }

        // L or C above the persisted view, checked only when it moves the
        // view past what the journals already give.
        let lock = self.round_state.locked_qc().clone();
        let committed = self.round_state.last_committed_qc().clone();
        // AM50 1b, D2, LOW-D: the extension of the durable lock record, when
        // the restored lock is that record's QC (native only; Profile 1 and
        // the other profiles ignore it, the Profile-1 guard excepted).
        let recheck_lock = self.apply_restored_lock_record(&lock);
        self.check_restored_locks_for_head_rule();
        let mut entry_qc: Option<QuorumCertificate> = None;
        let mut unverified_lock = None;
        let mut unverified_committed = None;
        for (term, qc) in [(Term::Lock, &lock), (Term::Committed, &committed)] {
            if qc.view <= persisted || qc.view.saturating_add(1) <= view {
                continue;
            }
            match self.check_restored_qc(qc) {
                Checked::Verified => {
                    view = qc.view.saturating_add(1);
                    source = RestartViewSource::Certificate;
                    entry_qc = Some(qc.clone());
                }
                Checked::Uncheckable(reason) => {
                    tracing::warn!(
                        target: "n42::cl::engine",
                        term = term.name(),
                        qc_view = qc.view,
                        block_hash = %qc.block_hash,
                        persisted,
                        journal_view = view,
                        %reason,
                        "AM50: a restored QC above the persisted view cannot be checked from restored state; kept and marked unverified at restore"
                    );
                    metrics::counter!("n42_am50_unverified_at_restore_total", "term" => term.name())
                        .increment(1);
                    match term {
                        // Items 2-3: the lock sets the view and stays the lock.
                        Term::Lock => {
                            view = qc.view.saturating_add(1);
                            source = RestartViewSource::UnverifiedLock;
                            entry_qc = Some(qc.clone());
                            unverified_lock = Some(qc.clone());
                        }
                        // Item 7a: C does not set the view.
                        Term::Committed => unverified_committed = Some(qc.clone()),
                    }
                }
                Checked::Failed(error) => return Err(Self::refuse_restored_qc(qc, error)),
            }
        }
        // A marked record whose lock verified above: the cleared mark is
        // durable first (condition 4), else the lock stays marked.
        if recheck_lock
            && unverified_lock.is_none()
            && entry_qc.as_ref() == Some(&lock)
            && let Err(error) = self.persist_lock_mark(&lock, false)
        {
            tracing::warn!(target: "n42::cl::engine", qc_view = lock.view, %error,
                "AM50 D2: the lock verifies but its cleared mark could not be written; kept marked");
            unverified_lock = Some(lock.clone());
        }
        // D2: a lock the record marked unverified (or whose extension is
        // unreadable) at or below the journals' view is checked as well:
        // verified → the mark is cleared durably; otherwise it stays marked.
        if recheck_lock && unverified_lock.is_none() && entry_qc.as_ref() != Some(&lock) {
            match self.check_restored_qc(&lock) {
                Checked::Verified => self.persist_lock_mark(&lock, false).unwrap_or_else(|error| {
                    // Condition 4: not cleared unless durable; still marked.
                    tracing::warn!(target: "n42::cl::engine", qc_view = lock.view, %error,
                        "AM50 D2: the lock verifies but its cleared mark could not be written; kept marked");
                    unverified_lock = Some(lock.clone());
                }),
                Checked::Uncheckable(reason) => {
                    tracing::warn!(target: "n42::cl::engine", qc_view = lock.view, %reason,
                        "AM50 D2: the lock record is marked unverified at restore and still cannot be checked; kept marked");
                    metrics::counter!("n42_am50_unverified_at_restore_total", "term" => "lock")
                        .increment(1);
                    unverified_lock = Some(lock.clone());
                }
                Checked::Failed(error) => return Err(Self::refuse_restored_qc(&lock, error)),
            }
        }

        // Marked before the entry write and the view move, so neither holds
        // the marked QCs (second review N3).
        self.unverified_at_restore.lock = unverified_lock.clone();
        self.unverified_at_restore.committed = unverified_committed.clone();
        // n42-52's condition 3: the mark is durable FIRST (a failed write
        // refuses the start), then the entry of L.view + 1 is journalled.
        if let Some(qc) = unverified_lock.as_ref() {
            self.persist_lock_mark(qc, true)?;
        }
        if view > persisted {
            let advance = self.reserve_view_advance(view, false)?;
            if let Some(qc) = entry_qc.as_ref() {
                // F8: the QC that sets the view is the durable entry record
                // before the view moves; a failed write moves nothing.
                self.journal_view_entry(EntryCertificate::Qc(qc.clone()))?;
                self.round_state.reset_consecutive_timeouts();
            }
            self.finish_view_advance(view, advance);
            // AM46a: the restarted view's timer is the restart arm, also
            // when the journals moved the view.
            self.arm_restart_timer(view);
            tracing::warn!(
                target: "n42::cl::engine",
                persisted,
                restart_view = view,
                ?source,
                lock_view = lock.view,
                committed_view = committed.view,
                last_voted_view = self.round_state.last_voted_view(),
                last_commit_voted_view = self.round_state.last_commit_voted_view(),
                timeout_view = self.round_state.last_timeout_view(),
                entry_enter = entry,
                consecutive_timeouts = self.round_state.consecutive_timeouts(),
                unverified_lock = unverified_lock.as_ref().map(|qc| qc.view),
                unverified_committed = unverified_committed.as_ref().map(|qc| qc.view),
                "AM48 1.5b: restarting above the persisted view"
            );
        }
        let result = RestartView {
            persisted,
            view,
            source,
            unverified_lock: unverified_lock.as_ref().map(|qc| qc.view),
            unverified_committed: unverified_committed.as_ref().map(|qc| qc.view),
        };
        // N3: the start bookkeeping held the marked QCs before they were
        // marked; drop them from it.
        self.exclude_unverified_from_view_entry();
        self.withhold_restored_certificate();
        Ok(result)
    }

    /// AM50 1b: hands the engine the durable lock record read at start
    /// (`locked_qc.bin`: its QC and extension). Call before
    /// [`Self::restore_restart_view`], which applies it when the restored
    /// lock is this QC.
    pub fn restore_durable_lock_record(&mut self, qc: QuorumCertificate, ext: RestoredLockExt) {
        self.unverified_at_restore.record_marked =
            matches!(ext, RestoredLockExt::Present(e) if e.unverified_at_restore);
        self.unverified_at_restore.record = Some((qc, ext));
    }

    /// A start that has a durable lock (`locked_qc.bin`) but no consensus
    /// snapshot keeps that lock: this key may have relied on it. Call on a
    /// fresh engine before [`Self::restore_restart_view`], which verifies the
    /// lock and enters the view after it. The genesis QC changes nothing.
    pub fn restore_lock_without_snapshot(&mut self, qc: QuorumCertificate, ext: RestoredLockExt) {
        if qc.view == 0 {
            return;
        }
        self.round_state.update_locked_qc(&qc);
        self.durable_locked_qc = qc.clone();
        self.restore_durable_lock_record(qc, ext);
    }

    /// Whether the durable lock record read at start marks its lock
    /// unverified at restore, whatever the profile (n42-52's condition 1:
    /// the Profile-1 start guard refuses on it).
    pub fn restored_lock_record_marked(&self) -> bool {
        self.unverified_at_restore.record_marked
    }

    /// Applies the record's extension to the restored lock `lock` (native
    /// only). Returns whether the lock must be checked even at or below the
    /// journals' view (marked, or an unreadable extension).
    fn apply_restored_lock_record(&mut self, lock: &QuorumCertificate) -> bool {
        let Some((qc, ext)) = self.unverified_at_restore.record.take() else {
            return false;
        };
        if self.signing_profile != ConsensusSigningProfile::Native || &qc != lock || lock.view == 0
        {
            return false;
        }
        match ext {
            RestoredLockExt::Absent => false,
            RestoredLockExt::Present(ext) => {
                if let Some(changes) = ext.changes_hash {
                    self.unverified_at_restore.lock_changes = Some((qc.clone(), changes));
                }
                if ext.epoch_carried {
                    let epoch = self.epoch_manager.epoch_for_view(qc.view);
                    self.epoch_manager.note_carried_epoch(epoch);
                }
                if ext.never_fails {
                    self.unverified_at_restore.lock_never_fails = Some(qc);
                }
                ext.unverified_at_restore || ext.never_fails
            }
            RestoredLockExt::Unreadable => {
                tracing::warn!(target: "n42::cl::engine", qc_view = qc.view, block_hash = %qc.block_hash,
                    "AM50: the durable lock's extension is unreadable (unknown version or damaged); the lock is restored unverified, with no changes hash, and never FAILS");
                self.unverified_at_restore.lock_never_fails = Some(qc);
                true
            }
        }
    }

    /// AM50 1b: the extension written beside `qc` as the durable lock: on
    /// native only (`None` elsewhere: the plain record, byte for byte).
    pub(super) fn durable_lock_ext(&self, qc: &QuorumCertificate) -> Option<DurableLockExt> {
        if self.signing_profile != ConsensusSigningProfile::Native {
            return None;
        }
        Some(DurableLockExt {
            changes_hash: self.persistable_changes_hash(qc),
            unverified_at_restore: self.unverified_at_restore.lock.as_ref() == Some(qc),
            epoch_carried: self
                .epoch_manager
                .exact_validator_set_for_view(qc.view)
                .is_none(),
            // Condition 5 is kept across restarts (#172 review MEDIUM-1).
            never_fails: self.unverified_at_restore.lock_never_fails.as_ref() == Some(qc),
        })
    }

    /// The changes hash written with `qc` (#172 review LOW-1): a restart
    /// treats it as authoritative (1c (ii)), so a wrong one would FAIL an
    /// honest node. The record's own hash for this exact QC is kept as read;
    /// a hash from `decided_changes_hashes` is written only when `qc`
    /// verifies under it (which binds it to `qc`'s view and block), so a
    /// prepare-domain lock or a mismatched entry stores none.
    fn persistable_changes_hash(&self, qc: &QuorumCertificate) -> Option<B256> {
        if let Some((record, changes)) = self.unverified_at_restore.lock_changes.as_ref()
            && record == qc
        {
            return Some(*changes);
        }
        let changes = *self.decided_changes_hashes.get(&qc.block_hash)?;
        let set = self.epoch_manager.known_validator_set_for_view(qc.view)?;
        super::quorum::verify_commit_qc_with_profile(qc, set, &changes, self.signing_profile)
            .ok()
            .map(|()| changes)
    }

    /// AM50 1c (ii): the changes hash of `qc`'s block from an authoritative
    /// source: a verified Decide or this node's own CommitQC
    /// (`decided_changes_hashes`), or the hash persisted in the same record
    /// as this exact lock (1b source (b)).
    ///
    /// The hash bound to this exact QC (the record's) comes first: the
    /// decided map is keyed by block hash only, so an entry for the same
    /// block from another CommitQC must not override it (#172 follow-up).
    fn authoritative_changes_hash(&self, qc: &QuorumCertificate) -> Option<B256> {
        match self.unverified_at_restore.lock_changes.as_ref() {
            Some((record, changes)) if record == qc => Some(*changes),
            _ => self.decided_changes_hashes.get(&qc.block_hash).copied(),
        }
    }

    /// Rewrites the durable lock record of `qc` with the mark set or
    /// cleared (native only; atomic in the vote-log sink). Only `qc` that
    /// is this node's durable lock is rewritten: never a lower lock.
    fn persist_lock_mark(&mut self, qc: &QuorumCertificate, marked: bool) -> ConsensusResult<()> {
        if self.signing_profile != ConsensusSigningProfile::Native || qc != &self.durable_locked_qc
        {
            return Ok(());
        }
        let mut ext = self.durable_lock_ext(qc).unwrap_or_default();
        ext.unverified_at_restore = marked;
        self.vote_log.record_lock_ext(qc, Some(&ext))
    }

    /// AM50 items 3 and 7a: whether `qc` is the lock or the last committed
    /// QC this node restored and has not verified since. Such a QC is never
    /// treated as held or verified, and never offered to other nodes.
    pub fn unverified_at_restore(&self, qc: &QuorumCertificate) -> bool {
        let marks = &self.unverified_at_restore;
        marks.lock.as_ref() == Some(qc) || marks.committed.as_ref() == Some(qc)
    }

    /// Checks the restored lock, in memory and on disk, for the committed-head
    /// rule. The lock itself stays as it is.
    fn check_restored_locks_for_head_rule(&mut self) {
        if !self.committed_head.enforced() {
            return;
        }
        let mut locks = vec![self.round_state.locked_qc().clone()];
        if self.durable_locked_qc != locks[0] {
            locks.push(self.durable_locked_qc.clone());
        }
        for lock in locks.into_iter().filter(|lock| lock.view > 0) {
            let reason = match self.check_restored_qc(&lock) {
                Checked::Verified => continue,
                Checked::Uncheckable(reason) => reason,
                Checked::Failed(error) => error.to_string(),
            };
            tracing::error!(
                target: "n42::cl::committed_head",
                view = lock.view,
                block_hash = %lock.block_hash,
                %reason,
                "the restored lock does not verify: votes and proposals wait while it is the \
                 lock, and nothing is concluded from it"
            );
            self.unverified_at_restore.head_rule_unchecked.push(lock);
        }
    }

    /// Whether `qc` verifies in either domain, checked anew.
    pub(super) fn restored_qc_verifies(&self, qc: &QuorumCertificate) -> bool {
        matches!(self.check_restored_qc(qc), Checked::Verified)
    }

    /// Whether the committed-head rule may use `lock` as a verified certificate.
    pub(super) fn lock_is_checked(&self, lock: &QuorumCertificate) -> bool {
        !self.unverified_at_restore(lock)
            && !self
                .unverified_at_restore
                .head_rule_unchecked
                .contains(lock)
    }

    /// AM50 item 4: the view of the lock while it is unverified at restore
    /// (no proposal is made until it is verified).
    pub fn unverified_lock_view(&self) -> Option<ViewNumber> {
        self.unverified_at_restore.lock.as_ref().map(|qc| qc.view)
    }

    /// AM50 item 7a: the view of the last committed QC while it is
    /// unverified at restore.
    pub fn unverified_committed_view(&self) -> Option<ViewNumber> {
        self.unverified_at_restore
            .committed
            .as_ref()
            .map(|qc| qc.view)
    }

    /// AM50 item 3: the error that stops the node, once a restored QC
    /// failed its later check (corruption). Every event is refused from then
    /// on.
    pub fn restore_corruption(&self) -> Option<ConsensusError> {
        self.unverified_at_restore
            .corruption
            .as_ref()
            .map(|(view, reason)| ConsensusError::InvalidQC {
                view: *view,
                reason: reason.clone(),
            })
    }

    /// AM50 item 3a: re-checks a QC unverified at restore with the same
    /// lookup as the restore path. Verified: the mark is cleared. Still
    /// uncheckable: kept. FAILED: the corruption latch is set and `Err` is
    /// returned (now and for every later call). A mark whose QC is no longer
    /// the lock (or the last committed QC) is dropped: it was superseded by
    /// a certificate this node verified.
    pub(super) fn recheck_unverified_at_restore(&mut self) -> ConsensusResult<()> {
        if let Some(error) = self.restore_corruption() {
            return Err(error);
        }
        for term in [Term::Lock, Term::Committed] {
            let (held, marked) = match term {
                Term::Lock => (
                    self.round_state.locked_qc(),
                    self.unverified_at_restore.lock.as_ref(),
                ),
                Term::Committed => (
                    self.round_state.last_committed_qc(),
                    self.unverified_at_restore.committed.as_ref(),
                ),
            };
            let Some(qc) = marked else { continue };
            let qc = qc.clone();
            let outcome = if held != &qc {
                tracing::info!(target: "n42::cl::engine", term = term.name(), qc_view = qc.view,
                    "AM50: superseded by a verified certificate; the unverified-at-restore mark is dropped");
                Some(true)
            } else {
                match self.check_restored_qc(&qc) {
                    Checked::Verified
                        if matches!(term, Term::Lock)
                            && self.persist_lock_mark(&qc, false).is_err() =>
                    {
                        // Condition 4: the cleared mark is durable before
                        // the lock is used as held; retried next time.
                        tracing::warn!(target: "n42::cl::engine", qc_view = qc.view,
                            "AM50: the lock verifies but its cleared mark could not be written; kept marked");
                        None
                    }
                    Checked::Verified => {
                        tracing::info!(target: "n42::cl::engine", term = term.name(), qc_view = qc.view,
                            block_hash = %qc.block_hash,
                            "AM50: a QC unverified at restore verifies now; the mark is cleared");
                        metrics::counter!("n42_am50_reverified_total", "term" => term.name())
                            .increment(1);
                        Some(true)
                    }
                    Checked::Uncheckable(_) => None,
                    Checked::Failed(error) => {
                        tracing::error!(target: "n42::cl::engine", term = term.name(), qc_view = qc.view,
                            block_hash = %qc.block_hash, %error,
                            "AM50: a QC kept unverified at restore {RESTORED_QC_FAILED}");
                        metrics::counter!("n42_am50_restore_corruption_total", "term" => term.name())
                            .increment(1);
                        let reason = format!(
                            "AM50: the {} QC kept unverified at restore fails its check (corruption): {error}",
                            term.name()
                        );
                        // Second review LOW-A: the start refusal outlives
                        // this process. The marker is durable (file and
                        // directory synced) before the error is returned; a
                        // failed write still stops the node, but the next
                        // start will not refuse.
                        if let Err(write_error) =
                            self.vote_log.record_restore_corruption(qc.view, &reason)
                        {
                            tracing::error!(target: "n42::cl::engine", term = term.name(), qc_view = qc.view,
                                %write_error,
                                "AM50: {RESTORE_MARKER_UNWRITTEN}; the node stops, but the NEXT START WILL NOT REFUSE: do not restart this node before its consensus state is repaired");
                        }
                        self.unverified_at_restore.corruption = Some((qc.view, reason));
                        return Err(self.restore_corruption().expect("latched"));
                    }
                }
            };
            if outcome == Some(true) {
                match term {
                    Term::Lock => {
                        self.unverified_at_restore.lock = None;
                        self.unverified_at_restore
                            .head_rule_unchecked
                            .retain(|lock| lock != &qc);
                    }
                    Term::Committed => self.unverified_at_restore.committed = None,
                }
                // Verified: held again (an entry certificate).
                self.offer_held_certificates();
            }
        }
        Ok(())
    }

    /// Second review N2: runs `entry` between two AM50 re-checks, as
    /// `process_event` does, for the engine entry points the orchestrator
    /// calls outside `process_event` (the authenticated message path, the
    /// AM42 entries, the `/rpc/view_cert/1` TC and the adoption paths). A
    /// latched corruption refuses before `entry` runs.
    pub(super) fn with_restore_recheck<T>(
        &mut self,
        entry: impl FnOnce(&mut Self) -> ConsensusResult<T>,
    ) -> ConsensusResult<T> {
        self.recheck_unverified_at_restore()?;
        let result = entry(self);
        self.recheck_unverified_at_restore()?;
        self.commit_late();
        self.try_end_abstention();
        result
    }

    /// Second review N2: every consensus signature (Proposal, Vote,
    /// CommitVote, Timeout, NewView) is made here, so none is made once a
    /// restored QC failed its later check, whichever entry point reached
    /// the signing code.
    pub(super) fn sign_consensus_message(
        &mut self,
        signs: super::own_signature::Signs,
        message: &[u8],
    ) -> ConsensusResult<n42_primitives::BlsSignature> {
        if let Some(error) = self.restore_corruption() {
            return Err(error);
        }
        if self.vote_log.signing_closed() {
            return Err(ConsensusError::VoteLogFsync(
                "this node is about to end and signs nothing".to_string(),
            ));
        }
        // Ruling 52 (h). The callers don't come here while abstaining; only a
        // view report is signed elsewhere, with the same check.
        if self.round_state.abstaining() {
            return Err(ConsensusError::VoteLogFsync(
                "this node abstains and signs nothing".to_string(),
            ));
        }
        // The callers that must not fail skip the signature (`signs_nothing`).
        if self.committed_head.diverged() {
            return Err(ConsensusError::VoteLogFsync(
                "a fork was found: this node signs nothing until an operator lifts it".to_string(),
            ));
        }
        let signature = self.signing_profile.sign(&self.secret_key, message);
        self.signed_messages.log(signs, message);
        Ok(signature)
    }

    /// Checks a restored QC from the state at hand: its signature against
    /// the validator set governing its view, under this node's signing
    /// profile, in the prepare domain, then in the commit domain with the
    /// zero changes hash, then (native only) with the changes hash cached
    /// for its block, if any. The lookup is shared by the restore path and
    /// the re-check (AM50 item 3a).
    fn check_restored_qc(&self, qc: &QuorumCertificate) -> Checked {
        match self.check_restored_qc_inputs(qc) {
            // Condition 5: an unreadable extension never lets the lock FAIL.
            Checked::Failed(error)
                if self.unverified_at_restore.lock_never_fails.as_ref() == Some(qc) =>
            {
                Checked::Uncheckable(format!(
                    "the durable lock's extension is unreadable, so a mismatch is not authoritative: {error}"
                ))
            }
            checked => checked,
        }
    }

    fn check_restored_qc_inputs(&self, qc: &QuorumCertificate) -> Checked {
        let Some(set) = self.epoch_manager.known_validator_set_for_view(qc.view) else {
            return Checked::Uncheckable(
                "the validator set of the certificate's view is not known or staged".into(),
            );
        };
        // AM50 1c (FINAL sha256
        // d97cc5d8fd9418bae8b75da33b19efe28d23f0428a46719044595c39440ee309):
        // FAILED only when every input is authoritative. (i) the set is
        // known exactly (not carried forward across a boundary); (ii) a
        // changes hash comes from a verified Decide or this node's own
        // CommitQC, or is the hash persisted with L (AM50 1b source (b); the
        // journalled-block recompute, source (a), is not available on
        // n42-26: neither the payload nor the block hash commits to the
        // native validator changes);
        // (iii) the QC is the node's own durable record (the restored lock
        // and committed QC are). Otherwise a mismatch cannot be checked.
        let exact = self
            .epoch_manager
            .exact_validator_set_for_view(qc.view)
            .is_some();
        let fail_or_uncheckable = |error: ConsensusError, what: &str| {
            if exact {
                Checked::Failed(error)
            } else {
                Checked::Uncheckable(format!(
                    "{what} under a validator set carried forward across an epoch boundary (not known exactly, AM50 1c): {error}"
                ))
            }
        };
        if let Err(error) = super::quorum::qc_signers_well_formed(qc, set) {
            return fail_or_uncheckable(error, "the bitmap does not fit");
        }
        let zero = super::quorum::verify_qc_any_domain_with_profile(
            qc,
            set,
            &B256::ZERO,
            self.signing_profile,
        );
        let error = match zero {
            Ok(()) => return Checked::Verified,
            Err(error) if self.signing_profile != ConsensusSigningProfile::Native => {
                return fail_or_uncheckable(error, "the signature fails");
            }
            Err(error) => error,
        };
        // Native: a commit QC over validator changes signs a changes hash.
        // (ii) Only an authoritative hash for this block (a VERIFIED Decide,
        // this node's own CommitQC, or the hash persisted with L) counts
        // (#170 Delta 2, HIGH-2).
        if let Some(changes) = self.authoritative_changes_hash(qc) {
            if changes == B256::ZERO {
                return fail_or_uncheckable(error, "the signature fails");
            }
            return match super::quorum::verify_commit_qc_with_profile(
                qc,
                set,
                &changes,
                self.signing_profile,
            ) {
                Ok(()) => Checked::Verified,
                Err(error) => {
                    fail_or_uncheckable(error, "the signature fails with the decided changes hash")
                }
            };
        }
        // A hash from a proposal (an imported one, or this node's own)
        // verifies the QC when it matches; a mismatch is no proof of
        // corruption (a Byzantine leader can send forged changes for L's
        // block with a valid signature): the QC stays uncheckable, marked.
        match self.pending_changes_hashes.get(&qc.block_hash).copied() {
            Some(changes)
                if changes != B256::ZERO
                    && super::quorum::verify_commit_qc_with_profile(
                        qc,
                        set,
                        &changes,
                        self.signing_profile,
                    )
                    .is_ok() =>
            {
                Checked::Verified
            }
            Some(_) => Checked::Uncheckable(
                "native: the changes hash a proposal gave for the certificate's block does not verify it; a proposal's changes are not authoritative (AM50 1c (ii))"
                    .into(),
            ),
            None => Checked::Uncheckable(
                "native: the signature verifies in neither the prepare domain nor the zero-changes commit domain; a commit QC over validator changes signs a changes hash that is not restored"
                    .into(),
            ),
        }
    }

    fn refuse_restored_qc(qc: &QuorumCertificate, error: ConsensusError) -> ConsensusError {
        tracing::error!(
            target: "n42::cl::engine",
            qc_view = qc.view,
            block_hash = %qc.block_hash,
            %error,
            "AM48 1.5b: a restored QC above the persisted view does not verify; refusing to start"
        );
        ConsensusError::InvalidQC {
            view: qc.view,
            reason: format!(
                "AM48 1.5b: restored QC above the persisted view does not re-verify: {error}"
            ),
        }
    }
}
