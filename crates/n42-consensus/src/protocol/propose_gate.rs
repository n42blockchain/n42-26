//! The leader's proposal gate: the one set of rules that decides whether
//! this node may propose (and, on Profile 1, seal) a block in a view.
//!
//! The orchestrator asks [`ConsensusEngine::may_propose`] before it starts a
//! build, reserves the view durably with [`ConsensusEngine::reserve_proposal`]
//! before the build, asks again before it seals, and publishes the sealed
//! block only after the engine signed the Proposal on `BlockReady`. The
//! engine's `BlockReady` path applies exactly the same checks, so the
//! pre-build query and the final decision cannot drift apart.
//!
//! The reservation is the leader's Round-1 vote watermark: a leader always
//! self-votes on its own proposal, so "proposed or sealed in `v`" implies
//! "voted in `v`". Writing that watermark (fsync) before the build moves the
//! self-vote's journal record ahead of the seal. After a restart the
//! watermark is restored as `last_voted_view`, and `may_propose` refuses
//! every view at or below it.

use alloy_primitives::B256;
use n42_primitives::consensus::ViewNumber;

use super::round::Phase;
use super::state_machine::ConsensusEngine;
use crate::error::{ConsensusError, ConsensusResult};

/// Why this node may not propose (build, seal or publish a block) in a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposeRefusal {
    /// The view is not the engine's current view.
    NotCurrentView { current: ViewNumber },
    /// AM34: no certificate can exist for the last view.
    LastView,
    /// This node does not lead the view.
    NotLeader,
    /// AM38 item 9: at or below the persisted view this node restarted from.
    RestartFloor { floor: ViewNumber },
    /// AM43: the node abstains (journal missing, no floor source yet).
    Abstaining,
    /// AM43 / operator / CP1 / V14-1: at or below the effective vote floor.
    BelowVoteFloor { floor: ViewNumber },
    /// E7a: this node sent a Timeout in the view.
    TimedOut { timeout_view: ViewNumber },
    /// AM42: catching up; votes are suspended, so no self-vote either.
    CatchingUp,
    /// devlog-283: the committed-head marker could not be written at a
    /// commit; the node proposes and votes no more.
    CommitMarkerFailed,
    /// devlog-283: a block on the lock's block would not extend the
    /// committed head (refuse) or its ancestry is not resolved yet (wait).
    CommittedHead(crate::committed_head::Verdict),
    /// The journal records a vote or a proposal reservation in the view
    /// (before a restart, or the view was already voted in).
    AlreadyVoted { last_voted: ViewNumber },
    /// The view's proposal was made already, or the view was left.
    NotWaitingForProposal { phase: Phase },
    /// Seal permit: the view is not reserved durably for this proposal.
    NotReserved,
    /// Seal permit: another block was already sealed in the view by this
    /// process (one seal per key per view).
    AlreadySealed { block: B256 },
    /// AM50 item 4: the lock this node would justify with was restored
    /// unverified and has not been verified since.
    UnverifiedLock { lock_view: ViewNumber },
    /// Seal permit: a build task holds the view's seal permit for `block`
    /// and has not sealed or released it yet (the permit is exclusive).
    SealInFlight { block: B256 },
    /// The node is about to end and signs nothing more.
    Ending,
}

impl ProposeRefusal {
    /// A short stable name for logs and metric labels.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotCurrentView { .. } => "not_current_view",
            Self::LastView => "last_view_am34",
            Self::NotLeader => "not_leader",
            Self::RestartFloor { .. } => "restart_floor_am38",
            Self::Abstaining => "abstaining_am43",
            Self::BelowVoteFloor { .. } => "vote_floor_am43",
            Self::TimedOut { .. } => "timed_out_e7a",
            Self::CatchingUp => "catching_up_am42",
            Self::CommitMarkerFailed => "commit_marker_failed_dl283",
            Self::CommittedHead(crate::committed_head::Verdict::Refuse(_)) => {
                "committed_head_refuse_dl283"
            }
            Self::CommittedHead(_) => "committed_head_wait_dl283",
            Self::AlreadyVoted { .. } => "already_voted",
            Self::NotWaitingForProposal { .. } => "not_waiting_for_proposal",
            Self::NotReserved => "not_reserved",
            Self::AlreadySealed { .. } => "already_sealed",
            Self::UnverifiedLock { .. } => "unverified_lock_am50",
            Self::SealInFlight { .. } => "seal_in_flight",
            Self::Ending => "ending",
        }
    }
}

