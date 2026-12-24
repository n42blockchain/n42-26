use n42_primitives::consensus::{QuorumCertificate, ViewNumber};

/// How often the line about a failed marker write is repeated.
const MARKER_LOG_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The phase within a consensus round (view).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for the leader to propose a block.
    WaitingForProposal,
    /// Leader has proposed; collecting Round 1 (Prepare) votes.
    Voting,
    /// QC formed from Round 1 votes; collecting Round 2 (Commit) votes.
    PreCommit,
    /// Block is committed (terminal state for this view).
    Committed,
    /// View has timed out; collecting timeout messages for ViewChange.
    TimedOut,
}

/// Tracks the state of the current consensus round.
///
/// Each view progresses through phases:
/// `WaitingForProposal → Voting → PreCommit → Committed`
///
/// A timeout at any point transitions to `TimedOut`, triggering view change.
#[derive(Debug, Clone)]
pub struct RoundState {
    current_view: ViewNumber,
    phase: Phase,
    /// The highest QC this node has seen (safety lock).
    /// Nodes only vote for proposals that extend this QC (justify_qc.view >= locked_qc.view).
    locked_qc: QuorumCertificate,
    /// A fork was found.
    lock_stays: bool,
    last_committed_qc: QuorumCertificate,
    consecutive_timeouts: u32,
    /// The view of the last timer expiry counted into `consecutive_timeouts`
    /// (0: none known). Persisted with the snapshot so restart can tell
    /// whether the snapshot's count already includes the count journalled
    /// with that view's Timeout.
    counted_timeout_view: ViewNumber,
    /// The `(counted_timeout_view, consecutive_timeouts)` pair last made
    /// durable (timeout-count journal or the restored snapshot).
    count_journalled: (ViewNumber, u32),
    /// The last view in which this node cast a Round-1 vote.
    ///
    /// Persisted to disk so that after a crash the node will not vote twice
    /// in the same view (fundamental BFT safety invariant).
    last_voted_view: ViewNumber,
    /// The last view in which this node cast a Round-2 commit vote.
    /// Persisted independently from R1 because a validator may crash between
    /// the two phases and must not sign a conflicting CommitVote after restart.
    last_commit_voted_view: ViewNumber,
    /// The highest view in which this node has signed a Timeout (E7a).
    /// No Round-1 vote and no CommitVote is cast in a view at or below it.
    /// Journalled before the Timeout is broadcast and restored on restart.
    last_timeout_view: ViewNumber,
    /// AM43: no vote in any view at or below this floor (the operator's
    /// `N42_CONSENSUS_VOTE_FLOOR`, raised by the journal's floor). Kept apart
    /// from the vote clocks so the snapshot's watermark bounds stay
    /// unaffected.
    vote_floor: ViewNumber,
    /// AM43 interim: the journal was missing and no operator floor is set;
    /// no vote at all.
    abstaining: bool,
    /// AM42: the node is in catch-up and casts no votes.
    votes_suspended: bool,
    /// devlog-283: the committed-head marker could not be written at a
    /// commit; sticky, the node signs no vote and no proposal again. The write error,
    /// and when it was last logged.
    commit_marker_failed: Option<(String, std::time::Instant)>,
}

impl RoundState {
    pub fn new() -> Self {
        let genesis_qc = QuorumCertificate::genesis();
        Self {
            current_view: 1,
            phase: Phase::WaitingForProposal,
            locked_qc: genesis_qc.clone(),
            lock_stays: false,
            last_committed_qc: genesis_qc,
            consecutive_timeouts: 0,
            counted_timeout_view: 0,
            count_journalled: (0, 0),
            last_voted_view: 0,
            last_commit_voted_view: 0,
            last_timeout_view: 0,
            vote_floor: 0,
            abstaining: false,
            votes_suspended: false,
            commit_marker_failed: None,
        }
    }

    /// Restores state from a persisted snapshot (crash recovery).
    ///
    /// Preserves safety invariants (locked_qc, last_committed_qc, last_voted_view)
    /// across restarts.
    pub fn from_snapshot(
        view: ViewNumber,
        locked_qc: QuorumCertificate,
        last_committed_qc: QuorumCertificate,
        consecutive_timeouts: u32,
        last_voted_view: ViewNumber,
        last_commit_voted_view: ViewNumber,
    ) -> Self {
        Self {
            current_view: view,
            phase: Phase::WaitingForProposal,
            locked_qc,
            lock_stays: false,
            last_committed_qc,
            consecutive_timeouts,
            counted_timeout_view: 0,
            count_journalled: (0, consecutive_timeouts),
            last_voted_view,
            last_commit_voted_view,
            last_timeout_view: 0,
            vote_floor: 0,
            abstaining: false,
            votes_suspended: false,
            commit_marker_failed: None,
        }
    }

