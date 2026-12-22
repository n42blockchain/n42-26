//! devlog-283 step 3: the committed-head rule at the engine's vote and
//! proposal sites.
//!
//! - Round 1: `send_vote`, which every Round-1 path ends in (the immediate
//!   vote, the import-gated release, the rejoin standing-proposal vote).
//! - Round 2: the follower's `process_prepare_qc` (also its re-entry after
//!   own execution or data staging) and the leader's
//!   `cast_leader_commit_self_vote`.
//! - Proposal: `may_propose` (the pre-build query, the reservation and the
//!   seal permit), for a new block on the lock's block.
//!
//! Refuse drops the vote for good. Wait holds it (one per engine, the
//! latest wins) and it is re-checked by running its vote path again on an
//! import, a check, or [`ConsensusEngine::recheck_committed_head`] (the node
//! calls it when headers land or the marker moves); a view change drops it.
//! Nothing turns a wait into an allow but the verdict itself.

use alloy_primitives::B256;

use super::state_machine::{ConsensusEngine, HeadHeld};
use crate::committed_head::Verdict;
use crate::error::ConsensusResult;
use n42_primitives::consensus::ViewNumber;

impl ConsensusEngine {
    /// The committed-head verdict for a vote on `block` at `site`, counted
    /// and logged. A wait records `held` for the re-check.
    pub(super) fn committed_head_gate(
        &mut self,
        site: &'static str,
        view: ViewNumber,
        block: B256,
        held: impl FnOnce() -> HeadHeld,
    ) -> bool {
        self.retry_pending_committed_heads();
        let verdict = self.committed_head.verdict(block, self.known_parent(block));
        match verdict {
            Verdict::Allow => true,
            Verdict::Refuse(_) => {
                metrics::counter!("n42_committed_head_refuse_total", "site" => site, "reason" => verdict.label())
                    .increment(1);
                tracing::warn!(target: "n42::cl::committed_head", site, view, %block,
                    reason = verdict.label(),
                    "vote REFUSED: the block does not extend the committed head (devlog-283)");
                false
            }
            Verdict::Wait(_) => {
                metrics::counter!("n42_committed_head_wait_total", "site" => site, "reason" => verdict.label())
                    .increment(1);
                tracing::info!(target: "n42::cl::committed_head", site, view, %block,
                    reason = verdict.label(),
                    "vote held: the block's ancestry to the committed head is not resolved yet (devlog-283)");
                self.committed_head_held = Some(held());
                false
            }
        }
    }

    /// Whether a vote is held for the committed-head rule (the node then
    /// re-checks it on a tick: a re-evaluation, never a release by time).
    pub fn committed_head_holding(&self) -> bool {
        self.committed_head_held.is_some() || self.committed_head.pending_commits() > 0
    }

    /// Whether this node holds proof of two conflicting commits (devlog-283).
    pub fn committed_head_diverged(&self) -> bool {
        self.committed_head.diverged()
    }

    /// The verdict for a vote on `block` now (the node's re-send of a vote
    /// it already signed runs it again).
    pub fn committed_head_verdict(&self, block: B256) -> Verdict {
        self.committed_head.verdict(block, self.known_parent(block))
    }

    /// Runs the held vote's path again (its every other check included).
    /// A held vote of an earlier view is dropped.
    pub fn recheck_committed_head(&mut self) -> ConsensusResult<()> {
        self.retry_pending_committed_heads();
        let Some(held) = self.committed_head_held.take() else {
            return Ok(());
        };
        let current = self.round_state.current_view();
        match held {
            HeadHeld::Round1 { view, block } if view == current => {
                if self.vote_rules.round1_needs_execution() {
                    self.release_import_gated_vote(block)
                } else if self
                    .pending_proposal
                    .as_ref()
                    .is_some_and(|p| p.view == view && p.block_hash == block)
                    && self.deferred_vote_is_safe()
                {
                    self.send_vote(view, block)
                } else {
                    Ok(())
                }
            }
            HeadHeld::Commit(pqc) if pqc.view == current => self.process_prepare_qc(*pqc),
            HeadHeld::LeaderCommit { view, block } if view == current => {
                self.cast_leader_commit_self_vote(view, block)
            }
            _ => Ok(()),
        }
    }
}