impl std::fmt::Display for ProposeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCurrentView { current } => write!(f, "not the current view {current}"),
            Self::LastView => write!(f, "view 2^64-1 reached (AM34)"),
            Self::NotLeader => write!(f, "not the leader"),
            Self::RestartFloor { floor } => {
                write!(f, "at or below the persisted restart view {floor} (AM38)")
            }
            Self::Abstaining => write!(f, "abstaining (AM43)"),
            Self::BelowVoteFloor { floor } => write!(f, "at or below the vote floor {floor}"),
            Self::TimedOut { timeout_view } => {
                write!(f, "a Timeout was sent in view {timeout_view} (E7a)")
            }
            Self::CatchingUp => write!(f, "catching up (AM42)"),
            Self::CommitMarkerFailed => write!(
                f,
                "the committed-head marker could not be written (devlog-283)"
            ),
            Self::CommittedHead(verdict) => write!(
                f,
                "the block would not be known to extend the committed head: {} (devlog-283)",
                verdict.label()
            ),
            Self::AlreadyVoted { last_voted } => {
                write!(
                    f,
                    "the journal records a vote or reservation up to view {last_voted}"
                )
            }
            Self::NotWaitingForProposal { phase } => write!(f, "not in proposal phase ({phase:?})"),
            Self::NotReserved => write!(f, "the view is not reserved durably"),
            Self::AlreadySealed { block } => {
                write!(f, "block {block} was already sealed in this view")
            }
            Self::SealInFlight { block } => {
                write!(f, "the seal permit is held for block {block} in this view")
            }
            Self::Ending => write!(f, "the node is about to end"),
            Self::UnverifiedLock { lock_view } => {
                write!(
                    f,
                    "the lock QC({lock_view}) is unverified at restore (AM50)"
                )
            }
        }
    }
}

impl ConsensusEngine {
    /// Whether this node may propose in `view` now. Pure: it changes nothing.
    ///
    /// These are exactly the checks `BlockReady` applies before it signs a
    /// Proposal; the orchestrator asks before it builds and again before it
    /// seals, so a block is never built or sealed in a view the engine would
    /// refuse to propose in.
    pub fn may_propose(&self, view: ViewNumber) -> Result<(), ProposeRefusal> {
        let current = self.round_state.current_view();
        if view != current {
            return Err(ProposeRefusal::NotCurrentView { current });
        }
        if !crate::validator::certifiable_view(view) {
            return Err(ProposeRefusal::LastView);
        }
        if !self.is_leader_for_view(view) {
            return Err(ProposeRefusal::NotLeader);
        }
        if view <= self.proposal_floor {
            return Err(ProposeRefusal::RestartFloor {
                floor: self.proposal_floor,
            });
        }
        if self.vote_log.signing_closed() {
            return Err(ProposeRefusal::Ending);
        }
        if self.round_state.abstaining() {
            return Err(ProposeRefusal::Abstaining);
        }
        if view <= self.round_state.vote_floor() {
            return Err(ProposeRefusal::BelowVoteFloor {
                floor: self.round_state.vote_floor(),
            });
        }
        if self.round_state.timed_out_in(view) {
            return Err(ProposeRefusal::TimedOut {
                timeout_view: self.round_state.last_timeout_view(),
            });
        }
        if self.round_state.votes_suspended() {
            return Err(ProposeRefusal::CatchingUp);
        }
        if self.round_state.commit_marker_failed() {
            return Err(ProposeRefusal::CommitMarkerFailed);
        }
        // devlog-283: the new block (on the lock's block) must extend the
        // committed head; a wait proposes nothing now, the next build
        // attempt asks again.
        let head = self.committed_head_child_verdict();
        if head != crate::committed_head::Verdict::Allow {
            return Err(ProposeRefusal::CommittedHead(head));
        }
        if view <= self.round_state.last_voted_view() {
            return Err(ProposeRefusal::AlreadyVoted {
                last_voted: self.round_state.last_voted_view(),
            });
        }
        let phase = self.round_state.phase();
        if phase != Phase::WaitingForProposal {
            return Err(ProposeRefusal::NotWaitingForProposal { phase });
        }
        if let Some(lock_view) = self.unverified_lock_view() {
            return Err(ProposeRefusal::UnverifiedLock { lock_view });
        }
        Ok(())
    }

