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
//! - Missing data is not a failed check (n42-52, #170 review HIGH-1 and
//!   MEDIUM-2; the precedent is gov5's unverifiable C in FINAL 1.5b): when
//!   the governing set of the QC's view is not known at restart (a native
//!   chain's next epoch, unstaged), or on the native profile when the
//!   signature fails in both domains with a well-formed bitmap (a native
//!   commit QC over validator changes signs a changes hash that is not
//!   restored), the term does not count. The view falls back to the
//!   journals' max and the reason is logged at WARN. The start is still
//!   refused for a bitmap that does not fit the known set, and for a failed
//!   signature under H2-v4 or gov5 legacy (their commit domain is always the
//!   zero changes hash, so the check is complete).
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
    /// The highest L or C view above the persisted view that did not count
    /// for missing data (see the module docs); `None` when nothing was
    /// skipped.
    pub missing_data: Option<ViewNumber>,
}

/// The result of re-verifying a restored QC.
enum Reverified {
    Verified,
    /// The data to check it is not in the restored state.
    MissingData(String),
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
    /// does not verify where the restored state decides (the tripwire), or a
    /// failed entry write or a full output channel (the view does not move;
    /// nothing is adopted). Missing data does not refuse (module docs).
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
        let mut missing_data: Option<ViewNumber> = None;
        for (term, qc) in [("lock", &lock), ("committed", &committed)] {
            if qc.view > persisted && qc.view.saturating_add(1) > view {
                match self.reverify_restored_qc(qc)? {
                    Reverified::Verified => {
                        view = qc.view.saturating_add(1);
                        source = RestartViewSource::Certificate;
                        repair = Some(qc.clone());
                    }
                    Reverified::MissingData(reason) => {
                        tracing::warn!(
                            target: "n42::cl::engine",
                            term,
                            qc_view = qc.view,
                            persisted,
                            journal_view = view,
                            %reason,
                            "AM48 1.5b: a restored QC above the persisted view cannot be re-verified from the restored state (missing data); it does not count, the journals set the restart view"
                        );
                        missing_data = Some(missing_data.unwrap_or(0).max(qc.view));
                    }
                }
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
            missing_data,
        })
    }

    /// Re-verifies a restored QC that would move the restart view: its
    /// signature against the validator set governing its view, under this
    /// node's signing profile, in either domain (commit domain: zero changes
    /// hash). `Err` refuses the start; [`Reverified::MissingData`] when the
    /// restored state cannot decide (the set unknown, or a native signature
    /// failure with a well-formed bitmap).
    fn reverify_restored_qc(&self, qc: &QuorumCertificate) -> ConsensusResult<Reverified> {
        let Some(set) = self.epoch_manager.known_validator_set_for_view(qc.view) else {
            return Ok(Reverified::MissingData(
                "the validator set of the certificate's view is not known at restart (an epoch not staged)"
                    .into(),
            ));
        };
        let refuse = |error: ConsensusError| {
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
        };
        // The bitmap against the known set: a misfit refuses on every profile.
        super::quorum::qc_signers_well_formed(qc, set).map_err(refuse)?;
        match super::quorum::verify_qc_any_domain_with_profile(
            qc,
            set,
            &B256::ZERO,
            self.signing_profile,
        ) {
            Ok(()) => Ok(Reverified::Verified),
            Err(_) if self.signing_profile == super::quorum::ConsensusSigningProfile::Native => {
                Ok(Reverified::MissingData(
                    "native: the signature verifies in neither the prepare domain nor the zero-changes commit domain; a commit QC over validator changes signs a changes hash that is not restored"
                        .into(),
                ))
            }
            Err(error) => Err(refuse(error)),
        }
    }
}
