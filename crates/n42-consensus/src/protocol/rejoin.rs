//! AM42: rejoin view sync.
//!
//! AM42: a node in catch-up casts no votes. When it leaves catch-up, or
//! starts with a stored view, it (a) resets the view timer to the base
//! timeout, (b) evaluates the pending or standing proposal for its current
//! view under the vote rules and E7a and votes if allowed, and (c) only if
//! no vote was cast, broadcasts Timeout(v) at once. A leader that cannot
//! build at its own view times out at once (item 4). While a view has no
//! TC its Timeout is re-sent every base (`base_eff`) on Profile 1, whatever
//! the back-off (`ConsensusEngine::arm_timeout_repeat_timer`). A start
//! whose journal holds Timeout(v) for the restart view re-sends it at once.

use super::round::Phase;
use super::state_machine::ConsensusEngine;
use crate::error::ConsensusResult;

/// What AM42 item 1 did at entry, for the caller's logs and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejoinEntry {
    /// (b) a vote was cast in the current view (now or before the entry).
    Voted,
    /// (b) a standing proposal for the view is still being executed; its
    /// import releases the vote, and no Timeout is sent now.
    AwaitingProposal,
    /// The node leads the view and will build there; the build carries its
    /// self-vote, so no Timeout is sent.
    LeaderBuilds,
    /// (c) no vote was cast: Timeout(v) was broadcast.
    TimedOut,
    /// Nothing was sent: the node is not an active validator in the view.
    Silent,
    /// Nothing was sent: a start into a view below this node's journalled
    /// Timeout (a stale snapshot). The caller still pulls the certificates
    /// that move it on (view-cert R3(a)).
    BelowJournalledTimeout,
}

impl ConsensusEngine {
    // ── AM42 ──

    /// AM42: while `true` the node is in catch-up and casts no Round-1 vote
    /// and no CommitVote. Timeouts still go out. A pending proposal is kept
    /// so [`Self::enter_live`] can evaluate it.
    pub fn set_catching_up(&mut self, catching_up: bool) {
        if self.round_state.votes_suspended() != catching_up {
            tracing::info!(target: "n42::cl::rejoin", view = self.round_state.current_view(), catching_up, "AM42: catch-up state changed");
        }
        self.round_state.set_votes_suspended(catching_up);
    }

    pub fn is_catching_up(&self) -> bool {
        self.round_state.votes_suspended()
    }

    /// AM42 item 1, run when the node leaves catch-up or starts with a stored
    /// view. `leader_builds` is the outer node's word that it leads the
    /// current view and will build there (its proposal carries the
    /// self-vote); a leader that cannot build passes `false` and times out
    /// at once (item 4).
    pub fn enter_live(&mut self, leader_builds: bool) -> ConsensusResult<RejoinEntry> {
        // AM50 item 3a (second review N2).
        self.with_restore_recheck(|engine| engine.enter_live_unguarded(leader_builds))
    }

    fn enter_live_unguarded(&mut self, leader_builds: bool) -> ConsensusResult<RejoinEntry> {
        self.enter_live_with_timer(leader_builds, false)
    }

    /// AM42 item 1 for a start with a stored view: as [`Self::enter_live`],
    /// plus the restart announce of a journalled Timeout. Profile 1: the
    /// view timer is item 1 (a)'s `now + base_eff`, not anchored (AM46 item
    /// 2: the entry announces the view at once, so the timer only paces
    /// re-sends), whatever the restored count `c`; the restart's own
    /// anchored arm (AM46a: `max(now + base_eff, anchor + m(0))`) is the one
    /// the constructor and [`Self::restore_timeout_count`] set before the
    /// entry. The other lines
    /// arm timeout(c). `c` is kept and sizes the timers of later views; no
    /// safety rule reads it.
    pub fn enter_live_at_start(&mut self, leader_builds: bool) -> ConsensusResult<RejoinEntry> {
        // AM50 item 3a (second review N2).
        self.with_restore_recheck(|engine| engine.enter_live_at_start_unguarded(leader_builds))
    }

    fn enter_live_at_start_unguarded(
        &mut self,
        leader_builds: bool,
    ) -> ConsensusResult<RejoinEntry> {
        self.enter_live_with_timer(leader_builds, true)
    }