    /// Reserves `view` for this leader's proposal: after [`Self::may_propose`]
    /// allows it, journals the view entry and the view's Round-1 watermark
    /// durably (fsync). The orchestrator calls it before the build starts;
    /// the seal and every publication of the block come after it. A restart
    /// restores the watermark as `last_voted_view`, so the view is never
    /// proposed or sealed again. Repeating it in the reserved view (a build
    /// retry) writes nothing.
    ///
    /// `Err` is a journal failure: nothing may be built.
    pub fn reserve_proposal(
        &mut self,
        view: ViewNumber,
    ) -> ConsensusResult<Result<(), ProposeRefusal>> {
        if let Err(refusal) = self.may_propose(view) {
            return Ok(Err(refusal));
        }
        if self.proposal_reserved_view == view {
            return Ok(Ok(()));
        }
        // v1.4 entry record before the view's vote-log watermark.
        self.ensure_view_entry_durable(view)?;
        self.vote_log.record_vote(view).map_err(|e| {
            ConsensusError::VoteLogFsync(format!("proposal reservation for view {view}: {e}"))
        })?;
        self.proposal_reserved_view = view;
        tracing::debug!(target: "n42::cl::proposal", view, "proposal view reserved durably");
        Ok(Ok(()))
    }

    /// Seal permit for the built block `block` in `view`: the engine may
    /// propose there, the view is reserved durably, and no other block was
    /// sealed in it by this process.
    ///
    /// The grant marks `(view, block)` as held (in flight): exclusive, so no
    /// other request gets a permit while it is held. The holder then either
    /// reports the header signed ([`Self::confirm_seal`]: the mark is final
    /// for the view and no permit is granted in it again, for the same built
    /// block too, so a rebuild or retry after the sealed block's emit failed
    /// is never sealed) or reports that it ended without signing
    /// ([`Self::abort_seal`]: the mark is released and a later build in the
    /// view may be sealed). The same built block is not re-granted after a
    /// seal because its sealed header is not a function of the payload alone:
    /// the extra data carries the header QC, so a retry could sign a second,
    /// different header in the view.
    pub fn grant_seal(&mut self, view: ViewNumber, block: B256) -> Result<(), ProposeRefusal> {
        self.may_propose(view)?;
        if self.proposal_reserved_view != view {
            return Err(ProposeRefusal::NotReserved);
        }
        if let Some(sealed) = self.sealed_in(view) {
            return Err(if self.seal_in_flight {
                ProposeRefusal::SealInFlight { block: sealed }
            } else {
                ProposeRefusal::AlreadySealed { block: sealed }
            });
        }
        self.sealed_block = Some((view, block));
        self.seal_in_flight = true;
        Ok(())
    }

    /// The holder of the seal permit for `(view, block)` signed a header:
    /// the mark is final for the view and can no longer be released.
    pub fn confirm_seal(&mut self, view: ViewNumber, block: B256) {
        if self.sealed_block == Some((view, block)) {
            self.seal_in_flight = false;
        }
    }