    pub fn current_view(&self) -> ViewNumber {
        self.current_view
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn locked_qc(&self) -> &QuorumCertificate {
        &self.locked_qc
    }

    pub fn last_committed_qc(&self) -> &QuorumCertificate {
        &self.last_committed_qc
    }

    pub fn consecutive_timeouts(&self) -> u32 {
        self.consecutive_timeouts
    }

    /// The view of the last timer expiry counted into the back-off count.
    pub fn counted_timeout_view(&self) -> ViewNumber {
        self.counted_timeout_view
    }

    /// Whether the back-off count of the timer expiry counted in `view`
    /// still has to be journalled: an expiry was counted in `view` and the
    /// durable pair differs from the in-memory one.
    pub fn count_needs_journal(&self, view: ViewNumber) -> bool {
        self.counted_timeout_view == view
            && self.count_journalled != (view, self.consecutive_timeouts)
    }

    /// The count of the expiry counted in `view` is durable.
    pub fn mark_count_journalled(&mut self, view: ViewNumber) {
        self.count_journalled = (view, self.consecutive_timeouts);
    }

    /// Restart: the back-off count `count` as of the timer expiry counted in
    /// `view`, which is also durable. Called before the first event.
    pub fn restore_timeout_count(&mut self, view: ViewNumber, count: u32) {
        self.consecutive_timeouts = count;
        self.counted_timeout_view = view;
        self.count_journalled = (view, count);
    }

    pub fn last_voted_view(&self) -> ViewNumber {
        self.last_voted_view
    }

    pub fn last_commit_voted_view(&self) -> ViewNumber {
        self.last_commit_voted_view
    }

    pub fn last_timeout_view(&self) -> ViewNumber {
        self.last_timeout_view
    }

    /// Returns `true` if `view` is at or below the highest view this node
    /// has signed a Timeout in (E7a: a node that gave up a view no longer
    /// votes in it).
    pub fn timed_out_in(&self, view: ViewNumber) -> bool {
        view <= self.last_timeout_view
    }

    /// Records that this node signed a Timeout in `view`. The floor only
    /// rises. The caller journals the view durably before the Timeout is
    /// broadcast.
    pub fn record_timeout(&mut self, view: ViewNumber) {
        self.last_timeout_view = self.last_timeout_view.max(view);
    }

    pub fn vote_floor(&self) -> ViewNumber {
        self.vote_floor
    }

    /// AM43: raises the vote floor (never lowers it).
    pub fn raise_vote_floor(&mut self, view: ViewNumber) {
        self.vote_floor = self.vote_floor.max(view);
    }

    pub fn abstaining(&self) -> bool {
        self.abstaining
    }

    pub fn set_abstaining(&mut self, abstaining: bool) {
        self.abstaining = abstaining;
    }

    pub fn votes_suspended(&self) -> bool {
        self.votes_suspended
    }

    pub fn set_votes_suspended(&mut self, suspended: bool) {
        self.votes_suspended = suspended;
    }

    /// The vote-wide conditions shared by both phases: not in catch-up
    /// (AM42), not abstaining and `view` above the AM43 floor, and no Timeout
    /// sent in `view` (E7a).
    /// devlog-283: the committed-head marker write failed (sticky).
    pub fn commit_marker_failed(&self) -> bool {
        self.commit_marker_failed.is_some()
    }

    /// The error of the failed marker write, when a line about it is due again.
    pub(super) fn commit_marker_error_due(&mut self) -> Option<&str> {
        let (error, logged) = self.commit_marker_failed.as_mut()?;
        if logged.elapsed() < MARKER_LOG_EVERY {
            return None;
        }
        *logged = std::time::Instant::now();
        Some(error)
    }

    #[cfg(test)]
    pub(super) fn age_commit_marker_line(&mut self, by: std::time::Duration) {
        if let Some((_, logged)) = &mut self.commit_marker_failed {
            *logged -= by;
        }
    }

    /// devlog-283: stop every vote for good after a failed marker write. Returns whether
    /// it is the first one.
    pub fn fail_commit_marker(&mut self, error: String) -> bool {
        if let Some((last, _)) = &mut self.commit_marker_failed {
            *last = error;
            return false;
        }
        self.commit_marker_failed = Some((error, std::time::Instant::now()));
        true
    }

    fn vote_permitted(&self, view: ViewNumber) -> bool {
        !self.votes_suspended
            && self.commit_marker_failed.is_none()
            && !self.abstaining
            && view > self.vote_floor
            && !self.timed_out_in(view)
    }

    /// Returns `true` if this node has NOT yet voted in the given view, has
    /// cast no CommitVote in it or a later view, has not sent a Timeout in it
    /// (E7a), and no AM42/AM43 condition withholds votes (AM48 1.5a: a
    /// Round-1 vote in `v` needs `v` above all three watermarks).
    ///
    /// `view > last_commit_voted_view` matters only after a restart at a
    /// snapshot view below the vote log's R2 watermark: live, a CommitVote is
    /// cast only in the current view, after which the node never returns to
    /// an earlier view.
    /// After returning `true`, the caller MUST call `record_vote(view)` before
    /// actually broadcasting the vote, to prevent double-voting after a crash.
    pub fn may_vote_in(&self, view: ViewNumber) -> bool {
        view > self.last_voted_view
            && view > self.last_commit_voted_view
            && self.vote_permitted(view)
    }

    /// Records that this node has voted in `view`. Must be called immediately
    /// after `may_vote_in()` returns `true` and before the vote is broadcast.
    pub fn record_vote(&mut self, view: ViewNumber) {
        debug_assert!(
            self.may_vote_in(view),
            "record_vote called without may_vote_in guard (or after a Timeout, E7a)"
        );
        // Watermarks never decrease (AM48 5a').
        self.last_voted_view = self.last_voted_view.max(view);
    }

    /// Returns `true` if this node has not cast an R2 commit vote in `view`
    /// (AM48 1.5a: a CommitVote in `v` needs `v >= last_voted_view`,
    /// `v > last_commit_voted_view` and `v` above the timeout view)
    /// and has not sent a Timeout in it (E7a covers the CommitVote too), no
    /// AM42/AM43 condition withholds votes, and `view` is not below the
    /// Round-1 watermark.
    ///
    /// The last condition (`view >= last_voted_view`) matters only after a
    /// restart: the view is taken from the snapshot, while the vote log may
    /// hold a Round-1 vote for a later view (the vote is fsynced before the
    /// snapshot of the view it was cast in is written, and a snapshot save
    /// can fail). A CommitVote in such an earlier view could complete a
    /// CommitQC for a block that conflicts with the one this node already
    /// voted for later. Live, a node only votes in its current view and
    /// views never go down, so `last_voted_view <= view` always holds there
    /// and no honest CommitVote is refused; a CommitVote in a view with no
    /// Round-1 vote of this node stays allowed.
    pub fn may_commit_vote_in(&self, view: ViewNumber) -> bool {
        view > self.last_commit_voted_view
            && view >= self.last_voted_view
            && self.vote_permitted(view)
    }

    /// Records an R2 commit vote before its signature is produced.
    pub fn record_commit_vote(&mut self, view: ViewNumber) {
        debug_assert!(
            self.may_commit_vote_in(view),
            "record_commit_vote called without may_commit_vote_in guard (or after a Timeout, E7a)"
        );
        // Watermarks never decrease (AM48 5a').
        self.last_commit_voted_view = self.last_commit_voted_view.max(view);
    }

    /// Enters the voting phase. A view this node timed out stays timed
    /// out: a late proposal must not reset the phase, or the next timer
    /// expiry would count as a first timeout and raise `c` a second time
    /// for the same view (AM33).
    pub fn enter_voting(&mut self) {
        if self.phase != Phase::TimedOut {
            self.phase = Phase::Voting;
        }
    }

    /// Enters the pre-commit phase; a timed-out view stays timed out (see
    /// [`Self::enter_voting`]).
    pub fn enter_pre_commit(&mut self) {
        if self.phase != Phase::TimedOut {
            self.phase = Phase::PreCommit;
        }
    }

    /// Marks the current view as committed and updates QC state.
    pub fn commit(&mut self, commit_qc: QuorumCertificate) {
        self.phase = Phase::Committed;
        if commit_qc.view > self.locked_qc.view {
            self.locked_qc = commit_qc.clone();
            super::failed_aggregate_cache::prune_process_cache(commit_qc.view);
        }
        // Enforce monotonicity: last_committed_qc should never regress.
        if commit_qc.view >= self.last_committed_qc.view {
            self.last_committed_qc = commit_qc;
        }
        self.consecutive_timeouts = 0;
    }

    /// A commit that came outside the present view's own round: only the last
    /// commit moves. One of the present view also ends the count of timeouts.
    pub fn commit_late(&mut self, commit_qc: QuorumCertificate) {
        if commit_qc.view == self.current_view {
            self.consecutive_timeouts = 0;
        }
        if commit_qc.view > self.last_committed_qc.view {
            self.last_committed_qc = commit_qc;
        }
    }

    /// Advances to a new view, resetting the phase.
    /// Enforces monotonicity: the view can only move forward.
    pub fn advance_view(&mut self, new_view: ViewNumber) {
        if new_view <= self.current_view {
            return;
        }
        self.current_view = new_view;
        self.phase = Phase::WaitingForProposal;
    }

    /// Transitions to timed-out phase and increments the backoff counter.
    pub fn timeout(&mut self) {
        self.phase = Phase::TimedOut;
        self.consecutive_timeouts = self.consecutive_timeouts.saturating_add(1);
        self.counted_timeout_view = self.current_view;
    }

    /// AM42: enters the timed-out phase without counting a timer expiry
    /// toward the back-off (an announced Timeout, not an expired timer).
    pub fn mark_timed_out(&mut self) {
        self.phase = Phase::TimedOut;
    }

    /// Resets the consecutive timeout counter after a QC-based view jump.
    pub fn reset_consecutive_timeouts(&mut self) {
        self.consecutive_timeouts = 0;
    }

    /// Updates the locked QC if the given QC has a higher view.
    pub fn update_locked_qc(&mut self, qc: &QuorumCertificate) {
        if qc.view > self.locked_qc.view && !self.lock_stays {
            self.locked_qc = qc.clone();
            super::failed_aggregate_cache::prune_process_cache(qc.view);
        }
    }

    /// A fork was found: the lock stays where it is for good.
    pub(super) fn keep_lock(&mut self) {
        self.lock_stays = true;
    }

    /// Puts a verified certificate in the place of a lock of its view that does not
    /// verify.
    pub(super) fn replace_unverified_lock(&mut self, qc: &QuorumCertificate) {
        debug_assert_eq!(qc.view, self.locked_qc.view);
        if !self.lock_stays {
            self.locked_qc = qc.clone();
        }
    }

    /// HotStuff-2 safety rule: a proposal is safe to vote on if its
    /// justify_qc extends the locked QC (justify_qc.view >= locked_qc.view).
    pub fn is_safe_to_vote(&self, justify_qc: &QuorumCertificate) -> bool {
        justify_qc.view >= self.locked_qc.view
    }
}

impl Default for RoundState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use bitvec::prelude::*;
    use n42_primitives::BlsSecretKey;