    fn enter_live_with_timer(
        &mut self,
        leader_builds: bool,
        at_start: bool,
    ) -> ConsensusResult<RejoinEntry> {
        self.check_signing_profile()?;
        self.set_catching_up(false);
        let view = self.round_state.current_view();

        // (a) The view timer restarts at the base timeout, from now (AM46:
        // not anchored); a start entry off Profile 1 arms timeout(c). `c` is
        // kept either way: the back-off still governs the timers of later
        // views.
        if at_start && !self.vote_rules.profile1 {
            self.arm_view_timer(view);
        } else {
            self.sync_backoff_group();
            self.pacemaker.reset_for_view(view, 0);
        }

        // Restart announce at once: this node signed Timeout(v) for exactly
        // the view it restarts into (the vote log's Timeout watermark), so it
        // re-sends that Timeout now instead of waiting for the timer, even if
        // it had voted in v before timing out. Same view, `c` unchanged (E7a:
        // no vote and no build follow in v).
        if at_start {
            let signed = self.round_state.last_timeout_view();
            if signed == view {
                tracing::info!(target: "n42::cl::rejoin", view, "AM42: restarted after Timeout(v), re-sending it at once");
                let outcome = self.announce_timeout()?;
                // The announce may have completed a TC and moved the view.
                let view_now = self.round_state.current_view();
                tracing::info!(target: "n42::cl::rejoin", entry_view = view, view = view_now, ?outcome, "AM42: entered live operation");
                return Ok(outcome);
            }
            // A Timeout above the restart view (a stale snapshot): this node
            // already left the view; it signs nothing in it and waits for
            // sync to bring it forward.
            if signed > view {
                tracing::warn!(target: "n42::cl::rejoin", view, timeout_view = signed, "AM42: restarted below its last Timeout; nothing signed in this view");
                return Ok(RejoinEntry::BelowJournalledTimeout);
            }
        }

        // (b) The pending or standing proposal, under the vote rules and E7a.
        let entry = self.try_vote_standing_proposal()?;
        let outcome = match entry {
            Some(outcome) => outcome,
            None if leader_builds && self.is_current_leader() => RejoinEntry::LeaderBuilds,
            // (c) Only now, with no vote cast.
            None => self.announce_timeout()?,
        };
        // The announce may have completed a TC and moved the view.
        let view_now = self.round_state.current_view();
        tracing::info!(target: "n42::cl::rejoin", entry_view = view, view = view_now, ?outcome, "AM42: entered live operation");
        Ok(outcome)
    }

    /// AM42: re-evaluates the standing proposal without the rest of the
    /// entry (after a short missing-parent fetch).
    pub fn revisit_standing_proposal(&mut self) -> ConsensusResult<()> {
        self.with_restore_recheck(|engine| engine.try_vote_standing_proposal().map(|_| ()))
    }

    /// AM42 item 1 (b): votes on the current view's pending proposal when the
    /// vote rules allow it now. `Some(Voted)` when a vote in the view exists
    /// (cast here or before), `Some(AwaitingProposal)` when the proposal's
    /// block is still executing, `None` when there is nothing to vote on.
    fn try_vote_standing_proposal(&mut self) -> ConsensusResult<Option<RejoinEntry>> {
        let view = self.round_state.current_view();
        if self.round_state.last_voted_view() >= view {
            return Ok(Some(RejoinEntry::Voted));
        }
        // The CommitVote held for this view (Profile 1: waiting for the
        // execution or the durable write) is retried as well.
        if let Some(held) = self.held_prepare_qc.as_ref()
            && held.view == view
            && self.imported_blocks.contains(&held.block_hash)
            && let Some(held) = self.held_prepare_qc.take()
        {
            self.process_prepare_qc(held)?;
        }
        let Some(pending) = self.pending_proposal.as_ref() else {
            return Ok(None);
        };
        if pending.view != view || self.refused_blocks.get(&pending.block_hash).is_some() {
            return Ok(None);
        }
        let block_hash = pending.block_hash;
        // The import that reports the block's parent may still come: wait
        // for it rather than give the view up.
        if !self.round1_vote_evidence(block_hash) || self.known_parent(block_hash).is_none() {
            tracing::info!(target: "n42::cl::rejoin", view, %block_hash, "AM42: standing proposal still executing; its import releases the vote");
            return Ok(Some(RejoinEntry::AwaitingProposal));
        }
        // P2P-OPEN row 3: the justify the block's parent matches, then N4:
        // the lock may have risen above it since it arrived (the same rule
        // as the import-gated release).
        self.promote_matching_justify(block_hash);
        if !self.deferred_vote_is_safe()
            || !self.extends_justify(block_hash)
            || !self.round_state.may_vote_in(view)
        {
            return Ok(None);
        }
        tracing::info!(target: "n42::cl::rejoin", view, %block_hash, "AM42: voting on the standing proposal");
        self.send_vote(view, block_hash)?;
        Ok((self.round_state.last_voted_view() >= view).then_some(RejoinEntry::Voted))
    }

    /// AM42 item 1 (c) and item 4: gives up the current view now, without
    /// waiting for the timer. Neither re-arms the timer nor counts toward the
    /// back-off `c` (the timer did not expire). Already timed out: the last
    /// Timeout is sent again, and counted here if this node's collector does
    /// not hold it yet (its first signing failed).
    pub fn announce_timeout(&mut self) -> ConsensusResult<RejoinEntry> {
        // AM50 item 3a (second review N2).
        self.with_restore_recheck(|engine| engine.announce_timeout_unguarded())
    }

    fn announce_timeout_unguarded(&mut self) -> ConsensusResult<RejoinEntry> {
        self.check_signing_profile()?;
        let view = self.round_state.current_view();
        // Never a Timeout below one already signed (a restart from a stale
        // snapshot): it would add nothing and the watermark must not drop.
        if !crate::validator::certifiable_view(view)
            || !self.is_local_validator_active_for_view(view)
            || self.round_state.last_timeout_view() > view
            || self.round_state.abstaining()
        {
            return Ok(RejoinEntry::Silent);
        }
        if self.round_state.phase() == Phase::TimedOut {
            let timeout_msg = self.sign_and_emit_timeout(view)?;
            if let Some(counted) = self.count_own_timeout(view, timeout_msg) {
                counted?;
            }
            return Ok(RejoinEntry::TimedOut);
        }
        tracing::warn!(target: "n42::cl::rejoin", view, "AM42: announcing Timeout without waiting for the view timer");
        self.round_state.mark_timed_out();
        self.give_up_view(view)?;
        Ok(RejoinEntry::TimedOut)
    }
}
