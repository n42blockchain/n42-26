use alloy_primitives::B256;
use n42_primitives::consensus::{
    ConsensusMessage, PrepareQC, Proposal, QuorumCertificate, ViewNumber,
};

use super::own_blocks::OwnKind;
use super::own_signature::Signs;
use super::qc_adopt::QcDomain;
use super::quorum::ConsensusSigningProfile;
use super::state_machine::{ConsensusEngine, EngineOutput, EquivocationKind, SignedMessage};
use crate::error::{ConsensusError, ConsensusResult};

const MAX_IMPORTED_BLOCKS: usize = 64;

/// The view in the header of the built block, when it is void.
fn void_header_view(block_hash: &B256) -> Option<u64> {
    crate::void_views::in_force()?;
    let raw = crate::gov5_native_header_rlp(block_hash)?;
    let header = n42_chainspec::profile1::Profile1Header::decode(&raw).ok()?;
    let view = header.extra().ok()?.view;
    crate::void_views::is_void(view).then_some(view)
}

impl ConsensusEngine {
    /// Recovers validator changes from a late Proposal whose block has already
    /// been committed by a Decide. GossipSub does not guarantee ordering, so a
    /// follower can observe Decide first and Proposal second for the same view.
    /// Without this recovery path, the follower misses the leader's committed
    /// validator changes and diverges at the next epoch boundary.
    pub(super) fn recover_late_committed_proposal(
        &mut self,
        proposal: &Proposal,
    ) -> ConsensusResult<bool> {
        let Some(changes) = proposal.validator_changes.as_ref() else {
            return Ok(false);
        };
        if changes.is_empty() {
            // `None` and `Some([])` have the same signed changes hash. Treat
            // both as no reconfiguration so unsigned representation details
            // cannot change consensus state.
            return Ok(false);
        }

        let current_view = self.round_state.current_view();
        if proposal.view >= current_view || self.committed_head.diverged() {
            return Ok(false);
        }

        let last_committed = self.round_state.last_committed_qc();
        if last_committed.view != proposal.view || last_committed.block_hash != proposal.block_hash
        {
            return Ok(false);
        }

        let expected_hash = self.cached_changes_hash(&proposal.block_hash);
        if expected_hash == B256::ZERO {
            return Ok(false);
        }

        let actual_hash = crate::EpochManager::hash_changes(changes);
        if actual_hash != expected_hash {
            tracing::warn!(
                target: "n42::cl::proposal",
                view = proposal.view,
                block_hash = %proposal.block_hash,
                expected_hash = %expected_hash,
                actual_hash = %actual_hash,
                "ignoring late committed proposal with mismatched validator_changes hash"
            );
            return Ok(false);
        }

        let proposal_epoch = self.epoch_manager.epoch_for_view(proposal.view);
        if self.epoch_manager.current_epoch() != proposal_epoch
            || self.epoch_manager.has_staged_next()
        {
            return Ok(false);
        }

        let view_set = self.validator_set_for_view(proposal.view);
        let expected_leader = self.leader_in_set(proposal.view, view_set);
        if proposal.proposer != expected_leader {
            tracing::warn!(
                target: "n42::cl::proposal",
                view = proposal.view,
                expected = expected_leader,
                actual = proposal.proposer,
                "ignoring late committed proposal from unexpected proposer"
            );
            return Ok(false);
        }

        let pk = match view_set.get_public_key(proposal.proposer) {
            Ok(pk) => pk,
            Err(error) => {
                tracing::warn!(
                    target: "n42::cl::proposal",
                    view = proposal.view,
                    proposer = proposal.proposer,
                    error = %error,
                    "ignoring late committed proposal with unknown proposer"
                );
                return Ok(false);
            }
        };
        let prop_msg = self.signing_profile.proposal_message(
            proposal.view,
            proposal.block_hash,
            &proposal.validator_changes,
        );
        if !self
            .signing_profile
            .verify_single(pk, &prop_msg, &proposal.signature)
        {
            tracing::warn!(
                target: "n42::cl::proposal",
                view = proposal.view,
                proposer = proposal.proposer,
                "ignoring late committed proposal with invalid signature"
            );
            return Ok(false);
        }

        self.epoch_manager.replace_pending_from_proposal(changes);
        self.epoch_manager.commit_pending_changes()?;
        self.emit(EngineOutput::CommittedBlockValidatorChangesRecovered {
            view: proposal.view,
            block_hash: proposal.block_hash,
            validator_changes: changes.clone(),
        })?;
        tracing::warn!(
            target: "n42::cl::proposal",
            view = proposal.view,
            block_hash = %proposal.block_hash,
            changes = ?changes,
            "recovered validator changes from late committed proposal"
        );
        Ok(true)
    }

