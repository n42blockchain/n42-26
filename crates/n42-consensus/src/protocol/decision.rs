use n42_primitives::consensus::Decide;

use super::state_machine::{ConsensusEngine, EngineOutput};
use crate::error::{ConsensusError, ConsensusResult};

impl ConsensusEngine {
    /// AM38 item 1: a Decide for a view this node already left still carries
    /// a CommitQC that may be above the local lock (a node that advanced by
    /// TC past a view whose commit it missed). Verify it as a current Decide
    /// and adopt it as highQC/lock when higher. Nothing is committed again,
    /// the view does not move, and `last_committed_qc` is left alone; an
    /// unverifiable stale Decide is ignored as before.
    fn adopt_stale_decide_qc(&mut self, decide: &Decide) {
        let current_view = self.round_state.current_view();
        if decide.commit_qc.view <= self.round_state.locked_qc().view {
            self.keep_commit_while_abstaining(&decide.commit_qc);
            if self.may_be_new_commit(&decide.commit_qc) && self.verify_stale_decide(decide).is_ok()
            {
                self.note_verified_qc(&decide.commit_qc);
            }
            tracing::debug!(target: "n42::cl::decision", decide_view = decide.view, current_view, "ignoring stale Decide");
            return;
        }
        match self.verify_stale_decide(decide) {
            Ok(()) => {
                tracing::debug!(target: "n42::cl::decision", decide_view = decide.view, current_view, "adopting the CommitQC of a stale Decide as the lock (AM38)");
                self.note_verified_qc(&decide.commit_qc);
                self.round_state.update_locked_qc(&decide.commit_qc);
            }
            Err(error) => {
                tracing::debug!(target: "n42::cl::decision", decide_view = decide.view, current_view, %error, "ignoring stale Decide whose CommitQC does not verify");
            }
        }
    }

    /// The CommitQC checks of [`Self::process_decide`], for a Decide whose
    /// view this node already left.
    fn verify_stale_decide(&self, decide: &Decide) -> ConsensusResult<()> {
        if decide.commit_qc.view != decide.view {
            return Err(ConsensusError::ViewMismatch {
                current: decide.view,
                received: decide.commit_qc.view,
            });
        }
        if decide.commit_qc.block_hash != decide.block_hash {
            return Err(ConsensusError::BlockHashMismatch {
                expected: decide.block_hash,
                got: decide.commit_qc.block_hash,
            });
        }
        let commit_set = self.resolve_qc_validator_set(&decide.commit_qc)?;
        let quorum_size = commit_set.quorum_size();
        if decide.commit_qc.signer_count() < quorum_size {
            return Err(ConsensusError::InsufficientVotes {
                view: decide.view,
                have: decide.commit_qc.signer_count(),
                need: quorum_size,
            });
        }
        super::quorum::verify_commit_qc_with_profile(
            &decide.commit_qc,
            commit_set,
            &decide.validator_changes_hash,
            self.signing_profile,
        )
    }