    /// The holder of the seal permit for `(view, block)` ended without
    /// sealing: the mark is released. A mark for another block or view, or
    /// one already confirmed sealed, is kept. Returns whether it was
    /// released.
    pub fn abort_seal(&mut self, view: ViewNumber, block: B256) -> bool {
        if self.seal_in_flight && self.sealed_block == Some((view, block)) {
            self.sealed_block = None;
            self.seal_in_flight = false;
            return true;
        }
        false
    }

    /// The built block the seal permit was granted for in `view`, if any.
    pub fn sealed_in(&self, view: ViewNumber) -> Option<B256> {
        self.sealed_block
            .filter(|(sealed_view, _)| *sealed_view == view)
            .map(|(_, block)| block)
    }

    /// The view reserved for this leader's proposal in this process (0: none).
    pub fn proposal_reserved_view(&self) -> ViewNumber {
        self.proposal_reserved_view
    }

    /// The block of the Proposal this engine signed in `view` and handed to
    /// the output channel, if any.
    pub fn proposed_block(&self, view: ViewNumber) -> Option<B256> {
        self.last_proposal
            .filter(|(proposed_view, _)| *proposed_view == view)
            .map(|(_, block)| block)
    }

    /// Logs why `BlockReady` for `block_hash` is refused in `view`.
    pub(super) fn log_propose_refusal(
        &mut self,
        view: ViewNumber,
        block_hash: B256,
        refusal: ProposeRefusal,
    ) {
        let kind = refusal.kind();
        match refusal {
            ProposeRefusal::LastView => {
                tracing::error!(target: "n42::cl::proposal", view, %block_hash, kind, "view 2^64-1 reached, not proposing (AM34)");
            }
            ProposeRefusal::NotLeader | ProposeRefusal::NotCurrentView { .. } => {
                tracing::debug!(target: "n42::cl::proposal", view, kind, "not leader, ignoring block ready");
            }
            ProposeRefusal::RestartFloor { floor } => {
                tracing::warn!(target: "n42::cl::proposal", view, floor, %block_hash, kind,
                    "not proposing at or below the persisted restart view (AM38)");
            }
            ProposeRefusal::Ending => {
                tracing::debug!(target: "n42::cl::proposal", view, %block_hash, kind, "not proposing: the node is about to end");
            }
            ProposeRefusal::Abstaining | ProposeRefusal::BelowVoteFloor { .. } => {
                self.log_abstaining();
                tracing::debug!(target: "n42::cl::proposal", view, floor = self.round_state.vote_floor(),
                    abstaining = self.round_state.abstaining(), %block_hash, kind,
                    "not proposing: abstaining or at or below the AM43 vote floor");
            }
            ProposeRefusal::TimedOut { timeout_view } => {
                tracing::warn!(target: "n42::cl::proposal", view, timeout_view, %block_hash, kind,
                    "not proposing in a view this node sent a Timeout in (E7a)");
            }
            ProposeRefusal::CatchingUp => {
                tracing::warn!(target: "n42::cl::proposal", view, %block_hash, kind,
                    "not proposing while catching up (AM42)");
            }
            ProposeRefusal::CommitMarkerFailed => {
                tracing::error!(target: "n42::cl::proposal", view, %block_hash, kind,
                    "not proposing: the committed-head marker write failed (devlog-283)");
            }
            ProposeRefusal::CommittedHead(verdict) => {
                tracing::warn!(target: "n42::cl::proposal", view, %block_hash, kind,
                    reason = verdict.label(),
                    "not proposing: the block would not be known to extend the committed head (devlog-283)");
            }
            ProposeRefusal::AlreadyVoted { last_voted } => {
                tracing::warn!(target: "n42::cl::proposal", view, last_voted, %block_hash, kind,
                    "not proposing: the journal records a vote or proposal reservation in this view");
            }
            ProposeRefusal::NotReserved
            | ProposeRefusal::AlreadySealed { .. }
            | ProposeRefusal::SealInFlight { .. } => {
                tracing::warn!(target: "n42::cl::proposal", view, %block_hash, kind, %refusal,
                    "not proposing: seal permit refused");
            }
            ProposeRefusal::NotWaitingForProposal { phase } => {
                tracing::debug!(target: "n42::cl::proposal", view, ?phase, kind, "not in proposal phase");
            }
            ProposeRefusal::UnverifiedLock { lock_view } => {
                tracing::warn!(target: "n42::cl::proposal", view, lock_view, %block_hash, kind,
                    "not proposing: the lock is unverified at restore and cannot justify a proposal until verified (AM50 item 4)");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::state_machine::{ConsensusEvent, EngineOutput};
    use crate::validator::{EpochManager, ValidatorSet};
    use crate::vote_log::VoteLogWriter;
    use alloy_primitives::Address;
    use n42_chainspec::ValidatorInfo;
    use n42_primitives::BlsSecretKey;
    use n42_primitives::consensus::{ConsensusMessage, QuorumCertificate};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    fn key(seed: u8) -> BlsSecretKey {
        BlsSecretKey::key_gen(&[seed.wrapping_add(1); 32]).expect("test key")
    }

    fn validator_set(count: u8) -> ValidatorSet {
        let validators: Vec<_> = (0..count)
            .map(|i| ValidatorInfo {
                address: Address::with_last_byte(i),
                bls_public_key: key(i).public_key(),
                p2p_peer_id: None,
            })
            .collect();
        ValidatorSet::new(&validators, u32::from(count.saturating_sub(1)) / 3)
    }

    /// A vote log that keeps every durable write, in order.
    #[derive(Debug, Default)]
    struct Journal(Mutex<Vec<(&'static str, u64)>>);

    impl Journal {
        fn writes(&self) -> Vec<(&'static str, u64)> {
            self.0.lock().unwrap().clone()
        }
        fn push(&self, kind: &'static str, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push((kind, view));
            Ok(())
        }
    }

    impl VoteLogWriter for Journal {
        fn record_vote(&self, view: u64) -> ConsensusResult<()> {
            self.push("vote", view)
        }
        fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
            self.push("commit_vote", view)
        }
        fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
            self.push("timeout", view)
        }
        fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
            self.push("vote_floor", view)
        }
    }

    /// Validator `me` of four, in `view` (leader of view `v` is `v % 4`),
    /// restored with `last_voted` as a restart restores the vote log.
    fn engine_at(
        me: u32,
        view: u64,
        last_voted: u64,
    ) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>, Arc<Journal>) {
        let (tx, rx) = mpsc::channel(256);
        engine_on(me, view, last_voted, tx, rx)
    }

    /// [`engine_at`] on a given output channel.
    fn engine_on(
        me: u32,
        view: u64,
        last_voted: u64,
        tx: mpsc::Sender<EngineOutput>,
        rx: mpsc::Receiver<EngineOutput>,
    ) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>, Arc<Journal>) {
        let journal = Arc::new(Journal::default());
        let engine = ConsensusEngine::with_recovered_state_and_vote_log(
            me,
            key(me as u8),
            EpochManager::new(validator_set(4)),
            60_000,
            120_000,
            tx,
            view,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            last_voted,
            last_voted,
            journal.clone(),
        );
        (engine, rx, journal)
    }