    /// Called when this node (as leader) has a block ready to propose.
    pub(super) fn on_block_ready(
        &mut self,
        block_hash: B256,
        tx_root_hash: Option<B256>,
    ) -> ConsensusResult<()> {
        let view = self.round_state.current_view();

        // One rule set for the orchestrator's pre-build query and this final
        // decision (AM34, leader, AM38 restart floor, AM43 abstain / vote
        // floor, E7a, AM42 catch-up, journalled vote, phase): see
        // `propose_gate.rs`.
        if let Err(refusal) = self.may_propose(view) {
            self.log_propose_refusal(view, block_hash, refusal);
            return Ok(());
        }
        // Its header may be of an earlier view than this one: none that is void.
        if let Some(void) = void_header_view(&block_hash) {
            crate::void_views::note_refused(void, &"this node's own build");
            return Err(ConsensusError::VoidView { view: void });
        }
        // devlog-283 (second review, finding 3): the built block itself must
        // extend C on its parent, the lock's block, without relying on the
        // orchestrator's payload filter.
        let verdict = self
            .committed_head
            .verdict(block_hash, Some(self.round_state.locked_qc().block_hash));
        if verdict != crate::committed_head::Verdict::Allow {
            let refusal = super::propose_gate::ProposeRefusal::CommittedHead(verdict);
            self.log_propose_refusal(view, block_hash, refusal);
            return Ok(());
        }
        // The view's durable reservation (Round-1 watermark, fsync) precedes
        // the signature. The orchestrator reserved it before the build; a
        // caller that did not is reserved here.
        if let Err(refusal) = self.reserve_proposal(view)? {
            self.log_propose_refusal(view, block_hash, refusal);
            return Ok(());
        }

        let justify_qc = self.round_state.locked_qc().clone();
        let piggybacked_qc = self.previous_prepare_qc.take();
        let chained = piggybacked_qc.is_some();

        // Include any pending validator changes so all nodes apply the same
        // changes at CommitQC time (consensus-safe commit-then-activate).
        let validator_changes = self.epoch_manager.pending_changes_for_proposal();
        if self.signing_profile.is_gov5()
            && validator_changes
                .as_ref()
                .is_some_and(|changes| !changes.is_empty())
        {
            return Err(ConsensusError::H2V4ValidatorChangesUnsupported);
        }
        let changes_hash = match validator_changes.as_ref() {
            Some(changes) => crate::EpochManager::hash_changes(changes),
            None => B256::ZERO,
        };
        // Cache for the leader's R2 commit-vote signing path. The
        // BoundedFifoMap caps the entries and evicts in real insertion order.
        self.pending_changes_hashes.insert(block_hash, changes_hash);

        // v1.4 entry record: durable before the first signature in `view`.
        self.ensure_view_entry_durable(view)?;
        // Signature covers changes_hash to prevent Byzantine relay from swapping changes.
        let prop_msg = self
            .signing_profile
            .proposal_message(view, block_hash, &validator_changes);
        let signature =
            self.sign_consensus_message(Signs::Proposal(view, block_hash), &prop_msg)?;
        self.note_signed_for(view, OwnKind::Proposal, block_hash);
        let vote_msg = self.signing_profile.vote_message(view, block_hash);

        // Use the epoch-aware index for the proposer field.  In the epoch-drift zone
        // (staging committed but epoch boundary not yet fired), validator_set_for_view
        // already returns the staged next_set for the current view, so followers compute
        // expected_leader and look up the proposer's public key using that set.
        // self.my_index is only updated at the epoch boundary; using it here would send
        // the OLD index, causing an InvalidProposer rejection whenever the new validator's
        // address sorts before this node's, shifting this node's position in the set.
        let proposer = self
            .local_validator_index_for_view(view)
            .unwrap_or(self.my_index);

        let proposal = Proposal {
            view,
            block_hash,
            justify_qc,
            proposer,
            signature,
            prepare_qc: piggybacked_qc,
            tx_root_hash,
            validator_changes,
        };

        if proposal.validator_changes.is_some() {
            tracing::info!(target: "n42::cl::proposal",
                view, %block_hash,
                changes = ?proposal.validator_changes,
                "proposing block with validator changes"
            );
        }

        tracing::debug!(target: "n42::cl::proposal",
            view, %block_hash,
            chained,
            "proposing block"
        );

        let view_set_len = self.validator_set_for_view(view).len();
        self.vote_collector = Some(crate::protocol::quorum::VoteCollector::new(
            view,
            block_hash,
            view_set_len,
        ));
        self.commit_collector = Some(crate::protocol::quorum::VoteCollector::new(
            view,
            block_hash,
            view_set_len,
        ));
        self.round_state.enter_voting();

        // Leader self-vote: GossipSub does not deliver messages back to the sender,
        // so the leader must add its own vote directly to the collector. Record the
        // vote in last_voted_view *before* signing — same crash-safety invariant as
        // send_vote(): we err on the side of not voting rather than double-voting.
        if !self.round_state.may_vote_in(view) {
            tracing::warn!(
                target: "n42::cl::proposal",
                view,
                last_voted = self.round_state.last_voted_view(),
                timeout_view = self.round_state.last_timeout_view(),
                "leader already voted or timed out in this view; aborting proposal"
            );
            return Ok(());
        }
        // The self-vote's durable record is the proposal reservation, written
        // (fsync) before the build; the self-vote never comes before it.
        if self.proposal_reserved_view != view {
            return Err(ConsensusError::VoteLogFsync(format!(
                "leader self-vote in view {view} without its durable reservation"
            )));
        }
        self.round_state.record_vote(view);
        // Reuse the vote_msg computed above (same view + block_hash).
        let leader_vote_sig =
            self.sign_consensus_message(Signs::Vote(view, block_hash), &vote_msg)?;
        self.note_signed_for(view, OwnKind::Vote, block_hash);
        if let Some(ref mut collector) = self.vote_collector {
            collector.add_verified_vote(self.my_index, leader_vote_sig)?;
        }

        self.view_timing.proposal_sent = Some(std::time::Instant::now());
        self.emit(EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(
            proposal,
        )))?;
        // Recorded only once the Proposal is handed to the output channel:
        // the orchestrator grants the block's publish permit on it, so a
        // Proposal lost to a full or closed channel never has its block
        // published. The view stays closed to a second proposal either way
        // (the self-vote above is recorded and the view reserved durably).
        self.last_proposal = Some((view, block_hash));

