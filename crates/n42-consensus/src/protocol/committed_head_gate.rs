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
use n42_primitives::consensus::{QuorumCertificate, ViewNumber};

/// [`ConsensusEngine::seen_qcs`]'s bound.
const SEEN_QCS_KEPT: usize = 64;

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
        let verdict = self.committed_head_verdict(block);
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
        self.committed_head_held.is_some()
            || self.committed_head.pending_commits() > 0
            || self.committed_head.wants_commit()
            || self.lock_below_known_commit()
    }

    /// How many verified commits have begun to wait for their place since the
    /// start: the node fetches at once when it grows.
    pub fn commits_held(&self) -> u64 {
        self.committed_head.commits_held()
    }

    /// The block to fetch now, with its certified view (0: not known): a header the
    /// rule misses, or the block of a placed commit whose header alone is here. With
    /// both, each in about half of the calls: nobody may have the header.
    pub fn committed_head_missing_link(&self) -> Option<(B256, ViewNumber)> {
        let header = self.missing_header();
        let last = self.round_state.last_committed_qc().view;
        let block = self.commit_without_block.filter(|(block, view)| {
            *view > last && !self.committed_head.diverged() && !self.block_is_here(*block)
        });
        if header.is_none() || block.is_none() {
            return header.or(block);
        }
        // Steps of the square root of 2 keep no pace with the peers that are asked in
        // turn, nor with the resolver's own turns.
        let turn = self
            .block_or_header
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if turn.wrapping_mul(0x6A09_E667_F3BC_C909) >> 63 == 0 {
            block
        } else {
            header
        }
    }

    /// The header the rule misses, with its certified view: the committed head's, else
    /// the first unknown one between it and the held vote's block, else between it and
    /// the lock's block, on which this node builds when it leads, else the one a check
    /// of the start waits for.
    fn missing_header(&self) -> Option<(B256, ViewNumber)> {
        self.tell_lock();
        let gap = |block| {
            self.committed_head
                .missing_link(block, self.known_parent(block))
        };
        if let Some(missing) = self.committed_head_held_block().and_then(gap) {
            return Some(missing);
        }
        let lock = self.round_state.locked_qc();
        if lock.view > 0
            && self.lock_is_checked(lock)
            && let Some((block, view)) = gap(lock.block_hash)
        {
            let certified = if block == lock.block_hash {
                lock.view
            } else {
                0
            };
            return Some((block, view.max(certified)));
        }
        gap(B256::ZERO)
    }

    /// The block of the vote held for the committed-head rule.
    pub fn committed_head_held_block(&self) -> Option<B256> {
        self.committed_head_held.as_ref().map(|held| match held {
            HeadHeld::Round1 { block, .. } | HeadHeld::LeaderCommit { block, .. } => *block,
            HeadHeld::Commit(pqc) => pqc.block_hash,
        })
    }

    /// Whether this node signs nothing at all: it abstains (ruling 52 (h)), it is about to
    /// end ([`crate::VoteLogWriter::signing_closed`]), or a
    /// fork was found here, now or by an earlier run. It goes on receiving, follows
    /// the others' certificates and serves what it has.
    pub(super) fn signs_nothing(&self) -> bool {
        self.round_state.abstaining()
            || self.committed_head.diverged()
            || self.vote_log.signing_closed()
    }

    /// After a found fork the lock stays: it stands for what this node voted for.
    pub(super) fn keep_lock_after_a_fork(&mut self) {
        if self.committed_head.diverged() {
            self.round_state.keep_lock();
        }
    }

    /// Asked before a commit is carried out: whether it is on another chain than the
    /// committed head, or a fork was found before. The divergence is on record then,
    /// and nothing but the view may move for `qc`.
    pub(super) fn commit_is_no_commit(&mut self, qc: &QuorumCertificate) -> bool {
        if !self.committed_head.enforced() {
            return false;
        }
        self.tell_lock();
        let fork = self.committed_head.diverged()
            || (qc.view > self.committed_head_view
                && self.committed_head.admit_commit(qc)
                    == crate::committed_head::CommitAdmission::Conflict);
        if fork {
            // Tries a failed write of the record again.
            self.committed_head.divergence_durable();
        }
        fork
    }

    /// Asked before the execution layer's head moves to `block`: whether the headers
    /// place it on the committed head's chain now, and no fork was found.
    pub fn block_on_committed_chain(&mut self, block: B256) -> bool {
        if !self.committed_head.enforced() {
            return true;
        }
        self.committed_head.note_block(block);
        self.committed_head.decide_now();
        self.retry_pending_committed_heads();
        self.committed_head.on_committed_chain(block) == Some(true)
    }

    /// [`Self::block_on_committed_chain`], and not above a known committed head: what a
    /// catch-up may make the execution head.
    pub fn block_under_committed_head(&mut self, block: B256) -> bool {
        self.block_on_committed_chain(block)
            && self.committed_head.committed_head_reaches(block) != Some(false)
    }

    /// Whether this node holds proof of two conflicting commits (devlog-283).
    pub fn committed_head_diverged(&self) -> bool {
        self.committed_head.diverged()
    }

    /// The resolver, for a task off the engine's.
    pub fn committed_head_resolver(
        &self,
    ) -> std::sync::Arc<dyn crate::committed_head::CommittedHeadResolver> {
        self.committed_head.clone()
    }

    /// The verdict for a vote on `block` now (the node's re-send of a vote
    /// it already signed runs it again).
    pub fn committed_head_verdict(&self, block: B256) -> Verdict {
        self.tell_lock();
        if self.lock_below_known_commit() {
            return Verdict::Wait(crate::committed_head::Wait::PendingCommit);
        }
        self.wait_for_checked_lock(self.committed_head.verdict(block, self.known_parent(block)))
    }

    /// A restored lock that does not verify says nothing about the chains: votes
    /// wait until a verified certificate takes its place.
    fn wait_for_checked_lock(&self, verdict: Verdict) -> Verdict {
        let lock = self.round_state.locked_qc();
        if verdict == Verdict::Allow
            && self.committed_head.enforced()
            && lock.view > 0
            && !self.lock_is_checked(lock)
        {
            return Verdict::Wait(crate::committed_head::Wait::UncheckedLock);
        }
        verdict
    }

    /// The verdict for a new block on the lock's block.
    pub(super) fn committed_head_child_verdict(&self) -> Verdict {
        self.tell_lock();
        if self.lock_below_known_commit() {
            return Verdict::Wait(crate::committed_head::Wait::PendingCommit);
        }
        self.wait_for_checked_lock(
            self.committed_head
                .child_verdict(self.round_state.locked_qc().block_hash),
        )
    }

    /// Tells the resolver the lock, or the genesis one while the restored lock
    /// is not verified ([`Self::wait_for_checked_lock`] holds the votes then).
    pub(super) fn tell_lock(&self) {
        let lock = self.round_state.locked_qc();
        if self.lock_is_checked(lock) {
            self.committed_head.note_lock(lock);
        } else {
            self.committed_head.note_lock(&QuorumCertificate::genesis());
        }
    }

    /// A verified commit is above the lock and not taken as the lock yet: it is
    /// above the view, and [`Self::enter_known_commit`] takes both; or it is above the
    /// lock on disk, whose write failed and is tried again.
    fn lock_below_known_commit(&self) -> bool {
        self.committed_head.known_commit().is_some_and(|qc| {
            qc.view > self.round_state.locked_qc().view
                || qc.view > self.durable_locked_qc.view && self.next_start_compares_the_lock()
        })
    }

    /// Whether the next start has something to compare a commit in the lock file with: a
    /// committed head from any source, or genesis. Else it would take it as its head.
    pub(super) fn next_start_compares_the_lock(&self) -> bool {
        self.committed_head.committed_view().is_some()
            || !self.committed_head.wants_commit()
            || self.vote_log.has_committed_head()
    }

    /// A restored lock that does not verify ends with a certificate of its own view
    /// that does: for its block, or a commit. A later one replaces it as any lock.
    pub(super) fn replace_unchecked_lock(&mut self, qc: &QuorumCertificate) {
        let lock = self.round_state.locked_qc();
        if qc.view != lock.view
            || !self.committed_head.enforced()
            || self.lock_is_checked(lock)
            || !(self.verifies_as_commit(qc)
                || qc.block_hash == lock.block_hash && self.restored_qc_verifies(qc))
        {
            return;
        }
        tracing::warn!(target: "n42::cl::committed_head",
            view = qc.view, block_hash = %qc.block_hash, was = %lock.block_hash,
            "a verified certificate takes the place of the restored lock that does not verify");
        self.round_state.replace_unverified_lock(qc);
    }

    /// Ruling 60: takes a verified commit above the lock as the lock too, where
    /// it is not above the view. On disk it is the lock at once, before anything is signed.
    pub(super) fn raise_lock_to_known_commit(&mut self) {
        let known = self.committed_head.known_commit();
        if let Some(qc) = &known {
            self.replace_unchecked_lock(qc);
        }
        if let Some(qc) = known {
            if qc.view > self.round_state.locked_qc().view
                && qc.view <= self.round_state.current_view()
            {
                self.round_state.update_locked_qc(&qc);
            }
            if qc.view > self.durable_locked_qc.view
                && !self.committed_head.diverged()
                && self.next_start_compares_the_lock()
            {
                self.raise_durable_lock(&qc);
            }
        }
    }

    /// Ruling 60: enters the view after a verified commit that is above the
    /// present one, with that commit as the lock. The node calls it at the start
    /// and on the re-check tick.
    pub fn enter_known_commit(&mut self) -> ConsensusResult<()> {
        self.tell_failed_marker();
        self.retry_pending_committed_heads();
        if self.committed_head.diverged() {
            return Ok(());
        }
        match self.committed_head.known_commit() {
            Some(qc) if qc.view > self.round_state.locked_qc().view => {
                self.adopt_verified_qc(&qc).map(|_| ())?;
                self.tell_lock();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// At the start, after [`Self::enter_known_commit`]: commits the committed
    /// head when the node stopped before it was the last commit.
    pub fn commit_found_at_start(&mut self) {
        self.commit_late();
    }

    /// Whether no commit is known here and votes wait for one: the node asks its
    /// peers for theirs.
    pub fn wants_commit(&self) -> bool {
        self.committed_head.wants_commit()
    }

    /// Offers `qc` to the committed-head rule when it verifies as a CommitQC
    /// (ruling 60: a verified one counts by any road).
    pub fn offer_commit(&mut self, qc: &QuorumCertificate) {
        self.place_commit(qc);
        self.commit_late();
    }

    /// [`Self::offer_commit`] inside an event, which commits at its end.
    pub(super) fn place_commit(&mut self, qc: &QuorumCertificate) {
        if qc.view == 0 || !self.verifies_as_commit(qc) {
            return;
        }
        self.note_own_key_in_qc(qc);
        self.tell_lock();
        self.committed_head.offer_commit(qc);
        self.retry_pending_committed_heads();
    }

    /// Whether a verified `qc` may be a commit not looked at yet. The last
    /// commit and the certificates seen before cost nothing again.
    pub(super) fn may_be_new_commit(&self, qc: &QuorumCertificate) -> bool {
        let last = self.round_state.last_committed_qc();
        self.committed_head.enforced()
            && qc.view > 0
            && (self.committed_head.wants_commit()
                || (qc.view, qc.block_hash) != (last.view, last.block_hash))
            && !self.seen_qcs.contains(qc)
    }

    /// Notes a certificate as looked at: tried as a commit, or verified in the
    /// prepare domain.
    pub(super) fn note_seen_qc(&mut self, qc: &QuorumCertificate) {
        if self.committed_head.enforced() && !self.seen_qcs.contains(qc) {
            if self.seen_qcs.len() == SEEN_QCS_KEPT {
                self.seen_qcs.pop_front();
            }
            self.seen_qcs.push_back(qc.clone());
        }
    }

    pub(super) fn verifies_as_commit(&self, qc: &QuorumCertificate) -> bool {
        self.resolve_qc_validator_set(qc).is_ok_and(|set| {
            super::quorum::verify_commit_qc_with_profile(qc, set, &B256::ZERO, self.signing_profile)
                .is_ok()
        })
    }

    /// Whether the lock, in memory or on disk, is a certificate of `view` for
    /// another block than `block`, which `qc` certifies: no commit vote, and the
    /// fork alarm.
    pub(super) fn lock_forks_from(&self, qc: &QuorumCertificate) -> bool {
        let fork = [self.round_state.locked_qc(), &self.durable_locked_qc]
            .into_iter()
            .find(|lock| lock.view > 0 && lock.view == qc.view && lock.block_hash != qc.block_hash);
        let Some(lock) = fork else {
            return false;
        };
        tracing::warn!(target: "n42::cl::committed_head",
            view = qc.view, locked = %lock.block_hash, certified = %qc.block_hash,
            "two blocks are certified in one view: no commit vote");
        if self.lock_is_checked(lock) {
            self.committed_head.note_fork(lock, qc);
        }
        true
    }

    /// Runs the held vote's path again (its every other check included).
    /// A held vote of an earlier view is dropped.
    pub fn recheck_committed_head(&mut self) -> ConsensusResult<()> {
        self.retry_pending_committed_heads();
        self.commit_late();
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