    fn proposals(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<(u64, B256)> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|output| match output {
                EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(p)) => {
                    Some((p.view, p.block_hash))
                }
                _ => None,
            })
            .collect()
    }

    /// A leader of view 5 (validator 1) that has not voted there.
    fn leader() -> (ConsensusEngine, mpsc::Receiver<EngineOutput>, Arc<Journal>) {
        let (engine, rx, journal) = engine_at(1, 5, 4);
        assert!(engine.is_current_leader(), "validator 1 leads view 5");
        (engine, rx, journal)
    }

    #[test]
    fn may_propose_allows_a_fresh_leader_view() {
        let (engine, _rx, journal) = leader();
        assert_eq!(engine.may_propose(5), Ok(()));
        assert!(journal.writes().is_empty(), "the query writes nothing");
    }

    #[test]
    fn may_propose_refuses_every_rule_the_block_ready_path_applies() {
        // Not the current view.
        let (engine, _rx, _) = leader();
        assert_eq!(
            engine.may_propose(9),
            Err(ProposeRefusal::NotCurrentView { current: 5 })
        );
        // Not the leader (validator 2 does not lead view 5).
        let (engine, _rx, _) = engine_at(2, 5, 4);
        assert_eq!(engine.may_propose(5), Err(ProposeRefusal::NotLeader));
        // AM38 restart floor.
        let (mut engine, _rx, _) = leader();
        engine.set_proposal_floor(5);
        assert_eq!(
            engine.may_propose(5),
            Err(ProposeRefusal::RestartFloor { floor: 5 })
        );
        // AM43 abstaining.
        let (mut engine, _rx, _) = leader();
        engine.abstain_without_vote_floor();
        assert_eq!(engine.may_propose(5), Err(ProposeRefusal::Abstaining));
        // Operator / CP1 / V14-1 floor.
        let (mut engine, _rx, _) = leader();
        engine.set_vote_floor(12);
        assert_eq!(
            engine.may_propose(5),
            Err(ProposeRefusal::BelowVoteFloor { floor: 12 })
        );
        // E7a.
        let (mut engine, _rx, _) = leader();
        engine.set_timeout_floor(5);
        assert_eq!(
            engine.may_propose(5),
            Err(ProposeRefusal::TimedOut { timeout_view: 5 })
        );
        // AM42 catch-up.
        let (mut engine, _rx, _) = leader();
        engine.set_catching_up(true);
        assert_eq!(engine.may_propose(5), Err(ProposeRefusal::CatchingUp));
        // devlog-283: a failed committed-head marker write.
        let (mut engine, _rx, _) = leader();
        engine.round_state.fail_commit_marker("test".into());
        assert_eq!(
            engine.may_propose(5),
            Err(ProposeRefusal::CommitMarkerFailed)
        );
        // A journalled vote or reservation in the view (restart).
        let (engine, _rx, _) = engine_at(1, 5, 5);
        assert_eq!(
            engine.may_propose(5),
            Err(ProposeRefusal::AlreadyVoted { last_voted: 5 })
        );
    }

    #[test]
    fn block_ready_refuses_where_may_propose_refuses_and_signs_nothing() {
        type Setup = fn(&mut ConsensusEngine);
        let setups: [(&str, Setup); 5] = [
            ("restart floor", |e| e.set_proposal_floor(5)),
            ("abstaining", |e| e.abstain_without_vote_floor()),
            ("vote floor", |e| e.set_vote_floor(12)),
            ("timed out", |e| e.set_timeout_floor(5)),
            ("catching up", |e| e.set_catching_up(true)),
        ];
        for (name, setup) in setups {
            let (mut engine, mut rx, journal) = leader();
            setup(&mut engine);
            let refusal = engine.may_propose(5).expect_err(name);
            engine
                .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xB1), None))
                .unwrap();
            assert!(proposals(&mut rx).is_empty(), "{name}: no proposal");
            assert_eq!(engine.proposed_block(5), None, "{name}");
            assert!(
                !journal.writes().iter().any(|(kind, _)| *kind == "vote"),
                "{name} ({refusal}): no reservation and no self-vote"
            );
        }
    }

    #[test]
    fn reservation_is_durable_before_the_proposal_and_self_vote() {
        let (mut engine, mut rx, journal) = leader();
        assert_eq!(engine.reserve_proposal(5).unwrap(), Ok(()));
        assert_eq!(journal.writes(), vec![("vote", 5)], "reserved durably");
        assert_eq!(engine.proposal_reserved_view(), 5);
        // A retry in the reserved view writes nothing more.
        assert_eq!(engine.reserve_proposal(5).unwrap(), Ok(()));
        assert_eq!(journal.writes(), vec![("vote", 5)]);
        // The in-memory vote is not cast yet: the leader still self-votes.
        assert_eq!(engine.last_voted_view(), 4);

        let block = B256::repeat_byte(0xB5);
        engine
            .process_event(ConsensusEvent::BlockReady(block, None))
            .unwrap();
        assert_eq!(proposals(&mut rx), vec![(5, block)]);
        assert_eq!(engine.proposed_block(5), Some(block));
        assert_eq!(engine.last_voted_view(), 5, "the leader self-voted");
        assert_eq!(
            journal.writes(),
            vec![("vote", 5)],
            "the self-vote's durable record is the reservation, written before the build"
        );
        // A second block in the same view is refused.
        engine
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xB6), None))
            .unwrap();
        assert!(proposals(&mut rx).is_empty());
        assert!(matches!(
            engine.may_propose(5),
            Err(ProposeRefusal::AlreadyVoted { .. })
        ));
    }

    /// The block of a reserved view may be out before the self-vote: a view
    /// report must cover that view (V14-1). View 5 is entered here without a
    /// certificate, so nothing else covers it.
    #[test]
    fn a_reserved_view_counts_for_view_reports_before_the_self_vote() {
        let (mut engine, _rx, _) = engine_at(1, 5, 0);
        engine.restore_view_entry(None, true);
        assert!(engine.view_reports_backed(), "nothing is signed yet");
        assert_eq!(engine.reserve_proposal(5).unwrap(), Ok(()));
        assert_eq!(engine.grant_seal(5, B256::repeat_byte(0x51)), Ok(()));
        assert_eq!(engine.signed_watermark(), 0, "no self-vote yet");
        assert_eq!(engine.view_report_watermark(), 5);
        assert!(!engine.view_reports_backed());
    }

    /// A Proposal the output channel does not take is not reported as
    /// proposed: the orchestrator's publish permit follows
    /// `proposed_block`, so the block of a Proposal that never left is
    /// never published. The view stays closed to a second proposal.
    #[test]
    fn a_proposal_lost_to_a_full_output_channel_is_not_reported_proposed() {
        let (tx, rx) = mpsc::channel(1);
        let filler = tx.clone();
        let (mut engine, mut rx, journal) = engine_on(1, 5, 4, tx, rx);
        assert!(engine.is_current_leader());
        assert_eq!(engine.reserve_proposal(5).unwrap(), Ok(()));
        filler
            .try_send(EngineOutput::ViewChanged { new_view: 0 })
            .expect("fill the output channel");

        let block = B256::repeat_byte(0xB9);
        assert!(
            engine
                .process_event(ConsensusEvent::BlockReady(block, None))
                .is_err(),
            "the Proposal cannot be emitted"
        );
        // The engine reached the emit: the self-vote is recorded.
        assert_eq!(engine.last_voted_view(), 5);
        assert_eq!(journal.writes(), vec![("vote", 5)]);
        assert_eq!(engine.proposed_block(5), None, "nothing was sent");
        assert!(proposals(&mut rx).is_empty());

        // No second proposal in the view.
        engine
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xBA), None))
            .unwrap();
        assert!(proposals(&mut rx).is_empty());
        assert_eq!(engine.proposed_block(5), None);
        assert!(matches!(
            engine.may_propose(5),
            Err(ProposeRefusal::AlreadyVoted { .. })
        ));
    }

    #[test]
    fn block_ready_without_a_prior_reservation_reserves_before_signing() {
        let (mut engine, mut rx, journal) = leader();
        let block = B256::repeat_byte(0xB7);
        engine
            .process_event(ConsensusEvent::BlockReady(block, None))
            .unwrap();
        assert_eq!(proposals(&mut rx), vec![(5, block)]);
        assert_eq!(journal.writes(), vec![("vote", 5)]);
    }

    #[test]
    fn a_restart_after_a_reservation_never_proposes_in_that_view() {
        let (mut engine, _rx, journal) = leader();
        assert_eq!(engine.reserve_proposal(5).unwrap(), Ok(()));
        let durable = journal
            .writes()
            .iter()
            .filter(|(kind, _)| *kind == "vote")
            .map(|(_, view)| *view)
            .max()
            .unwrap();
        // Restart from the journal, still in view 5 (no QC/TC left it).
        let (mut engine, mut rx, journal) = engine_at(1, 5, durable);
        assert_eq!(
            engine.may_propose(5),
            Err(ProposeRefusal::AlreadyVoted { last_voted: 5 })
        );
        assert_eq!(
            engine.reserve_proposal(5).unwrap(),
            Err(ProposeRefusal::AlreadyVoted { last_voted: 5 })
        );
        engine
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xB8), None))
            .unwrap();
        assert!(proposals(&mut rx).is_empty());
        assert!(journal.writes().is_empty(), "nothing new is journalled");
    }

    #[test]
    fn one_seal_per_view_within_the_process() {
        let (mut engine, _rx, _) = leader();
        let first = B256::repeat_byte(0x51);
        assert_eq!(
            engine.grant_seal(5, first),
            Err(ProposeRefusal::NotReserved)
        );
        assert_eq!(engine.reserve_proposal(5).unwrap(), Ok(()));
        assert_eq!(engine.grant_seal(5, first), Ok(()));
        // Held: exclusive, for the same block too.
        assert_eq!(
            engine.grant_seal(5, first),
            Err(ProposeRefusal::SealInFlight { block: first })
        );
        assert_eq!(
            engine.grant_seal(5, B256::repeat_byte(0x52)),
            Err(ProposeRefusal::SealInFlight { block: first })
        );
        engine.confirm_seal(5, first);
        // Final: not even the same built block is granted again (its header
        // would carry the QC current at the retry).
        assert_eq!(
            engine.grant_seal(5, first),
            Err(ProposeRefusal::AlreadySealed { block: first })
        );
        assert_eq!(
            engine.grant_seal(5, B256::repeat_byte(0x52)),
            Err(ProposeRefusal::AlreadySealed { block: first })
        );
        assert!(!engine.abort_seal(5, first), "a sealed mark is final");
        assert_eq!(engine.sealed_in(5), Some(first));
        assert_eq!(engine.sealed_in(6), None);
    }

    #[test]
    fn a_seal_permit_released_without_a_seal_frees_the_view() {
        let (mut engine, _rx, _) = leader();
        let first = B256::repeat_byte(0x61);
        let second = B256::repeat_byte(0x62);
        assert_eq!(engine.reserve_proposal(5).unwrap(), Ok(()));
        assert_eq!(engine.grant_seal(5, first), Ok(()));
        assert!(!engine.abort_seal(5, second), "only the holder releases");
        assert!(!engine.abort_seal(6, first), "only in its view");
        assert!(engine.abort_seal(5, first));
        assert_eq!(engine.sealed_in(5), None);
        assert!(!engine.abort_seal(5, first), "released once");
        assert_eq!(engine.grant_seal(5, second), Ok(()), "the retry may seal");
        engine.confirm_seal(5, second);
        assert!(!engine.abort_seal(5, second));
        assert_eq!(
            engine.grant_seal(5, first),
            Err(ProposeRefusal::AlreadySealed { block: second })
        );
    }

    #[test]
    fn the_self_vote_obeys_the_vote_floor() {
        // The leader of view 5 with the operator floor at 5: no proposal and
        // no self-vote; with the floor at 4 both happen.
        let (mut engine, mut rx, journal) = leader();
        engine.set_vote_floor(5);
        engine
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xF5), None))
            .unwrap();
        assert!(proposals(&mut rx).is_empty());
        assert_eq!(engine.last_voted_view(), 4, "no self-vote at the floor");
        assert!(journal.writes().is_empty());

        let (mut engine, mut rx, _) = leader();
        engine.set_vote_floor(4);
        engine
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xF6), None))
            .unwrap();
        assert_eq!(proposals(&mut rx).len(), 1);
        assert_eq!(engine.last_voted_view(), 5);
    }
}