    /// Processes a Decide message from the leader.
    ///
    /// Verifies the CommitQC and advances the follower to the next view.
    /// If the Decide's view is more than 3 views ahead, emits `SyncRequired`
    /// so the orchestrator can initiate block sync.
    pub(super) fn process_decide(&mut self, decide: Decide) -> ConsensusResult<()> {
        let current_view = self.round_state.current_view();

        if decide.view < current_view {
            self.adopt_stale_decide_qc(&decide);
            return Ok(());
        }

        let commit_set = self.resolve_qc_validator_set(&decide.commit_qc)?;
        let quorum_size = commit_set.quorum_size();
        if decide.commit_qc.signer_count() < quorum_size {
            return Err(ConsensusError::InsufficientVotes {
                view: decide.view,
                have: decide.commit_qc.signer_count(),
                need: quorum_size,
            });
        }

        if decide.commit_qc.view != decide.view {
            return Err(ConsensusError::ViewMismatch {
                current: decide.view,
                received: decide.commit_qc.view,
            });
        }

        if decide.commit_qc.block_hash != decide.block_hash {
            return Err(ConsensusError::BlockHashMismatch {
                expected: decide.block_hash,
                got: decide.commit_qc.block_hash,
            });
        }

        // Verify CommitQC aggregate BLS signature. Without this, a Byzantine leader
        // could forge a Decide with a valid signer bitmap but invalid signature.
        // The `validator_changes_hash` is part of the signed message (Plan #2 in
        // the HotStuff-2 audit), so a Byzantine leader cannot substitute a
        // different changes_hash after collecting commit votes.
        super::quorum::verify_commit_qc_with_profile(
            &decide.commit_qc,
            commit_set,
            &decide.validator_changes_hash,
            self.signing_profile,
        )?;
        self.note_verified_qc(&decide.commit_qc);
        self.note_entering(decide.view.saturating_add(1));

        // A commit on another chain than the committed head is evidence, no commit:
        // only the view and its entry record move.
        if self.commit_is_no_commit(&decide.commit_qc) {
            let next_view = decide.view.saturating_add(1);
            let advance = self.reserve_view_advance(next_view, false)?;
            if decide.view > current_view {
                self.journal_view_entry(super::view_entry::EntryCertificate::Qc(
                    decide.commit_qc.clone(),
                ))?;
            }
            self.finish_view_advance(next_view, advance);
            return Ok(());
        }

        // Cache the committed block's changes hash so a late Proposal for the same
        // block can still recover validator_changes after this Decide advances the view.
        self.pending_changes_hashes
            .insert(decide.block_hash, decide.validator_changes_hash);
        // AM50 (#170 Delta 2, HIGH-2): the source is a verified CommitQC,
        // so this hash may fail a restored lock's re-check.
        self.decided_changes_hashes
            .insert(decide.block_hash, decide.validator_changes_hash);

        // Reserve every output of the commit before any state changes: a
        // full output channel then leaves lock, commit, epoch and view as
        // they were (mxcp1s v3 committed and locked at 14,701,392 while its
        // view advance failed and the view stayed at 8).
        const SYNC_GAP_THRESHOLD: u64 = 3;
        let has_changes = decide.validator_changes_hash != alloy_primitives::B256::ZERO;
        let missed_changes = has_changes
            && self.epoch_manager.pending_changes_hash() != decide.validator_changes_hash;
        let next_view = decide.view.saturating_add(1);
        let gap_sync = if decide.view > current_view + SYNC_GAP_THRESHOLD {
            Some(self.reserve_output("SyncRequired")?)
        } else {
            None
        };
        let missed_sync = if missed_changes {
            Some(self.reserve_output("SyncRequired")?)
        } else {
            None
        };
        let committed = self.reserve_output("BlockCommitted")?;
        let advance = self.reserve_view_advance(next_view, has_changes)?;
        // AM48 F8 / section 4: a Decide above the view is a QC entry into
        // `decide.view + 1`; its CommitQC is journalled as the entry record
        // before the lock, the commit, the durable lock (locked_qc.bin) or
        // the view move. A failed write adopts nothing. Decide(V) in V needs
        // no write: its lock is V, not above the view the node is in.
        // Second review F4: this write may precede a failing
        // `commit_pending_changes` below, leaving the record at
        // `decide.view + 1` while the node stays in its view. That is
        // harmless: an entry record is a lower bound on the view entered.
        if decide.view > current_view {
            self.journal_view_entry(super::view_entry::EntryCertificate::Qc(
                decide.commit_qc.clone(),
            ))?;
        }

        if let Some(permit) = gap_sync {
            tracing::warn!(target: "n42::cl::decision",
                current_view,
                decide_view = decide.view,
                gap = decide.view - current_view,
                "large view gap detected, requesting state sync"
            );
            permit.send(EngineOutput::SyncRequired {
                local_view: current_view,
                target_view: decide.view,
            });
        }

        tracing::info!(target: "n42::cl::decision", view = decide.view, %decide.block_hash, "received Decide, committing block");

        // Record the moment the follower learned the block is committed.
        // Without this, advance_to_view() skips saving view_timing (it requires
        // commit_qc_formed to be set), causing the orchestrator's consensus_timing
        // log to show stale data from this node's last leader view.
        self.view_timing.commit_qc_formed = Some(std::time::Instant::now());

        // The staging of the committed validator changes is the only
        // fallible step of the commit: it runs before the lock, the commit
        // and the durable lock move, so a refused transition leaves the
        // engine as it was instead of committed without BlockCommitted.
        //
        // Commit-then-Activate: only commit/stage validator changes when the decided
        // block actually carried them (hash != ZERO).  Gating on the Decide hash
        // prevents a node that has locally-queued pending_adds (from an RPC call)
        // from prematurely staging when *another* leader commits a block with no
        // changes — which would cause epoch divergence with nodes that never had
        // those pending_adds.
        let committed_changes = if has_changes {
            // Stage only what the CommitQC signed. Pending changes with another
            // hash come from a timed-out or equivocating proposal; staging them
            // would diverge this node's validator set at the next boundary.
            if !missed_changes {
                // Capture changes before commit clears them.
                let changes = self.epoch_manager.pending_changes_for_proposal();
                self.epoch_manager.commit_pending_changes()?;
                changes
            } else {
                // The committed Proposal carried validator changes this follower
                // missed or holds under another hash.  Log prominently so the operator notices; the node will
                // need to resync (or receive the changes in a subsequent Proposal
                // before the epoch boundary) to avoid validator-set divergence.
                tracing::error!(
                    target: "n42::cl::decision",
                    view = decide.view,
                    expected_hash = %decide.validator_changes_hash,
                    "MISSED validator changes from Proposal — epoch transition may diverge; \
                     requesting resync"
                );
                // Sync API requests the inclusive range (local_view + 1)..=target_view.
                // We need to re-fetch the committed block at `decide.view`, so report
                // the local committed view as the block immediately before it.
                if let Some(permit) = missed_sync {
                    permit.send(EngineOutput::SyncRequired {
                        local_view: decide.view.saturating_sub(1),
                        target_view: decide.view,
                    });
                }
                None
            }
        } else {
            // No validator changes in this block.  If this node has local pending_adds
            // queued from an RPC call, keep them — they will be included in the next
            // Proposal when this node becomes leader.
            None
        };

        let announced = self.commit_is_announced(decide.view, decide.block_hash);
        self.round_state.update_locked_qc(&decide.commit_qc);
        self.round_state.commit(decide.commit_qc.clone());
        self.committed_head.note_carried_out(&decide.commit_qc);
        self.advance_durable_lock_on_commit(&decide.commit_qc);

        // Clean up pending tx_root_hash for the committed block.
        self.pending_tx_roots.remove(&decide.block_hash);

        if !announced {
            committed.send(EngineOutput::BlockCommitted {
                view: decide.view,
                block_hash: decide.block_hash,
                commit_qc: decide.commit_qc,
                validator_changes: committed_changes,
            });
        }

        // Advance and notify the orchestrator so the next leader can start
        // building immediately instead of waiting for a pacemaker timeout.
        self.finish_view_advance(next_view, advance);
        Ok(())
    }
}
