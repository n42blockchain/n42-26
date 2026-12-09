//! AM48 1.5b: the view a restarted node enters (`AM48-FINAL-lock-below-view.md`
//! sections 1.5b, 1.6 and 4; n42-52, 2026-12-09).
//!
//! ```text
//! restart view = max(persisted V, L.view + 1 if L.view > V, C.view + 1 if C.view > V,
//!                    the highest journalled entry view, lvv, lcvv, tv)
//! ```
//!
//! - The watermarks and the entry record count as read: a node that signed in
//!   a view, or journalled its entry into it, does not restart below it.
//! - L (the lock, the higher of the snapshot's and `locked_qc.bin`) and C (the
//!   last committed QC) count only after re-verification against the
//!   validator set governing their view, and only when they would move the
//!   view (gov5's point 3): a record that does not verify refuses the start
//!   (corruption tripwire, fail closed); one at or below the view is never
//!   re-verified. n42-26 refuses a snapshot with `C.view > L.view` at load,
//!   so C is covered by L in practice; the C term is applied anyway.
//! - The repair journals its QC as the entry record before the view moves
//!   (F8, section 4), takes the view to `max(L.view, C.view) + 1` and resets
//!   the back-off count `c` (1.6). An entry set by a watermark or by the entry
//!   record keeps `c`; at a tie the watermark or the record wins, so `c` is
//!   kept and nothing is re-verified.
//! - Entering signs nothing. The restart view's timer is the AM46a restart
//!   arm.
//!
//! This replaces the pin's rule of restarting at the snapshot view
//! (`restart_entry_view` in the node binary, N26 N2). No format changes.

use alloy_primitives::B256;
use n42_primitives::consensus::{QuorumCertificate, ViewNumber};

use super::state_machine::ConsensusEngine;
use super::view_entry::EntryCertificate;
use crate::error::{ConsensusError, ConsensusResult};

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
}

/// The outcome of [`ConsensusEngine::restore_restart_view`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartView {
    /// The view the node was restored in (the snapshot's).
    pub persisted: ViewNumber,
    /// The view it entered.
    pub view: ViewNumber,
    pub source: RestartViewSource,
}

impl ConsensusEngine {
    /// AM48 1.5b at start: moves the restored engine to its restart view.
    ///
    /// Call once, after the engine holds its recovered lock, committed QC,
    /// vote watermarks (with the E7a timeout floor), timeout count and entry
    /// record, and after the signing profile is set (the repair re-verifies a
    /// QC under it), before the engine processes its first event.
    ///
    /// `Err` refuses the start: a lock or committed QC above the view that
    /// does not verify (the tripwire), or a failed entry write or a full
    /// output channel (the view does not move; nothing is adopted).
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

        // The repair: L or C above the persisted view, and only when it
        // moves the view past what the journals already give.
        let lock = self.round_state.locked_qc().clone();
        let committed = self.round_state.last_committed_qc().clone();
        let mut repair: Option<QuorumCertificate> = None;
        for qc in [&lock, &committed] {
            if qc.view > persisted && qc.view.saturating_add(1) > view {
                self.reverify_restored_qc(qc)?;
                view = qc.view.saturating_add(1);
                source = RestartViewSource::Certificate;
                repair = Some(qc.clone());
            }
        }

        if view > persisted {
            let advance = self.reserve_view_advance(view, false)?;
            if let Some(qc) = repair.as_ref() {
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
                "AM48 1.5b: restarting above the persisted view"
            );
        }
        Ok(RestartView {
            persisted,
            view,
            source,
        })
    }

    /// Re-verifies a restored QC that would move the restart view: its
    /// signature against the validator set governing its view, under this
    /// node's signing profile, in either domain (a commit-domain QC with the
    /// zero changes hash; a commit QC over validator changes cannot be
    /// re-verified from the restored state and refuses the start).
    fn reverify_restored_qc(&self, qc: &QuorumCertificate) -> ConsensusResult<()> {
        let checked = self.resolve_qc_validator_set(qc).and_then(|set| {
            super::quorum::verify_qc_any_domain_with_profile(
                qc,
                set,
                &B256::ZERO,
                self.signing_profile,
            )
        });
        checked.map_err(|error| {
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
        })
    }
}