        // Check if quorum already reached (single-validator scenario).
        self.try_form_prepare_qc()
    }

    /// AM36 item 5: a proposal's justify QC is for an earlier view than the
    /// proposal. One that is not is malformed and refused here, the one
    /// place such a proposal is refused: no vote, no vote journal entry, no
    /// lock update from the proposal, no buffering. Every path a proposal
    /// takes calls it (the message dispatch, and `process_proposal` for the
    /// replay of the future-view buffer). The refusal is decided first; the
    /// verified justify QC is then, if the proposer's signature holds, handed
    /// on as a QC received on its own
    /// ([`Self::embedded_qc_of_rejected_proposal`]), and the refusal is
    /// returned whatever that does.
    pub(super) fn refuse_justify_not_below_view(
        &mut self,
        proposal: &Proposal,
    ) -> ConsensusResult<()> {
        if proposal.justify_qc.view < proposal.view {
            return Ok(());
        }
        let refusal = ConsensusError::InvalidQC {
            view: proposal.view,
            reason: format!(
                "{} (justify QC view {})",
                super::quorum::AM36_JUSTIFY_NOT_BELOW_VIEW,
                proposal.justify_qc.view
            ),
        };
        // Of a forged proposal nothing is used, its real certificate included.
        if self.qc_may_change_state(&proposal.justify_qc)
            && !self.signature_refused(&ConsensusMessage::Proposal(proposal.clone()), None)
        {
            self.embedded_qc_of_rejected_proposal(&proposal.justify_qc);
        }
        Err(refusal)
    }

    /// Rule A (n42-52, 2026-12-09; strict, coordinator ruling; AM48 1.2):
    /// the justify QC of a proposal refused by
    /// [`Self::refuse_justify_not_below_view`] goes the way a QC received on
    /// its own goes, after the same verification and through the same state
    /// changes ([`Self::adopt_qc_if_higher`], either domain, carrier at or
    /// below the view):
    ///
    /// - The genesis QC (view 0) is skipped: it moves nothing.
    /// - QC view at or below the current view V: in place, adopted as the
    ///   lock when above it. The view and the timeout count stay. A QC of V
    ///   itself does not move the node: PrepareQC(V) is public, and moving on
    ///   it would let anyone push a node out of V's commit round before its
    ///   CommitVote or the CommitQC.
    /// - QC view above V: lock and view move together to `qc.view + 1`
    ///   through the QC jump (entry record first, timers, buffered replay).
    ///   This also takes a node out of a restart whose durable lock is above
    ///   its snapshot view, where an honest leader proposes with that lock.
    ///
    /// Neither leaves a lock above the current view. A QC that does not
    /// verify changes nothing, and its error is only logged: the proposal's
    /// refusal is what the caller gets.
    fn embedded_qc_of_rejected_proposal(&mut self, qc: &QuorumCertificate) {
        self.adopt_qc_if_higher(qc, false);
    }

    /// Verifies a proposal's justify QC. No quorum signs for view 0: the one
    /// certificate of that view is the genesis QC, zero block hash and no
    /// signer, which every client sends alike. Its signature bytes mean
    /// nothing and are not compared (ruling, 2026-12-22).
    /// Anything else naming view 0 is refused, whatever this node's lock and
    /// however it is signed; that the genesis QC justifies only a child of
    /// genesis is [`Self::extends_justify`]'s to check.
    pub(super) fn verify_justify(&self, justify: &QuorumCertificate) -> ConsensusResult<()> {
        if justify.view > 0 {
            return self.verify_qc_any_domain_or_known(justify);
        }
        if justify.block_hash == B256::ZERO && justify.signers.not_any() {
            return Ok(());
        }
        Err(ConsensusError::InvalidQC {
            view: 0,
            reason: format!(
                "a justify QC for view 0 is the genesis QC only, got one with {} signers for block {}",
                justify.signer_count(),
                justify.block_hash
            ),
        })
    }

    /// Whether `qc` in a repeated copy of the pending proposal needs no check: it is
    /// below the lock, or a justify for its block and view was verified and kept.
    /// Its own signature is then unknown, so nothing may store it; the lock is not
    /// below a kept justify and only a higher view replaces it. A certificate that
    /// may be a commit not looked at yet is always checked.
    fn repeats_checked_qc(&self, proposal: &Proposal, qc: &QuorumCertificate) -> bool {
        let justify = (qc.block_hash, qc.view);
        self.pending_proposal.as_ref().is_some_and(|pending| {
            (pending.view, pending.block_hash) == (proposal.view, proposal.block_hash)
                && (qc.view < self.round_state.locked_qc().view
                    || qc.view > 0
                        && ((pending.justify_block, pending.justify_view) == justify
                            || pending.alt_justifies.contains(&justify)))
        }) && !self.round_state.abstaining()
            && !self.may_be_new_commit(qc)
    }

    /// Processes a proposal from the leader.
    pub(super) fn process_proposal(&mut self, proposal: Proposal) -> ConsensusResult<()> {
        let view = self.round_state.current_view();

        if proposal.view != view {
            return Err(ConsensusError::ViewMismatch {
                current: view,
                received: proposal.view,
            });
        }
        // The message dispatch makes this check first; the replay of the
        // future-view buffer comes here directly.
        self.refuse_justify_not_below_view(&proposal)?;
        // AM34 item 3: a proposal for the last view could only lead to a QC
        // for it, which is invalid.
        if !crate::validator::certifiable_view(view) {
            return Err(ConsensusError::InvalidQC {
                view,
                reason: super::quorum::AM34_LAST_VIEW.to_string(),
            });
        }

        let view_set = self.validator_set_for_view(view);
        let expected_leader = self.leader_in_set(view, view_set);
        if proposal.proposer != expected_leader {
            return Err(ConsensusError::InvalidProposer {
                view,
                expected: expected_leader,
                actual: proposal.proposer,
            });
        }

        let pk = view_set.get_public_key(proposal.proposer)?;
        if self.signing_profile.is_gov5()
            && proposal
                .validator_changes
                .as_ref()
                .is_some_and(|changes| !changes.is_empty())
        {
            return Err(ConsensusError::H2V4ValidatorChangesUnsupported);
        }
        // Verify proposal signature covers (view, block_hash, changes_hash).
        let prop_msg = self.signing_profile.proposal_message(
            view,
            proposal.block_hash,
            &proposal.validator_changes,
        );
        if !self
            .signing_profile
            .verify_single(pk, &prop_msg, &proposal.signature)
        {
            return Err(ConsensusError::InvalidSignature {
                view,
                validator_index: proposal.proposer,
            });
        }

        // Track the exact signed message rather than only block_hash: validator
        // changes are part of the signature domain and two different change
        // sets for the same block are also equivocation. Record only after BLS
        // verification so a forged first message cannot poison the tracker.
        let proposal_commitment = B256::from(*blake3::hash(&prop_msg).as_bytes());
        let signed = SignedMessage {
            signed: prop_msg,
            signature: proposal.signature.to_bytes(),
        };
        if let Some((previous_commitment, previous_block_hash, first)) = self
            .proposal_equivocation_tracker
            .get(&proposal.proposer)
            .cloned()
            && previous_commitment != proposal_commitment
        {
            // Preserve the existing block-hash evidence shape for ordinary
            // double proposals. If only the signed changes differ, emit the
            // two distinct signed-message commitments instead.
            let (hash1, hash2) = if previous_block_hash != proposal.block_hash {
                (previous_block_hash, proposal.block_hash)
            } else {
                (previous_commitment, proposal_commitment)
            };
            tracing::warn!(target: "n42::cl::proposal", view,
                proposer = proposal.proposer, %hash1, %hash2,
                "proposal equivocation detected");
            self.emit_equivocation(
                EquivocationKind::Proposal,
                view,
                proposal.proposer,
                (hash1, hash2, first, signed),
            )?;
            return Ok(());
        }
        self.proposal_equivocation_tracker
            .entry(proposal.proposer)
            .or_insert((proposal_commitment, proposal.block_hash, signed));
        self.note_signed_proposal(view, proposal.block_hash);

        // Verify the justify_qc's aggregate BLS signature to prevent a Byzantine leader
        // from injecting a forged QC that manipulates honest nodes' locked_qc.
        // A view-0 justify is the genesis QC or refused
        // ([`Self::verify_justify`]).
        // Uses verify_qc_any_domain_or_known because justify_qc may be either a
        // prepare QC or commit QC. Exact locally persisted QCs remain usable after
        // restart even when their validator-changes signing-domain cache is empty.
        if !self.repeats_checked_qc(&proposal, &proposal.justify_qc) {
            self.verify_justify(&proposal.justify_qc).map_err(|e| {
                tracing::warn!(target: "n42::cl::proposal",
                    view, proposer = proposal.proposer, qc_view = proposal.justify_qc.view,
                    "rejecting proposal with invalid justify_qc: {e}"
                );
                e
            })?;
            if proposal.justify_qc.view > 0 {
                self.note_verified_qc(&proposal.justify_qc);
            }
        }

        if !self.round_state.is_safe_to_vote(&proposal.justify_qc) {
            return Err(ConsensusError::SafetyViolation {
                qc_view: proposal.justify_qc.view,
                locked_view: self.round_state.locked_qc().view,
            });
        }

        self.round_state.update_locked_qc(&proposal.justify_qc);
        // The proposer's signature and the justify verified, and the
        // proposal is safe: its own block is authenticated for its view. On
        // Profile 1 the first signed proposal of the view named it above.
        if !self.vote_rules.profile1 {
            self.note_verified_binding(proposal.block_hash, view);
        }

        // Chained mode: process piggybacked PrepareQC if present.
        if let Some(ref piggybacked_qc) = proposal.prepare_qc
            && !self.repeats_checked_qc(&proposal, piggybacked_qc)
        {
            #[cfg(test)]
            super::state_machine::count_verification();
            let verification = self
                .resolve_qc_validator_set(piggybacked_qc)
                .and_then(|set| {
                    super::quorum::verify_qc_with_profile(piggybacked_qc, set, self.signing_profile)
                });
            match verification {
                Ok(()) => {
                    tracing::debug!(target: "n42::cl::proposal",
                        view,
                        qc_view = piggybacked_qc.view,
                        "accepted piggybacked PrepareQC from proposal"
                    );
                    self.note_seen_qc(piggybacked_qc);
                    self.note_verified_qc(piggybacked_qc);
                    // AM48 1.2: the carrier is this view's proposal, so a QC
                    // up to the view is taken in place. A QC above it enters
                    // `qc.view + 1`, and this proposal, now for a view left,
                    // is not voted on.
                    if piggybacked_qc.view > view {
                        let piggybacked_qc = piggybacked_qc.clone();
                        match self.jump_to_verified_qc(&piggybacked_qc, view, QcDomain::Unknown) {
                            Ok(true) => return Ok(()),
                            Ok(false) => {}
                            Err(error) => {
                                tracing::debug!(target: "n42::cl::proposal", view,
                                    qc_view = piggybacked_qc.view, %error,
                                    "AM48 1.2: the entry on a piggybacked PrepareQC did not happen; nothing adopted");
                            }
                        }
                    } else {
                        self.round_state.update_locked_qc(piggybacked_qc);
                    }
                }
                Err(e) => {
                    // Invalid piggybacked QC is not fatal — the proposal itself is valid.
                    tracing::warn!(target: "n42::cl::proposal", view, error = %e, "rejected invalid piggybacked PrepareQC, ignoring");
                }
            }
        }

        // Apply validator changes from the leader's Proposal.
        // `Some(changes)` → leader has changes, replace local pending.
        // `None` → leader has no changes. Do NOT clear local pending —
        // this node may have pending changes from RPC that haven't been
        // included in a Proposal yet (the node wasn't leader). They will
        // be included when this node next becomes leader.
        const MAX_CHANGES_PER_PROPOSAL: usize = 4;
        let changes_hash = if let Some(ref changes) = proposal.validator_changes
            && !changes.is_empty()
        {
            if changes.len() > MAX_CHANGES_PER_PROPOSAL {
                return Err(ConsensusError::TooManyValidatorChanges {
                    count: changes.len(),
                    max: MAX_CHANGES_PER_PROPOSAL,
                });
            }
            let hash = crate::EpochManager::hash_changes(changes);
            self.epoch_manager.replace_pending_from_proposal(changes);
            hash
        } else {
            B256::ZERO
        };
        // Cache the proposal's changes_hash so the R2 commit-vote signing
        // path can include it.
        self.pending_changes_hashes
            .insert(proposal.block_hash, changes_hash);

        // Store pending tx_root_hash for future DA verification if present.
        if let Some(tx_root) = proposal.tx_root_hash {
            self.pending_tx_roots.insert(proposal.block_hash, tx_root);
        }

        self.round_state.enter_voting();
        self.view_timing.proposal_received = Some(std::time::Instant::now());

        // Trigger eager import in background (needed for finalization).
        self.emit(EngineOutput::ExecuteBlock(proposal.block_hash))?;

        // Every profile is import-gated: no Round-1 vote is signed before
        // the block's parent is known to be the justify QC's block (the
        // extends rule, HotStuff-2 Lemma 4.1). Gov5's H2 profile and Profile 1
        // (A13, AM19, AM23) also wait for this node's execution; the native
        // profile votes once an import reports the block with its parent.
        // The native optimistic vote (on the proposal alone, before the
        // block's parent was known) is gone: it signed for a block that did
        // not extend its justify (n42-52 ruling, 2026-12-09).
        //
        // N6 / P2P-OPEN row 3 (n42-52, swapped justify): the proposer's
        // signature covers (view, block, changes), not the justify. A
        // relayed copy of the same signed proposal may carry another valid
        // justify; this copy passed the whole rule above (proposer and
        // signature, justify verified, below the view, rank against the
        // lock), so its justify is kept as an alternative. The vote is cast
        // with the justify the block's parent matches, chosen at cast time
        // ([`Self::promote_matching_justify`]); a stale copy that arrived
        // first can no longer cost the genuine copy its Round-1 vote.
        let same_commitment = self.pending_proposal.as_ref().is_some_and(|pending| {
            pending.view == view && pending.block_hash == proposal.block_hash
        });
        if same_commitment {
            tracing::debug!(target: "n42::interop::h2v4", view, block_hash = %proposal.block_hash,
                justify_view = proposal.justify_qc.view,
                "repeated proposal: keeping its justify as an alternative");
            // One that is known not to be the block's parent can't be voted with.
            let fits = self.known_parent(proposal.block_hash).is_none_or(|parent| {
                parent == B256::ZERO || parent == proposal.justify_qc.block_hash
            });
            if fits && let Some(pending) = self.pending_proposal.as_mut() {
                note_alt_justify(
                    pending,
                    proposal.justify_qc.block_hash,
                    proposal.justify_qc.view,
                );
            }
        } else {
            self.pending_proposal = Some(super::state_machine::PendingProposal {
                view,
                block_hash: proposal.block_hash,
                justify_block: proposal.justify_qc.block_hash,
                justify_view: proposal.justify_qc.view,
                alt_justifies: Vec::new(),
            });
        }
        let checked = self.checked_parents.get(&proposal.block_hash).is_some();
        if self.refused_blocks.get(&proposal.block_hash).is_some() {
            tracing::warn!(target: "n42::interop::h2v4", view, block_hash = %proposal.block_hash, "Round-1 vote withheld: the deferred check refused the block");
        } else if self.round1_vote_evidence(proposal.block_hash) {
            // N4 as on the release path: a relayed copy of a proposal whose
            // vote was withheld (the lock rose above its justify) must not
            // release it here; `deferred_vote_is_safe` judges the justify
            // the vote would be cast with, after the swap.
            self.promote_matching_justify(proposal.block_hash);
            if !self.deferred_vote_is_safe() || !self.extends_justify(proposal.block_hash) {
                return Ok(());
            }
            tracing::info!(target: "n42::interop::h2v4", view, block_hash = %proposal.block_hash, checked, "import-gated vote: block evidence present and its parent is the justify block");
            self.send_vote(view, proposal.block_hash)?;
        } else {
            tracing::info!(target: "n42::interop::h2v4", view, block_hash = %proposal.block_hash, "import-gated vote: waiting for the block and its parent");
        }
        Ok(())
    }

    /// Processes a PrepareQC from the leader: validates the QC and sends a CommitVote.
    pub(super) fn process_prepare_qc(&mut self, pqc: PrepareQC) -> ConsensusResult<()> {
        let view = self.round_state.current_view();

        if pqc.view != view {
            return Err(ConsensusError::ViewMismatch {
                current: view,
                received: pqc.view,
            });
        }

        if pqc.qc.view != pqc.view {
            return Err(ConsensusError::ViewMismatch {
                current: pqc.view,
                received: pqc.qc.view,
            });
        }

        if pqc.qc.block_hash != pqc.block_hash {
            return Err(ConsensusError::BlockHashMismatch {
                expected: pqc.block_hash,
                got: pqc.qc.block_hash,
            });
        }

        let qc_set = self.resolve_qc_validator_set(&pqc.qc)?;
        super::quorum::verify_qc_with_profile(&pqc.qc, qc_set, self.signing_profile)?;
        self.note_seen_qc(&pqc.qc);
        self.note_verified_qc(&pqc.qc);
        self.round_state.update_locked_qc(&pqc.qc);
        self.round_state.enter_pre_commit();
        if self.lock_forks_from(&pqc.qc) {
            return Ok(());
        }

        if !self.is_local_validator_active_for_view(view) {
            tracing::debug!(
                target: "n42::cl::proposal",
                view,
                my_index = self.my_index,
                "observer (or stale my_index): skipping commit vote"
            );
            return Ok(());
        }

        // Defence in depth (n42-52 ruling 2026-12-09): no CommitVote for a
        // block this node knows does not extend the proposal it holds: its
        // known parent is none of the justify blocks the proposal's copies
        // carried here. Everything else is not judged (no proposal held: TC
        // entry, catch-up, restart; or the parent not known: an import that
        // has not completed or never will), so no honest R2 is held back.
        if let CommitAncestry::NotLinked(parent) = self.commit_vote_ancestry(view, pqc.block_hash) {
            tracing::warn!(target: "n42::cl::proposal", view, block_hash = %pqc.block_hash, %parent,
                "commit vote REFUSED: the certified block does not extend the proposal held here");
            return Ok(());
        }

        // Profile 1 (A13, AM19): the commit vote attests this node's own
        // execution of the block; held until it, `on_block_imported` re-enters
        // with the held PrepareQC. The lock above has already moved.
        if self.vote_rules.commit_vote_needs_own_execution()
            && !self.imported_blocks.contains(&pqc.block_hash)
        {
            tracing::info!(target: "n42::interop::h2v4", view, block_hash = %pqc.block_hash, "holding the commit vote until this node executes the block");
            self.held_prepare_qc = Some(pqc);
            return Ok(());
        }

        tracing::debug!(target: "n42::cl::proposal", view, block_hash = %pqc.block_hash, "received valid PrepareQC, sending commit vote");

        // devlog-283: the commit vote must extend the committed head.
        if !self.committed_head_gate("commit_vote", view, pqc.block_hash, || {
            super::state_machine::HeadHeld::Commit(Box::new(pqc.clone()))
        }) {
            return Ok(());
        }

        if !self.round_state.may_commit_vote_in(view) {
            tracing::warn!(target: "n42::cl::proposal", view,
                last_commit_voted = self.round_state.last_commit_voted_view(),
                timeout_view = self.round_state.last_timeout_view(),
                "suppressed commit vote (already commit-voted or timed out in this view, E7a)");
            return Ok(());
        }
        // AM35: the block (and its unpersisted ancestors) is durable here
        // before the lock that names it, and both before the R2 signature. A
        // whole-set power loss can then never leave a durable lock on a block
        // that no member can produce.
        // Persist before signing for the same crash-safety reason as R1. The
        // lock goes before the R2 record: losing it is what a restart must
        // not be able to do.
        if let Some(missing) = self.persist_before_commit_vote(view, pqc.block_hash, "follower")? {
            tracing::info!(target: "n42::cl::proposal", view, block_hash = %pqc.block_hash, %missing, "holding the commit vote until the block can be made durable");
            self.held_prepare_qc = Some(pqc);
            return Ok(());
        }

        // Bind this R2 commit-vote signature to the same changes_hash the
        // leader's proposal carried.
        let changes_hash = self.cached_changes_hash(&pqc.block_hash);
        let commit_msg = self
            .signing_profile
            .commit_message(view, pqc.block_hash, changes_hash);
        let commit_sig =
            self.sign_consensus_message(Signs::CommitVote(view, pqc.block_hash), &commit_msg)?;
        self.note_signed_for(view, OwnKind::CommitVote, pqc.block_hash);
        let leader = self.leader_index_for_view(view);

        let commit_vote = n42_primitives::consensus::CommitVote {
            view,
            block_hash: pqc.block_hash,
            voter: self.my_index,
            signature: commit_sig,
        };

        self.view_timing.commit_vote_sent = Some(std::time::Instant::now());
        self.emit(EngineOutput::SendToValidator(
            leader,
            ConsensusMessage::CommitVote(commit_vote),
        ))
    }

    /// Whether a CommitVote on `block_hash` in `view` is known not to
    /// extend the proposal held here (see `process_prepare_qc`).
    pub(super) fn commit_vote_ancestry(
        &self,
        view: ViewNumber,
        block_hash: B256,
    ) -> CommitAncestry {
        // A Round-1 vote this node cast for the block passed the extends rule.
        if self
            .round1_vote_justify_views
            .get(&view)
            .is_some_and(|(voted, _)| *voted == block_hash)
        {
            return CommitAncestry::Linked;
        }
        // Without the proposal for the block (restart, catch-up, a proposal
        // never seen, a TC entry) this node cannot judge the ancestry.
        let Some(pending) = self
            .pending_proposal
            .as_ref()
            .filter(|pending| pending.view == view && pending.block_hash == block_hash)
        else {
            return CommitAncestry::Linked;
        };
        // Without a genesis hash a genesis justify has nothing to compare with.
        if pending.justify_block == B256::ZERO && self.genesis_hash().is_none() {
            return CommitAncestry::Linked;
        }
        // A parent not known here (the import has not completed, or never
        // will: Syncing, an EL error, a restart) is not judged.
        let Some(parent) = self.known_parent(block_hash) else {
            return CommitAncestry::Linked;
        };
        // The proposer's signature does not cover the justify: a relayed
        // copy may carry another one. A parent any kept copy's justify names
        // links.
        let links = |justify_block: B256| {
            justify_block == parent
                || (justify_block == B256::ZERO && self.genesis_hash() == Some(parent))
        };
        if links(pending.justify_block)
            || pending.alt_justifies.iter().any(|(block, _)| links(*block))
        {
            CommitAncestry::Linked
        } else {
            CommitAncestry::NotLinked(parent)
        }
    }

    /// The chain's genesis block hash, known on H2-v4 only.
    fn genesis_hash(&self) -> Option<B256> {
        match self.signing_profile {
            ConsensusSigningProfile::H2V4(identity) => Some(identity.genesis_hash),
            _ => None,
        }
    }

    /// The block's parent as an import or the deferred check reported it.
    pub(super) fn known_parent(&self, block_hash: B256) -> Option<B256> {
        self.imported_parents
            .get(&block_hash)
            .or_else(|| self.checked_parents.get(&block_hash))
            .copied()
    }

    /// Sends a Round 1 vote for the given view and block hash.
    ///
    /// Checks `last_voted_view` to prevent double-voting after crash recovery
    /// (fundamental BFT safety invariant).
    pub(super) fn send_vote(&mut self, view: ViewNumber, block_hash: B256) -> ConsensusResult<()> {
        // AM34 item 3: no vote is signed for the last view.
        if !crate::validator::certifiable_view(view) {
            tracing::error!(target: "n42::cl::proposal", view, "view 2^64-1 reached, not voting (AM34)");
            return Ok(());
        }
        if !self.is_local_validator_active_for_view(view) {
            tracing::debug!(
                target: "n42::cl::proposal",
                view,
                my_index = self.my_index,
                "observer (or stale my_index): skipping vote"
            );
            return Ok(());
        }
        if !self.round_state.may_vote_in(view) {
            self.log_abstaining();
            tracing::warn!(
                target: "n42::cl::proposal",
                view,
                last_voted = self.round_state.last_voted_view(),
                timeout_view = self.round_state.last_timeout_view(),
                vote_floor = self.round_state.vote_floor(),
                catching_up = self.round_state.votes_suspended(),
                "suppressed vote (already voted, timed out (E7a), in catch-up (AM42) or under the vote floor (AM43))"
            );
            return Ok(());
        }
        // devlog-283: the vote must extend the committed head.
        if !self.committed_head_gate("round1", view, block_hash, || {
            super::state_machine::HeadHeld::Round1 {
                view,
                block: block_hash,
            }
        }) {
            return Ok(());
        }
        // Record BEFORE signing/sending so a crash between record and send is safe
        // (we err on the side of not voting rather than double-voting). The
        // vote_log fsync MUST succeed before we sign — otherwise a crash after
        // signing but before record could let the recovered node re-vote.
        // The v1.4 entry record for `view` is durable before the watermark.
        self.ensure_view_entry_durable(view)?;
        self.round_state.record_vote(view);
        self.vote_log.record_vote(view)?;

        // AM38 item 6: remember the justify view behind this vote for the
        // outer node's header-view check.
        if let Some(pending) = self.pending_proposal.as_ref()
            && pending.view == view
            && pending.block_hash == block_hash
        {
            self.round1_vote_justify_views
                .insert(view, (block_hash, pending.justify_view));
        }

        let leader = self.leader_index_for_view(view);
        let vote_msg = self.signing_profile.vote_message(view, block_hash);
        let vote_sig = self.sign_consensus_message(Signs::Vote(view, block_hash), &vote_msg)?;
        self.note_signed_for(view, OwnKind::Vote, block_hash);

        let vote = n42_primitives::consensus::Vote {
            view,
            block_hash,
            voter: self.my_index,
            signature: vote_sig,
        };

        tracing::info!(target: "n42::cl::proposal", view, %block_hash, voter = self.my_index, target_leader = leader, "sending vote to leader");
        self.view_timing.vote_sent = Some(std::time::Instant::now());
        self.emit(EngineOutput::SendToValidator(
            leader,
            ConsensusMessage::Vote(vote),
        ))
    }

    /// Handles the BlockImported event from the orchestrator.
    ///
    /// Releases the matching deferred Round-1 vote (every profile) and a
    /// commit vote held for this block.
    pub(super) fn on_block_imported(
        &mut self,
        block_hash: B256,
        parent_hash: Option<B256>,
    ) -> ConsensusResult<()> {
        // Profile 1: only this node's execution of the block, reported with
        // its parent, is vote evidence; block data alone (cached, or voted on
        // a builder's check) is not.
        if parent_hash.is_none() && self.vote_rules.round1_needs_execution() {
            tracing::debug!(target: "n42::interop::h2v4", %block_hash, "block data without its execution: not vote evidence on Profile 1");
            return Ok(());
        }
        if self.imported_blocks.insert(block_hash) {
            if self.imported_block_fifo.len() >= MAX_IMPORTED_BLOCKS {
                self.evict_oldest_imported_block();
            }
            self.imported_block_fifo.push_back(block_hash);
        }
        // Store parent evidence only while the corresponding import evidence
        // is live. This keeps both caches under the same FIFO bound, including
        // duplicate/late notifications around eviction.
        if self.imported_blocks.contains(&block_hash) {
            if let Some(parent_hash) = parent_hash {
                self.imported_parents.insert(block_hash, parent_hash);
            }
        } else {
            self.imported_parents.remove(&block_hash);
        }
        self.retry_withheld_certificate();

        // devlog-283: an import can resolve a held vote's ancestry, and its header
        // may carry a commit: both before the votes that wait for it.
        self.committed_head.note_block(block_hash);
        self.release_import_gated_vote(block_hash)?;

        // The commit vote held for this block's execution (Profile 1).
        if self
            .held_prepare_qc
            .as_ref()
            .is_some_and(|held| held.block_hash == block_hash)
            && let Some(held) = self.held_prepare_qc.take()
            && held.view == self.round_state.current_view()
        {
            tracing::info!(target: "n42::interop::h2v4", view = held.view, %block_hash, "block executed, casting the held commit vote");
            self.process_prepare_qc(held)?;
        }
        self.retry_pending_committed_heads();
        self.recheck_committed_head()
    }

    /// AM35: the data of `block_hash` is now staged where the vote log can
    /// make it durable. Retries an R2 vote held for it: the follower's
    /// PrepareQC (which re-holds while Profile 1 still waits for the import)
    /// or the leader's self-vote.
    pub(super) fn on_block_data_staged(&mut self, block_hash: B256) -> ConsensusResult<()> {
        let view = self.round_state.current_view();
        if self.held_self_commit_vote == Some((view, block_hash)) {
            self.held_self_commit_vote = None;
            tracing::info!(target: "n42::cl::proposal", view, %block_hash, "block data staged, casting the held leader commit self-vote");
            return self.cast_leader_commit_self_vote(view, block_hash);
        }
        // A commit vote still waiting for this node's execution (Profile 1)
        // is released by the import, not by data.
        let awaits_execution = self.vote_rules.commit_vote_needs_own_execution()
            && !self.imported_blocks.contains(&block_hash);
        if !awaits_execution
            && self
                .held_prepare_qc
                .as_ref()
                .is_some_and(|held| held.block_hash == block_hash && held.view == view)
            && let Some(held) = self.held_prepare_qc.take()
        {
            tracing::debug!(target: "n42::cl::proposal", view, %block_hash, "block data staged, retrying the held commit vote");
            return self.process_prepare_qc(held);
        }
        Ok(())
    }

    /// The import-gated Round-1 vote on the pending proposal for
    /// `block_hash`, once [`Self::round1_vote_evidence`] holds (execution-
    /// gated profiles: gov5 H2 and Profile 1). The one place this vote is
    /// released after the proposal arrived.
    pub(super) fn release_import_gated_vote(&mut self, block_hash: B256) -> ConsensusResult<()> {
        if self.refused_blocks.get(&block_hash).is_none()
            && self.round1_vote_evidence(block_hash)
            && let Some(pending) = self.pending_proposal.as_ref()
            && pending.view == self.round_state.current_view()
            && pending.block_hash == block_hash
            && self.round_state.may_vote_in(pending.view)
        {
            let view = pending.view;
            self.promote_matching_justify(block_hash);
            if self.deferred_vote_is_safe() && self.extends_justify(block_hash) {
                // A follower (observer) runs the same gate but never signs;
                // say so instead of claiming a vote went out.
                if self.is_local_validator_active_for_view(view) {
                    tracing::info!(target: "n42::interop::h2v4", view, %block_hash, "import-gated vote: execution validated, sending vote");
                } else {
                    tracing::debug!(target: "n42::interop::h2v4", view, %block_hash, "execution validated; observer, no vote");
                }
                self.send_vote(view, block_hash)?;
            }
        }
        Ok(())
    }

    /// Profile 1: the deferred check passed for `block_hash`. Records the
    /// verdict ("Checked") and sends no vote of its own: a check that passes
    /// before the import releases nothing (the vote waits for the import's
    /// Valid). When the import is already in, both halves of the evidence
    /// are now present and the import-gated vote goes out through the same
    /// gate as the import's ([`Self::release_import_gated_vote`]); otherwise
    /// the import releases it when it lands.
    pub(super) fn on_block_checked(
        &mut self,
        block_hash: B256,
        parent_hash: B256,
    ) -> ConsensusResult<()> {
        if !self.vote_rules.round1_needs_execution()
            || self.refused_blocks.get(&block_hash).is_some()
        {
            return Ok(());
        }
        self.checked_parents.insert(block_hash, parent_hash);
        // devlog-283: as after an import.
        self.committed_head.note_block(block_hash);
        self.release_import_gated_vote(block_hash)?;
        self.retry_pending_committed_heads();
        self.recheck_committed_head()
    }

    /// Whether this node holds the evidence a Round-1 vote on `block_hash`
    /// needs (execution-gated profiles; the refusal is checked apart).
    ///
    /// Always this node's import of the block (`new_payload` Valid; on
    /// Profile 1 only an import reported with its parent counts). Profile 1
    /// with the deferred check ([`Self::round1_check_required`]) also needs
    /// the check's definite "Checked" verdict: a check that was not
    /// decidable yet ("Retry") is run again by the node once its missing
    /// input arrives, and the import must not vote on a block that check
    /// would refuse. A block whose check never becomes decidable gets no
    /// Round-1 vote here; the view timer is untouched, so the view still
    /// times out and the round moves on without this vote.
    pub(super) fn round1_vote_evidence(&self, block_hash: B256) -> bool {
        let imported = self.imported_blocks.contains(&block_hash);
        if self.vote_rules.round1_needs_execution() && self.round1_check_required {
            return imported && self.checked_parents.get(&block_hash).is_some();
        }
        imported
    }

    /// Profile 1: the deferred check refused `block_hash`; its Round-1 vote
    /// is withheld from now on.
    pub(super) fn on_block_refused(&mut self, block_hash: B256) {
        if self.vote_rules.round1_needs_execution() {
            self.checked_parents.remove(&block_hash);
            self.refused_blocks.insert(block_hash, ());
        }
    }

    /// N4: the HotStuff-2 voting rule again when a deferred Round-1 vote is
    /// released. The lock can rise between the proposal and its import (a
    /// later verified QC, AM38 item 1). The vote stays safe when the justify
    /// is at or above the new lock, or when the lock is on the proposal's
    /// own block or on its justify block (the proposal extends the lock; a
    /// PrepareQC of this very proposal arriving before its import is the
    /// common case, gov5 `round2_gate`). Otherwise it is withheld.
    pub(super) fn deferred_vote_is_safe(&self) -> bool {
        let Some(pending) = self.pending_proposal.as_ref() else {
            return true;
        };
        let locked = self.round_state.locked_qc();
        let locked_view = locked.view;
        if pending.justify_view >= locked_view
            || locked.block_hash == pending.block_hash
            || locked.block_hash == pending.justify_block
        {
            return true;
        }
        tracing::warn!(target: "n42::interop::h2v4",
            view = pending.view,
            block_hash = %pending.block_hash,
            justify_view = pending.justify_view,
            locked_view,
            "deferred Round-1 vote withheld: the lock rose above the proposal's justify"
        );
        false
    }

    /// P2P-OPEN row 3 (n42-52, swapped justify): before the Round-1 vote in
    /// the pending proposal's view, makes the justify the vote is cast with
    /// the one the block's parent matches, when the current one does not
    /// and a kept alternative does (the highest view among those that
    /// match). A genesis justify is swapped like any other (#169 review
    /// L2: kept, N4 would refuse it once a relayed genuine copy raised the
    /// lock); the target is never genesis, since its block must be the
    /// known non-zero parent. Every alternative passed the full proposal rule when it
    /// arrived; the extends rule, N4 ([`Self::deferred_vote_is_safe`]), the
    /// vote order, the floor and has-voted are all run again by the caller
    /// and by `send_vote` after this. The vote signs (view, block) only and
    /// the vote log keeps the view: a swap changes no signed or journalled
    /// bytes. No swap once a Round-1 vote in the view was cast.
    pub(super) fn promote_matching_justify(&mut self, block_hash: B256) {
        let voted_view = self.round_state.last_voted_view();
        let Some(parent) = self.known_parent(block_hash) else {
            return;
        };
        let Some(pending) = self.pending_proposal.as_mut() else {
            return;
        };
        if pending.block_hash != block_hash
            || voted_view >= pending.view
            || parent == B256::ZERO
            || pending.justify_block == parent
        {
            return;
        }
        let Some(index) = pending
            .alt_justifies
            .iter()
            .enumerate()
            .filter(|(_, (block, _))| *block == parent)
            .max_by_key(|(_, (_, alt_view))| *alt_view)
            .map(|(index, _)| index)
        else {
            return;
        };
        let (alt_block, alt_view) = pending.alt_justifies[index];
        pending.alt_justifies[index] = (pending.justify_block, pending.justify_view);
        tracing::info!(target: "n42::interop::h2v4",
            view = pending.view, %block_hash,
            from_view = pending.justify_view, to_view = alt_view,
            "P2P-OPEN row 3: Round-1 vote uses the relayed copy's justify the block's parent matches"
        );
        pending.justify_block = alt_block;
        pending.justify_view = alt_view;
    }

    /// The extends rule: a proposal's block has to be a child of the block its
    /// justify QC certifies. `is_safe_to_vote` compares views only, so without
    /// this a leader that never imported the certified block can propose a
    /// sibling of it from a stale head — and a quorum that votes on views
    /// alone commits that sibling next to a block it already committed. gov5
    /// refuses exactly this (`extendsJustify`); it wedges instead when a
    /// Rust quorum does not.
    ///
    /// A genesis justify names no block: on H2-v4, where the engine knows the
    /// genesis hash, the block's parent must be genesis. The other profiles
    /// carry no genesis hash and have nothing to compare with. Either way the
    /// vote still waits for an import that reports the block with a parent:
    /// parentless evidence (block data alone, `N42_COLOCATED_VOTE`) never
    /// releases a vote, not even in the first view (#166 delta review
    /// LOW-2). An unknown parent abstains on every profile: the vote waits
    /// until an import reports the parent (n42-52 ruling 2026-12-09; before,
    /// only Profile 1 abstained and the native profile voted on the proposal
    /// alone).
    pub(super) fn extends_justify(&self, block_hash: B256) -> bool {
        let Some(pending) = self.pending_proposal.as_ref() else {
            return true;
        };
        if pending.justify_block == B256::ZERO {
            let Some(parent) = self.known_parent(block_hash) else {
                return false;
            };
            if let Some(genesis) = self.genesis_hash()
                && parent != genesis
            {
                tracing::warn!(target: "n42::interop::h2v4",
                    view = pending.view, %block_hash, %parent, %genesis,
                    "import-gated vote REFUSED: the justify is the genesis QC and the block's parent is not genesis"
                );
                return false;
            }
            return true;
        }
        let Some(parent) = self.known_parent(block_hash) else {
            // The block's parent has to be the justify block, so a parent
            // not known here abstains, on every profile (AM19 for Profile 1;
            // n42-52 ruling 2026-12-09 for the others). The vote is released
            // when an import reports the parent.
            tracing::debug!(target: "n42::interop::h2v4",
                view = pending.view, %block_hash,
                "import-gated vote withheld: the block's parent is not known here"
            );
            return false;
        };
        // A zero parent is no parent: it cannot be the justify block.
        if parent == B256::ZERO {
            return false;
        }
        if parent != pending.justify_block {
            tracing::warn!(target: "n42::interop::h2v4",
                view = pending.view, %block_hash, %parent, justify_block = %pending.justify_block,
                "import-gated vote REFUSED: proposal does not extend its justify QC's block"
            );
            return false;
        }
        true
    }

    /// Drops the oldest import evidence, skipping the hash a deferred H2 vote is
    /// still waiting on.
    ///
    /// The block whose import releases the pending vote is not necessarily the
    /// most recent one imported: catching up delivers a burst of blocks, and 64
    /// of them are enough to push the awaited hash out. Losing that entry is
    /// terminal for the view rather than merely wasteful — the orchestrator
    /// deduplicates both block data and eager imports, so no second
    /// `BlockImported` ever arrives for a hash reth already executed, and the
    /// vote is never released. Rotating the live hash to the back keeps the
    /// cache bounded (by at most one extra entry) without stranding it.
    fn evict_oldest_imported_block(&mut self) {
        let live = self
            .pending_proposal
            .as_ref()
            .map(|pending| pending.block_hash);
        for _ in 0..self.imported_block_fifo.len() {
            let Some(oldest) = self.imported_block_fifo.pop_front() else {
                return;
            };
            if Some(oldest) == live {
                self.imported_block_fifo.push_back(oldest);
                continue;
            }
            self.imported_blocks.remove(&oldest);
            self.imported_parents.remove(&oldest);
            return;
        }
    }
}