    fn test_key(seed: u8) -> BlsSecretKey {
        BlsSecretKey::key_gen(&[seed; 32]).expect("deterministic test key should be valid")
    }

    fn make_qc(view: ViewNumber) -> QuorumCertificate {
        let sk = test_key(view as u8 + 0x11);
        let sig = sk.sign(b"test-qc");
        QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(view as u8),
            aggregate_signature: sig,
            signers: bitvec![u8, Msb0; 1, 1, 0, 1],
        }
    }

    #[test]
    fn a_kept_lock_is_neither_raised_nor_replaced() {
        for kept in [false, true] {
            let mut state = RoundState::new();
            state.update_locked_qc(&make_qc(5));
            if kept {
                state.keep_lock();
            }
            let mut other = make_qc(5);
            other.block_hash = B256::repeat_byte(0xEE);
            state.replace_unverified_lock(&other);
            assert_eq!(state.locked_qc() == &other, !kept);
            state.update_locked_qc(&make_qc(9));
            assert_eq!(state.locked_qc().view, if kept { 5 } else { 9 });
        }
    }

    #[test]
    fn test_initial_state() {
        let state = RoundState::new();
        assert_eq!(state.current_view(), 1);
        assert_eq!(state.phase(), Phase::WaitingForProposal);
        assert_eq!(state.consecutive_timeouts(), 0);
        assert_eq!(state.locked_qc().view, 0);
        assert_eq!(state.last_committed_qc().view, 0);
    }

    #[test]
    fn test_phase_transitions() {
        let mut state = RoundState::new();

        state.enter_voting();
        assert_eq!(state.phase(), Phase::Voting);

        state.enter_pre_commit();
        assert_eq!(state.phase(), Phase::PreCommit);

        state.commit(make_qc(1));
        assert_eq!(state.phase(), Phase::Committed);
    }

    #[test]
    fn test_timeout() {
        let mut state = RoundState::new();

        state.timeout();
        assert_eq!(state.phase(), Phase::TimedOut);
        assert_eq!(state.consecutive_timeouts(), 1);

        state.timeout();
        assert_eq!(state.consecutive_timeouts(), 2);

        state.timeout();
        assert_eq!(state.consecutive_timeouts(), 3);
    }

    #[test]
    fn test_advance_view() {
        let mut state = RoundState::new();

        state.timeout();
        state.advance_view(2);
        assert_eq!(state.current_view(), 2);
        assert_eq!(state.phase(), Phase::WaitingForProposal);

        state.advance_view(10);
        assert_eq!(state.current_view(), 10);
        assert_eq!(state.phase(), Phase::WaitingForProposal);
    }

    #[test]
    fn test_safety_rule() {
        let mut state = RoundState::new();

        assert!(state.is_safe_to_vote(&QuorumCertificate::genesis()));

        state.update_locked_qc(&make_qc(5));
        assert_eq!(state.locked_qc().view, 5);

        assert!(state.is_safe_to_vote(&make_qc(5)));
        assert!(state.is_safe_to_vote(&make_qc(7)));
        assert!(!state.is_safe_to_vote(&make_qc(3)));
    }

    #[test]
    fn test_commit_resets_consecutive_timeouts() {
        let mut state = RoundState::new();

        state.timeout();
        state.timeout();
        assert_eq!(state.consecutive_timeouts(), 2);

        state.advance_view(2);
        state.enter_voting();
        state.enter_pre_commit();
        state.commit(make_qc(2));
        assert_eq!(state.consecutive_timeouts(), 0);
    }

    #[test]
    fn test_commit_updates_locked_qc() {
        let mut state = RoundState::new();

        state.commit(make_qc(5));
        assert_eq!(state.locked_qc().view, 5);
        assert_eq!(state.last_committed_qc().view, 5);

        // Lower commit should not downgrade locked_qc or last_committed_qc
        state.commit(make_qc(3));
        assert_eq!(state.locked_qc().view, 5);
        assert_eq!(state.last_committed_qc().view, 5);

        // Higher commit should update both
        state.commit(make_qc(7));
        assert_eq!(state.locked_qc().view, 7);
        assert_eq!(state.last_committed_qc().view, 7);
    }

    #[test]
    fn timeout_records_the_counted_view_and_its_journal_state() {
        let mut state = RoundState::new();
        state.advance_view(7);
        assert!(!state.count_needs_journal(7));
        state.timeout();
        assert_eq!(state.counted_timeout_view(), 7);
        assert!(state.count_needs_journal(7));
        state.mark_count_journalled(7);
        assert!(!state.count_needs_journal(7));
        // The AM42 announce in the next view counts nothing.
        state.advance_view(8);
        state.mark_timed_out();
        assert_eq!(state.counted_timeout_view(), 7);
        assert!(!state.count_needs_journal(8));
        // A reset keeps the counted view: a later snapshot still reflects it.
        state.reset_consecutive_timeouts();
        assert_eq!(state.counted_timeout_view(), 7);
    }

    #[test]
    fn test_reset_consecutive_timeouts() {
        let mut state = RoundState::new();

        state.timeout();
        state.timeout();
        state.timeout();
        assert_eq!(state.consecutive_timeouts(), 3);

        state.reset_consecutive_timeouts();
        assert_eq!(state.consecutive_timeouts(), 0);

        state.timeout();
        assert_eq!(state.consecutive_timeouts(), 1);
    }

    #[test]
    fn test_default() {
        let state = RoundState::default();
        assert_eq!(state.current_view(), 1);
        assert_eq!(state.phase(), Phase::WaitingForProposal);
    }

    #[test]
    fn test_update_locked_qc_no_downgrade() {
        let mut state = RoundState::new();

        state.update_locked_qc(&make_qc(10));
        assert_eq!(state.locked_qc().view, 10);

        // Lower view — no-op
        state.update_locked_qc(&make_qc(5));
        assert_eq!(state.locked_qc().view, 10);

        // Same view — no-op
        state.update_locked_qc(&make_qc(10));
        assert_eq!(state.locked_qc().view, 10);

        // Higher view — updates
        state.update_locked_qc(&make_qc(15));
        assert_eq!(state.locked_qc().view, 15);
    }

    #[test]
    fn test_advance_view_resets_phase() {
        let mut state = RoundState::new();

        state.enter_voting();
        state.timeout();
        assert_eq!(state.phase(), Phase::TimedOut);

        state.advance_view(2);
        assert_eq!(state.phase(), Phase::WaitingForProposal);
        assert_eq!(state.current_view(), 2);

        state.enter_voting();
        state.enter_pre_commit();
        state.advance_view(3);
        assert_eq!(state.phase(), Phase::WaitingForProposal);
    }

    /// AM48 1.5a for both phases, after a restart at view `view` with the
    /// restored watermarks: a Round-1 vote in `v` needs `v > lvv`,
    /// `v > lcvv` and `v > tv`; a CommitVote in `v` needs `v >= lvv`,
    /// `v > lcvv` and `v > tv`. Columns: view, lvv, lcvv, tv (E7a timeout
    /// view), incoming phase, signs.
    #[test]
    fn vote_watermark_table() {
        const R1: bool = false;
        const R2: bool = true;
        #[rustfmt::skip]
        let rows: [(&str, ViewNumber, ViewNumber, ViewNumber, ViewNumber, bool, bool); 16] = [
            ("R1, all watermarks below",        15, 14, 14,  0, R1, true),
            ("R1 repeat (v == lvv)",            15, 15, 14,  0, R1, false),
            ("R1 after R2 in v (v == lcvv)",    15, 15, 15,  0, R1, false),
            ("R1 after Timeout(v)",             15, 14, 14, 15, R1, false),
            ("R1 below a later R1",             15, 16, 14,  0, R1, false),
            ("R1 below a later R2",             15, 14, 16,  0, R1, false),
            ("R1 below a later Timeout",        15, 14, 14, 16, R1, false),
            ("R2 after own R1 in v",            15, 15, 14,  0, R2, true),
            ("R2 without R1 in v",              15, 14, 14,  0, R2, true),
            ("R2 repeat (v == lcvv)",           15, 15, 15,  0, R2, false),
            ("R2 after Timeout(v)",             15, 15, 14, 15, R2, false),
            ("R2 below a later R1",             15, 16, 14,  0, R2, false),
            ("R2 below a later Timeout",        15, 15, 14, 16, R2, false),
            ("R2 below a later R2",             15, 14, 16,  0, R2, false),
            ("R1 far below a later R1",         15, 40, 14,  0, R1, false),
            ("R2 far below a later R1",         15, 40, 14,  0, R2, false),
        ];
        for (name, view, lvv, lcvv, tv, phase, signs) in rows {
            let mut state = RoundState::from_snapshot(
                view,
                QuorumCertificate::genesis(),
                QuorumCertificate::genesis(),
                0,
                lvv,
                lcvv,
            );
            state.record_timeout(tv);
            let got = if phase == R2 {
                state.may_commit_vote_in(view)
            } else {
                state.may_vote_in(view)
            };
            assert_eq!(got, signs, "{name}");
        }
    }

    /// Recording a vote never lowers a watermark (AM48 5a'), even where a
    /// release build skips the guard's debug assertion.
    #[test]
    fn vote_watermarks_never_decrease() {
        let mut state = RoundState::from_snapshot(
            20,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            20,
            19,
        );
        state.record_timeout(18);
        state.record_timeout(0);
        assert_eq!(state.last_timeout_view(), 18);
        state.raise_vote_floor(7);
        state.raise_vote_floor(3);
        assert_eq!(state.vote_floor(), 7);
        state.advance_view(21);
        state.record_vote(21);
        state.record_commit_vote(21);
        assert_eq!(state.last_voted_view(), 21);
        assert_eq!(state.last_commit_voted_view(), 21);
    }

    /// The honest order, R1 then R2 in the same view, is still allowed, and so
    /// is an R2 in a view where this node cast no R1 vote.
    #[test]
    fn honest_commit_votes_stay_allowed() {
        let mut state = RoundState::new();
        state.advance_view(5);
        state.record_vote(5);
        assert!(state.may_commit_vote_in(5));
        state.record_commit_vote(5);
        assert!(!state.may_commit_vote_in(5), "one CommitVote per view");

        state.advance_view(6);
        assert_eq!(state.last_voted_view(), 5);
        assert!(state.may_commit_vote_in(6), "no R1 vote in 6");
    }
}