/// The verdict of [`ConsensusEngine::commit_vote_ancestry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitAncestry {
    /// The block links, or this node cannot judge: the CommitVote may go out.
    Linked,
    /// The block's known parent does not link: no CommitVote.
    NotLinked(B256),
}

/// Keeps a relayed copy's verified justify as an alternative of `pending`
/// (P2P-OPEN row 3): at most [`MAX_ALT_JUSTIFIES`], no duplicates, and when
/// full one replaces the lowest-view alternative only if its own view is
/// strictly higher (a stale QC never pushes out a newer one).
pub(super) fn note_alt_justify(
    pending: &mut super::state_machine::PendingProposal,
    justify_block: B256,
    justify_view: ViewNumber,
) {
    use super::state_machine::MAX_ALT_JUSTIFIES;
    if (pending.justify_block, pending.justify_view) == (justify_block, justify_view)
        || pending
            .alt_justifies
            .contains(&(justify_block, justify_view))
    {
        return;
    }
    if pending.alt_justifies.len() < MAX_ALT_JUSTIFIES {
        pending.alt_justifies.push((justify_block, justify_view));
        return;
    }
    if let Some((index, (_, lowest))) = pending
        .alt_justifies
        .iter()
        .enumerate()
        .min_by_key(|(_, (_, view))| *view)
        && *lowest < justify_view
    {
        pending.alt_justifies[index] = (justify_block, justify_view);
    }
}
