use n42_primitives::consensus::{
    ConsensusMessage, NewView, TimeoutCertificate, TimeoutMessage, ViewNumber,
};

use super::own_signature::Signs;
use super::qc_adopt::QcDomain;
use super::quorum::TimeoutCollector;
use super::round::Phase;
use super::state_machine::{AuthenticatedVoteProof, ConsensusEngine, EngineOutput};
use crate::error::{ConsensusError, ConsensusResult};

/// AM34 item 3: the refusal of a timeout or TC for view 2^64-1.
fn am34_invalid_tc(view: u64) -> ConsensusError {
    ConsensusError::InvalidTC {
        view,
        reason: super::quorum::AM34_LAST_VIEW.to_string(),
    }
}

impl ConsensusEngine {
    /// Verifies and collects a timeout vote for a bounded future view.
    ///
    /// A lone future timeout never changes the local view. Any receiver may aggregate a quorum of distinct, verified timeout
    /// signatures into a TC and advance. Validator-set lookup is strict so an
    /// unstaged future epoch can never be verified using the current set as a
    /// fallback.
    pub(super) fn collect_future_timeout(
        &mut self,
        timeout: TimeoutMessage,
        proof: Option<AuthenticatedVoteProof>,
    ) -> ConsensusResult<bool> {
        let current_view = self.round_state.current_view();
        if !crate::validator::certifiable_view(timeout.view) {
            return Err(am34_invalid_tc(timeout.view));
        }
        if timeout.view <= current_view
            || timeout.view > current_view.saturating_add(super::state_machine::FUTURE_VIEW_WINDOW)
        {
            return Ok(false);
        }

        let Some(view_set) = self
            .epoch_manager
            .known_validator_set_for_view(timeout.view)
            .cloned()
        else {
            tracing::debug!(target: "n42::cl::timeout",
                current_view,
                timeout_view = timeout.view,
                "buffering future timeout without aggregating: validator set is not known exactly"
            );
            return Ok(false);
        };
        // The view a TC for this timeout leads to (sync standard 10.2).
        let next_view = self.view_after_tc(timeout.view);
        let Some(next_view_set) = self
            .epoch_manager
            .known_validator_set_for_view(next_view)
            .cloned()
        else {
            tracing::debug!(target: "n42::cl::timeout",
                current_view,
                timeout_view = timeout.view,
                next_view,
                "buffering future timeout without aggregating: next-view validator set is not known exactly"
            );
            return Ok(false);
        };

        let pk = view_set.get_public_key(timeout.sender)?;
        if !self.timeout_signature_holds(pk, &timeout, proof) {
            // Nothing a forged message carries is used, a real high QC
            // included.
            return Err(ConsensusError::InvalidSignature {
                view: timeout.view,
                validator_index: timeout.sender,
            });
        }
        self.verify_embedded_qc(&timeout.high_qc)?;
        self.note_verified_qc(&timeout.high_qc);

        let next_leader = self.leader_in_set(next_view, &next_view_set);
        let local_timeout_index = view_set.index_of_public_key(&self.local_public_key);
        let local_next_index = next_view_set.index_of_public_key(&self.local_public_key);
        if local_timeout_index != Some(timeout.sender) && local_next_index != Some(next_leader) {
            self.emit(EngineOutput::SendToValidator(
                next_leader,
                ConsensusMessage::Timeout(timeout.clone()),
            ))?;
        }

        let recovery_timeout = timeout.clone();
        let collector = self
            .future_timeout_collectors
            .entry(timeout.view)
            .or_insert_with(|| TimeoutCollector::new(timeout.view, view_set.len()));
        match collector.add_verified_timeout(timeout.sender, timeout.signature, timeout.high_qc) {
            Ok(()) => {}
            Err(ConsensusError::DuplicateVote { .. }) => return Ok(false),
            Err(error) => return Err(error),
        }

        let quorum_size = view_set.quorum_size();
        if !collector.has_quorum(quorum_size) {
            // Match gov5's weak synchronizer: f+1 distinct verified reports
            // include an honest validator. Join that bounded, known view;
            // this does not install a QC or TC and does not commit a block.
            let threshold = view_set.fault_tolerance() as usize + 1;
            if !collector.has_quorum(threshold) || local_timeout_index.is_none() {
                return Ok(false);
            }
            let recovery_view = recovery_timeout.view;
            // v1.4 entry record: the f+1 verified Timeouts are this join's
            // certificate (a JC with every entry in `recovery_view`).
            match collector.build_join_certificate(threshold) {
                Ok(jc) => {
                    self.offer_entry_certificate(super::view_entry::EntryCertificate::Jc(jc));
                }
                Err(error) => {
                    tracing::warn!(target: "n42::cl::timeout", view = recovery_view, %error,
                        "f+1 join without a join certificate");
                }
            }
            // The entry arms the anchored deadline (AM46a); when this member
            // then joins below, `on_timeout` replaces that arm with `now +
            // base_eff`, unanchored, before it journals and signs
            // Timeout(recovery_view) (n42-52 ruling, gap 2 on AM46). If the
            // journal write fails, nothing is signed and that base arm
            // stays, so the next expiry retries (the refined ruling leaves
            // this arm to the implementation). An entry that does not join
            // keeps the arm the entry made (unanchored when this member
            // already sent a Timeout at or above the view).
            self.note_entering(recovery_view);
            self.advance_to_view(recovery_view)?;
            // Buffered certificates may already have advanced beyond the
            // target. Do not time out that newer view on this older report.
            if self.current_view() != recovery_view {
                return Ok(true);
            }
            // Counting this report may already complete f+1 current-view
            // Timeouts and join (AM33(b), `process_timeout`); otherwise join
            // here on the future collector's f+1 verified reports.
            self.process_timeout(recovery_timeout)?;
            if self.current_view() == recovery_view && self.may_join_timeouts(recovery_view) {
                self.on_timeout()?;
            }
            return Ok(true);
        }

        let tc = collector.build_tc_with_profile(&view_set, self.signing_profile)?;
        self.future_timeout_collectors.remove(&timeout.view);
        tracing::info!(target: "n42::cl::timeout",
            local_view = current_view,
            timeout_view = timeout.view,
            next_view,
            "future timeout quorum formed a TC; recovering split-view validators"
        );
        self.advance_with_tc(tc, next_view)?;
        Ok(true)
    }

    /// Verifies a QC embedded in a timeout or NewView message.
    ///
    /// The genesis QC (view 0, zero block hash, no signer) certifies nothing and
    /// needs no signature: an honest member that is locked on nothing yet reports
    /// it, and its Timeout counts like any other (ruling 52 (e)), whatever this
    /// node's lock. It can't lower that lock: only a QC of a higher view replaces
    /// one. Any other QC of view 0 is refused.
    ///
    /// The R2 commit-domain fallback in `verify_qc_any_domain_or_known` reads the
    /// cached `changes_hash` for this QC's block; on cache miss it falls back
    /// to zero (acceptable: a TC's high_qc usually points at an already
    /// committed block whose proposal is no longer in the pending cache).
    fn verify_embedded_qc(
        &self,
        qc: &n42_primitives::consensus::QuorumCertificate,
    ) -> ConsensusResult<()> {
        if qc.view == 0 {
            if qc.block_hash == alloy_primitives::B256::ZERO && qc.signers.not_any() {
                return Ok(());
            }
            return Err(crate::error::ConsensusError::InvalidQC {
                view: 0,
                reason: "a QC of view 0 that is not the genesis QC".to_string(),
            });
        }
        self.verify_qc_any_domain_or_known(qc)
    }

    /// Handles a view timeout triggered by the pacemaker.
    pub fn on_timeout(&mut self) -> ConsensusResult<()> {
        // AM50 item 3a: re-checked before and after (second review N2);
        // after a failed re-check nothing is signed.
        self.with_restore_recheck(Self::on_timeout_unguarded)
    }

    fn on_timeout_unguarded(&mut self) -> ConsensusResult<()> {
        self.check_signing_profile()?;
        self.retry_withheld_certificate();
        let view = self.round_state.current_view();

        // AM34 item 3: a TC for the last view is invalid, so no timeout is
        // signed for it.
        if !crate::validator::certifiable_view(view) {
            tracing::error!(target: "n42::cl::timeout", view, "view 2^64-1 reached, not signing a timeout (AM34)");
            self.arm_view_timer(view);
            return Ok(());
        }

        // Profile 1: never a Timeout below one already signed (a restart
        // from a stale snapshot below its journalled Timeout): the timer is
        // re-armed, but nothing is signed and `c` stays. The phase marks the
        // view as left (no proposal from it), and the log line is written
        // once. The view-cert R3(a) pull moves the node on. Other lines have
        // no such pull and keep re-signing, so a whole-set restart below the
        // journal still forms a TC there.
        if self.vote_rules.profile1 && self.round_state.last_timeout_view() > view {
            if self.round_state.phase() != Phase::TimedOut {
                tracing::debug!(target: "n42::cl::timeout", view, timeout_view = self.round_state.last_timeout_view(), "view timed out below the journalled Timeout; nothing signed");
                self.round_state.mark_timed_out();
            }
            self.arm_timeout_repeat_timer(view);
            return Ok(());
        }

        // Observer guard: if our local key is not a validator for this view
        // (or my_index is stale and points at someone else's key), do not
        // broadcast a timeout. Sending one would carry our signature under
        // a foreign sender index, fail BLS verification on every receiver,
        // and stall the network.
        if !self.is_local_validator_active_for_view(view) {
            tracing::debug!(
                target: "n42::cl::timeout",
                view,
                my_index = self.my_index,
                "observer (or stale my_index): skipping timeout broadcast"
            );
            self.round_state.timeout();
            self.arm_view_timer(view);
            return Ok(());
        }

        if self.round_state.phase() == Phase::TimedOut {
            // Already timed out in this view: reset pacemaker and re-broadcast timeout.
            // Re-broadcasting ensures validators who missed the first message (network
            // jitter, late join) can still collect our vote for TC formation.
            tracing::warn!(target: "n42::cl::timeout", view, "view timed out (repeat, re-broadcasting timeout)");
            // Profile 1: the repeat comes every base, not every timeout(c).
            self.arm_timeout_repeat_timer(view);
            let timeout_msg = if self.signs_nothing() {
                None
            } else {
                Some(self.sign_and_emit_timeout(view)?)
            };

            // The view's first signing counts this node's own Timeout
            // (`give_up_view`). When that signing failed (the journal write
            // or the broadcast), this repeat is the first Timeout the node
            // signs in the view and nothing has counted it: count it now,
            // once, so a TC can form here from it and 2f others.
            let counted = match timeout_msg
                .and_then(|timeout_msg| self.count_own_timeout(view, timeout_msg))
            {
                Some(Ok(())) => return Ok(()),
                // The count failed: the quorum check below still runs (it
                // is the retry of a TC whose formation failed earlier).
                Some(Err(error)) => Err(error),
                None => Ok(()),
            };

            // Check if quorum was reached while we were waiting (messages may have
            // arrived between repeats). A quorum can advance even without the next leader.
            let quorum_size = self.validator_set_for_view(view).quorum_size();
            let next_view = self.view_after_tc(view);
            if let Some(ref collector) = self.timeout_collector
                && collector.view() == view
                && collector.has_quorum(quorum_size)
            {
                self.try_form_tc_and_advance(view, next_view)?;
            }
            return counted;
        }

        tracing::warn!(target: "n42::cl::timeout", view, "view timed out");
        self.log_abstaining();
        self.round_state.timeout();

        // Reset pacemaker BEFORE processing to prevent the select! loop from spinning
        // on a deadline that stays in the past. If process_timeout forms a TC and calls
        // advance_to_view, the pacemaker will be reset again — a harmless double reset.
        // The re-armed timer is the first repeat's (base on Profile 1).
        // It stands when the Timeout below fails to be journalled and
        // signed, on a timer expiry and in a join alike: the next expiry
        // retries.
        self.arm_timeout_repeat_timer(view);

        self.give_up_view(view)
    }

    /// Leaves `view` with this node's Timeout: clears the view's pending block
    /// data, keeps the timeouts already collected, and journals, signs and
    /// sends Timeout(view), then counts it. Shared by the timer path and the
    /// AM42 announce, which differ only in the timer and the back-off count.
    pub(super) fn give_up_view(&mut self, view: ViewNumber) -> ConsensusResult<()> {
        // Clear pending block data: similar to Tendermint's "prevote nil".
        // Import evidence is kept (see `advance_to_view_reserved`): it states facts
        // about blocks, not about this view.
        self.pending_proposal = None;

        // Preserve any timeouts already collected from validators who timed out before us.
        // Unconditional replacement would discard those votes, potentially preventing
        // quorum from ever being reached (permanent stall).
        let n_validators = self.validator_set_for_view(view).len();
        self.timeout_collector
            .get_or_insert_with(|| TimeoutCollector::new(view, n_validators));

        // Ruling 52 (h): the view is left, but no Timeout is signed. The others
        // form the TC; a floor needs 2f+1 of them anyway. After a found fork alike.
        if self.signs_nothing() {
            return Ok(());
        }
        let timeout_msg = self.sign_and_emit_timeout(view)?;
        // AM42 item 5: the Timeout was emitted above, before it is counted
        // here; a TC it completes moves the view, and the message (naming
        // `view`) still leaves the node.
        self.process_timeout(timeout_msg)
    }

    /// Counts this node's own Timeout of `view`, just signed and sent again,
    /// unless the view's collector already holds it (`None`: held, nothing
    /// done). The view's first signing counts it in `give_up_view`; every
    /// later signing (the timer repeat, the AM42 announce) calls this, so a
    /// Timeout whose first signing failed still counts toward this node's
    /// own TC.
    /// `process_timeout` forms the TC on a quorum; the phase is already
    /// TimedOut, so it joins nothing.
    pub(super) fn count_own_timeout(
        &mut self,
        view: ViewNumber,
        timeout_msg: TimeoutMessage,
    ) -> Option<ConsensusResult<()>> {
        let held = self
            .timeout_collector
            .as_ref()
            .is_some_and(|collector| collector.view() == view && collector.holds(self.my_index));
        (!held).then(|| self.process_timeout(timeout_msg))
    }

    /// Journals (E7a), signs and broadcasts this node's Timeout for `view`.
    /// Every Timeout this node sends goes through here.
    pub(super) fn sign_and_emit_timeout(
        &mut self,
        view: ViewNumber,
    ) -> ConsensusResult<TimeoutMessage> {
        // E7a: from here on this node casts no vote in `view`; the record is
        // durable before the Timeout leaves the node (rewritten on repeats,
        // which also retries a record whose fsync failed).
        self.journal_timeout(view)?;
        let message = self.signing_profile.timeout_message(view);
        let signature = self.sign_consensus_message(Signs::Timeout(view), &message)?;
        let timeout_msg = TimeoutMessage {
            view,
            high_qc: self.round_state.locked_qc().clone(),
            sender: self.my_index,
            signature,
        };
        self.emit(EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(
            timeout_msg.clone(),
        )))?;
        Ok(timeout_msg)
    }

    /// E7a: after sending Timeout(v) a node casts no Round-1 vote and no
    /// CommitVote in v. The in-memory floor rises first, so a failed fsync
    /// still leaves the node refusing votes in `view`; the durable record is
    /// written before the caller signs and broadcasts the Timeout, the same
    /// order `send_vote` uses for R1 votes.
    ///
    /// The back-off count `c` a timer expiry in `view` raised is journalled
    /// before the watermark, once per counted value: a restart after
    /// Timeout(view) and before a TC moves the view restores that `c`, not
    /// the lower count the snapshot took on entering `view`. Repeats and the
    /// AM42 announce (which does not count) write nothing. A failed count
    /// write is logged and does not stop the Timeout.
    fn journal_timeout(&mut self, view: ViewNumber) -> ConsensusResult<()> {
        self.round_state.record_timeout(view);
        // v1.4 entry record: durable before the Timeout(view) watermark.
        self.ensure_view_entry_durable(view)?;
        if self.round_state.count_needs_journal(view) {
            let count = self.round_state.consecutive_timeouts();
            match self.vote_log.record_timeout_count(view, count) {
                Ok(()) => self.round_state.mark_count_journalled(view),
                // Liveness only: a failed count write never blocks the
                // Timeout. Left unmarked, a repeat retries it.
                Err(error) => tracing::warn!(target: "n42::cl::timeout",
                    view,
                    consecutive_timeouts = count,
                    %error,
                    "failed to journal the back-off count; sending the Timeout anyway"
                ),
            }
        }
        self.vote_log.record_timeout(view)
    }

    /// Processes a timeout message for the current view.
    ///
    /// Future timeouts are buffered by `process_message`; a single validator's
    /// timeout is never sufficient evidence to advance the local view.
    pub(super) fn process_timeout(&mut self, timeout: TimeoutMessage) -> ConsensusResult<()> {
        self.process_timeout_with(timeout, None)
    }

    /// [`Self::process_timeout`]; `proof` may carry an off-loop check of the
    /// sender's signature ([`ConsensusEngine::timeout_checked_off_loop`]).
    pub(super) fn process_timeout_with(
        &mut self,
        timeout: TimeoutMessage,
        proof: Option<AuthenticatedVoteProof>,
    ) -> ConsensusResult<()> {
        let view = self.round_state.current_view();

        if !crate::validator::certifiable_view(timeout.view) {
            return Err(am34_invalid_tc(timeout.view));
        }

        if timeout.view < view {
            // AM38 item 1 (N3): a late Timeout's high QC may be above the lock.
            self.adopt_late_qcs(&ConsensusMessage::Timeout(timeout), proof);
            return Ok(());
        }

        if timeout.view > view {
            tracing::debug!(target: "n42::cl::timeout",
                current_view = view,
                timeout_view = timeout.view,
                sender = timeout.sender,
                "ignoring directly-dispatched future timeout without a quorum TC"
            );
            return Ok(());
        }

        // Current-view timeout processing.
        let view_set = self.validator_set_for_view(view);
        let pk = view_set.get_public_key(timeout.sender)?;
        if !self.timeout_signature_holds(pk, &timeout, proof) {
            // Nothing a forged message carries is used, a real high QC
            // included.
            return Err(ConsensusError::InvalidSignature {
                view,
                validator_index: timeout.sender,
            });
        }

        // Verify the embedded high_qc to prevent Byzantine validators from injecting
        // forged QCs that could manipulate the locked_qc via TC formation.
        self.verify_embedded_qc(&timeout.high_qc).map_err(|e| {
            tracing::warn!(target: "n42::cl::timeout", view, sender = timeout.sender, qc_view = timeout.high_qc.view,
                "rejecting timeout with invalid high_qc: {e}");
            e
        })?;

        let n_validators = view_set.len();
        let quorum_size = view_set.quorum_size();
        let join_threshold = view_set.fault_tolerance() as usize + 1;
        self.note_verified_qc(&timeout.high_qc);

        // AM38 item 1: adopt the verified QC now, not only once a TC forms.
        // Raising the lock mid-view only makes the vote rule stricter, and a
        // CommitVote still persists the then-current lock first
        // (`persist_before_commit_vote`). AM48 1.2: a QC up to the current
        // view is taken in place (the carrier is for this view); a QC above
        // it enters `qc.view + 1`, and the Timeout, now for a view left, is
        // not counted. A failed entry (F8) adopts nothing and the Timeout
        // counts as before.
        if timeout.high_qc.view > view {
            match self.jump_to_verified_qc(&timeout.high_qc, view, QcDomain::Unknown) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(target: "n42::cl::timeout", view, qc_view = timeout.high_qc.view, %error,
                        "AM48 1.2: the entry on a Timeout's high QC did not happen; nothing adopted");
                }
            }
        } else {
            self.round_state.update_locked_qc(&timeout.high_qc);
        }
        // The view a TC for `view` leads to and its leader, who forms the TC
        // and sends NewView (sync standard 10.2).
        let next_view = self.view_after_tc(view);
        let next_leader = self.leader_index_for_view(next_view);
        // gov5 members gossip every timeout themselves and their next leader
        // forms the TC from that; relaying through this node's H2 fan-out
        // (gossip plus a direct stream to every peer) only multiplies copies.
        let relay_timeout = (timeout.sender != self.my_index
            && next_leader != self.my_index
            && !self.signing_profile.is_gov5())
        .then(|| timeout.clone());

        let (has_quorum, timeout_count) = {
            let collector = self
                .timeout_collector
                .get_or_insert_with(|| TimeoutCollector::new(view, n_validators));

            match collector.add_verified_timeout(timeout.sender, timeout.signature, timeout.high_qc)
            {
                Ok(()) => {}
                Err(ConsensusError::DuplicateVote { .. }) => {
                    tracing::debug!(target: "n42::cl::timeout",
                        view,
                        sender = timeout.sender,
                        "ignoring duplicate timeout (GossipSub multi-path)"
                    );
                    return Ok(());
                }
                Err(e) => return Err(e),
            }

            (collector.has_quorum(quorum_size), collector.timeout_count())
        };

        // Only the next-view leader can form and sign NewView, so make a
        // non-leader receiver relay each newly observed timeout vote once.
        //
        // This must happen after collector deduplication. H2-v4 carries the same
        // timeout over two GossipSub topics plus validator direct streams, and
        // SendToValidator uses those same redundant transports. Relaying every
        // duplicate therefore creates a positive feedback loop: each copy is
        // fanned out again, eventually exhausting request-response stream
        // capacity and preventing missing-block recovery. The timeout originator
        // already periodically re-broadcasts while the view remains timed out,
        // so a reconnecting next leader still receives a fresh copy without
        // duplicate-triggered relay amplification.
        if let Some(timeout) = relay_timeout {
            self.emit(EngineOutput::SendToValidator(
                next_leader,
                ConsensusMessage::Timeout(timeout),
            ))?;
        }

        tracing::debug!(target: "n42::cl::timeout",
            view,
            sender = timeout.sender,
            count = timeout_count,
            "received timeout"
        );

        if has_quorum {
            self.try_form_tc_and_advance(view, next_view)?;
        } else if timeout_count >= join_threshold && self.may_join_timeouts(view) {
            // AM33(b): f+1 verified Timeouts for the current view include an
            // honest member's, so this member times the view out now rather
            // than waiting for its own timer. This holds however the view was
            // entered (QC, own TC, received TC, future-timeout TC): Timeouts
            // that arrived before entry were buffered and are replayed into
            // this collector by `advance_to_view`, so the rule fires on entry.
            tracing::info!(target: "n42::cl::timeout",
                view,
                count = timeout_count,
                threshold = join_threshold,
                "f+1 timeouts for the current view: joining the timeout (AM33(b))"
            );
            self.on_timeout()?;
        }

        Ok(())
    }

    /// AM33(b): whether f+1 Timeouts for `view` (the current view) make this
    /// node time it out now: it is a member of `view`'s set and has not
    /// already timed out `view` (neither this view's TimedOut phase nor the
    /// E7a record).
    pub(super) fn may_join_timeouts(&self, view: ViewNumber) -> bool {
        view == self.round_state.current_view()
            && self.round_state.phase() != Phase::TimedOut
            && !self.round_state.timed_out_in(view)
            && self.is_local_validator_active_for_view(view)
    }

    /// Processes a NewView message from the new leader.
    pub(super) fn process_new_view(&mut self, nv: NewView) -> ConsensusResult<()> {
        let view = self.round_state.current_view();

        // AM34 item 3: a TC for the last view is invalid; refuse it before
        // its (undefined) successor is computed.
        if !crate::validator::certifiable_view(nv.timeout_cert.view) {
            return Err(am34_invalid_tc(nv.timeout_cert.view));
        }

        if nv.view <= view {
            // As for a current one, the leader's signature before anything it
            // carries. The set of an old view may no longer be known.
            if self.qc_may_change_state(&nv.timeout_cert.high_qc)
                && self
                    .epoch_manager
                    .known_validator_set_for_view(nv.view)
                    .is_some()
                && let Err(error) = self.check_new_view_sender(&nv)
            {
                tracing::debug!(target: "n42::cl::timeout", nv_view = nv.view, %error,
                    "ignoring a stale NewView that its leader did not sign");
                return Ok(());
            }
            self.adopt_stale_tc_qc(nv.view, &nv.timeout_cert);
            return Ok(());
        }

        self.check_new_view_sender(&nv)?;
        self.enter_view_by_received_tc(nv.view, nv.timeout_cert)
    }

    /// The leader and signature checks of a NewView: Byzantine nodes must not
    /// be able to forge one.
    fn check_new_view_sender(&self, nv: &NewView) -> ConsensusResult<()> {
        let new_view_set = self.validator_set_for_view(nv.view);
        let expected_leader = self.leader_in_set(nv.view, new_view_set);
        if nv.leader != expected_leader {
            return Err(ConsensusError::InvalidProposer {
                view: nv.view,
                expected: expected_leader,
                actual: nv.leader,
            });
        }

        let pk = new_view_set.get_public_key(nv.leader)?;
        let nv_msg = self.signing_profile.new_view_message(nv.view);
        if !self
            .signing_profile
            .verify_single(pk, &nv_msg, &nv.signature)
        {
            return Err(ConsensusError::InvalidSignature {
                view: nv.view,
                validator_index: nv.leader,
            });
        }
        Ok(())
    }

    /// The TC rule `/rpc/view_cert/1` (TC gap, R4): a TC received by direct
    /// request/response is processed exactly as the TC of a gossiped
    /// NewView. The checks and the state changes are the ones of
    /// [`Self::process_new_view`] (the same functions, called with the view
    /// the TC leads to): AM34, the AM38 adoption when that view is already
    /// reached, the TC and HighQC verification, then the view advance with
    /// its lock update and entry record. Only the NewView's leader
    /// signature is absent, because the certificate is not wrapped in a
    /// NewView; it signs nothing a gossiped NewView would not make it sign.
    pub fn process_view_cert_tc(&mut self, tc: TimeoutCertificate) -> ConsensusResult<()> {
        self.note_own_key_in_tc(&tc);
        // AM50 item 3a (second review N2).
        self.with_restore_recheck(|engine| engine.process_view_cert_tc_unguarded(tc))
    }

    fn process_view_cert_tc_unguarded(&mut self, tc: TimeoutCertificate) -> ConsensusResult<()> {
        self.check_signing_profile()?;
        if !crate::validator::certifiable_view(tc.view) {
            return Err(am34_invalid_tc(tc.view));
        }
        let target = self.view_after_tc(tc.view);
        if target <= self.round_state.current_view() {
            self.adopt_stale_tc_qc(target, &tc);
            return Ok(());
        }
        self.enter_view_by_received_tc(target, tc)
    }

    /// A received TC that leads to `target`, above the current view: the
    /// TC and HighQC checks, then the advance. Shared by a gossiped NewView
    /// (after its leader signature) and by `/rpc/view_cert/1`.
    fn enter_view_by_received_tc(
        &mut self,
        target: ViewNumber,
        tc: TimeoutCertificate,
    ) -> ConsensusResult<()> {
        let view = self.round_state.current_view();
        // The NewView must be for the view the TC leads to: TC view + 1, or
        // the next tenure window under rotate-on-timeout (sync standard 10.2).
        let expected_view = self.view_after_tc(tc.view);
        if expected_view != target {
            return Err(ConsensusError::InvalidTC {
                view: tc.view,
                reason: format!(
                    "NewView for view {} carries a TC for view {}, which leads to view {}",
                    target, tc.view, expected_view
                ),
            });
        }
        super::quorum::verify_tc_with_profile(
            &tc,
            self.validator_set_for_view(tc.view),
            self.signing_profile,
        )?;

        // Verify TC's high_qc signature to prevent injection of forged QCs.
        self.verify_embedded_qc(&tc.high_qc)?;
        self.note_verified_qc(&tc.high_qc);
        let entry = self.tc_entry(&tc, target);
        self.note_entering(entry.view);
        // Outputs first: a full output channel leaves lock, epoch and view
        // as they were. Then the entry record (AM48 F8): a failed write
        // leaves them as well, and the held TC too.
        let advance = self.reserve_view_advance(entry.view, false)?;
        self.journal_view_entry(entry.certificate(&tc))?;
        self.note_verified_tc(&tc);
        self.offer_entry_certificate(super::view_entry::EntryCertificate::Tc(Box::new(
            tc.clone(),
        )));

        self.round_state.update_locked_qc(&tc.high_qc);
        if entry.qc_wins {
            self.round_state.reset_consecutive_timeouts();
        }

        tracing::info!(target: "n42::cl::timeout", old_view = view, tc_target = target, new_view = entry.view, "received NewView, advancing");

        // Buffered-message replay may push the view beyond the entry; the
        // ViewChanged names the view reached.
        self.finish_view_advance(entry.view, advance);
        Ok(())
    }

    /// AM48 1.3: the entry on a TC that leads to `vat` (`view_after_tc`,
    /// above the current view): `T = max(VAT, high_qc.view + 1)`. The TC is
    /// the entry certificate unless its HighQC enters strictly further
    /// (`high_qc.view + 1 > VAT`); on a tie the TC wins and the timeout
    /// count is kept, a QC win resets it (AM48 section 6).
    fn tc_entry(&self, tc: &TimeoutCertificate, vat: ViewNumber) -> TcEntry {
        let qc_enter = tc.high_qc.view.saturating_add(1);
        let qc_wins = qc_enter > vat;
        TcEntry {
            view: if qc_wins { qc_enter } else { vat },
            qc_wins,
        }
    }

    /// AM38 item 1: a TC leading to `target`, a view this node already
    /// reached (a stale NewView, or a late `/rpc/view_cert/1` reply), still
    /// carries a HighQC that may be above the local lock. Verify the TC and
    /// that QC as for a current NewView. The TC itself moves no view (AM48
    /// 1.3, F2); its HighQC is a 1.2 source: up to the current view it is
    /// adopted in place when higher, above it it enters `high_qc.view + 1`.
    /// A TC that fails verification is ignored exactly as a stale one was
    /// before.
    fn adopt_stale_tc_qc(&mut self, target: ViewNumber, tc: &TimeoutCertificate) {
        let high_qc = &tc.high_qc;
        // Nothing to adopt: skip the BLS work for the common duplicate copy.
        if high_qc.view <= self.round_state.locked_qc().view {
            self.keep_commit_while_abstaining(high_qc);
            if self.may_be_new_commit(high_qc) && self.verify_stale_tc(target, tc).is_ok() {
                self.note_verified_qc(high_qc);
            }
            return;
        }
        match self.verify_stale_tc(target, tc) {
            Ok(()) => {
                tracing::debug!(target: "n42::cl::timeout",
                    nv_view = target,
                    qc_view = high_qc.view,
                    "adopting the high QC of a stale NewView (AM38, AM48 1.3)"
                );
                let high_qc = high_qc.clone();
                self.note_verified_qc(&high_qc);
                self.note_verified_tc(tc);
                let view = self.round_state.current_view();
                if high_qc.view > view {
                    if let Err(error) =
                        self.jump_to_verified_qc(&high_qc, target, QcDomain::Unknown)
                    {
                        tracing::debug!(target: "n42::cl::timeout", view, qc_view = high_qc.view, %error,
                            "AM48 1.3: the entry on a stale TC's high QC did not happen; nothing adopted");
                    }
                } else {
                    self.round_state.update_locked_qc(&high_qc);
                }
            }
            Err(error) => {
                tracing::debug!(target: "n42::cl::timeout",
                    nv_view = target,
                    qc_view = high_qc.view,
                    %error,
                    "ignoring stale NewView whose TC or high QC does not verify"
                );
            }
        }
    }

    /// The TC and high-QC checks of [`Self::enter_view_by_received_tc`], for
    /// a TC leading to `target`, a view this node already reached.
    fn verify_stale_tc(&self, target: ViewNumber, tc: &TimeoutCertificate) -> ConsensusResult<()> {
        let high_qc = &tc.high_qc;
        let expected_view = self.view_after_tc(tc.view);
        if expected_view != target {
            return Err(ConsensusError::InvalidTC {
                view: tc.view,
                reason: format!(
                    "NewView for view {} carries a TC for view {}, which leads to view {}",
                    target, tc.view, expected_view
                ),
            });
        }
        let tc_set = self
            .epoch_manager
            .known_validator_set_for_view(tc.view)
            .ok_or_else(|| ConsensusError::InvalidTC {
                view: tc.view,
                reason: "validator set of the TC view is not known".to_string(),
            })?;
        super::quorum::verify_tc_with_profile(tc, tc_set, self.signing_profile)?;
        self.verify_embedded_qc(high_qc)
    }

    /// Builds a TC from the current timeout_collector and broadcasts NewView.
    ///
    /// Centralises TC-formation logic so the actual-view ViewChanged fix is applied
    /// consistently across all callsites.
    pub(super) fn try_form_tc_and_advance(
        &mut self,
        current_view: u64,
        next_view: u64,
    ) -> ConsensusResult<()> {
        let tc = match self.timeout_collector.as_ref() {
            Some(c) => c.build_tc_with_profile(
                self.validator_set_for_view(current_view),
                self.signing_profile,
            )?,
            None => {
                tracing::warn!(target: "n42::cl::timeout", view = current_view, "timeout_collector disappeared during TC formation");
                return Ok(());
            }
        };

        self.advance_with_tc(tc, next_view)
    }

    fn advance_with_tc(&mut self, tc: TimeoutCertificate, next_view: u64) -> ConsensusResult<()> {
        // AM48 1.3: `next_view` is VAT; the HighQC may enter further.
        let entry = self.tc_entry(&tc, next_view);
        self.note_entering(entry.view);
        tracing::info!(target: "n42::cl::timeout",
            view = tc.view,
            vat = next_view,
            "TC formed, advancing to view {}", entry.view
        );

        // Outputs first: a full output channel leaves lock, epoch and view
        // as they were, and the next timeout retries. VAT's leader still
        // sends NewView(VAT) when it enters a later view (AM48 1.3).
        // A leader that signs nothing signs no NewView either; every
        // member forms this TC from the Timeouts themselves.
        let is_leader = self.is_leader_for_view(next_view);
        let new_view_slot = if is_leader && !self.signs_nothing() {
            Some(self.reserve_output("BroadcastMessage")?)
        } else {
            None
        };
        let advance = self.reserve_view_advance(entry.view, false)?;

        // Persist before acting, as on the vote path: the entry record is
        // durable (fsync) before the in-memory lock moves and before
        // NewView(VAT) is signed (AM48 F8, section 4). A failed write leaves
        // the lock, the epoch, the view and the held TC as they were.
        self.journal_view_entry(entry.certificate(&tc))?;
        self.note_verified_tc(&tc);
        // v1.4 entry record: this TC enters VAT.
        self.offer_entry_certificate(super::view_entry::EntryCertificate::Tc(Box::new(
            tc.clone(),
        )));
        if new_view_slot.is_some() {
            self.ensure_view_entry_durable(next_view)?;
        }
        self.round_state.update_locked_qc(&tc.high_qc);
        if entry.qc_wins {
            self.round_state.reset_consecutive_timeouts();
        }

        // A verified timeout quorum advances locally even if the next leader
        // is offline. Only that leader may sign and announce NewView.
        if let Some(slot) = new_view_slot {
            let nv_message = self.signing_profile.new_view_message(next_view);
            let nv_sig = self.sign_consensus_message(Signs::NewView(next_view), &nv_message)?;

            let leader = self.local_validator_index_for_view(next_view).ok_or(
                ConsensusError::LocalValidatorNotInSet {
                    epoch: self.epoch_manager.current_epoch() + 1,
                },
            )?;

            let new_view = NewView {
                view: next_view,
                timeout_cert: tc,
                leader,
                signature: nv_sig,
            };

            slot.send(EngineOutput::BroadcastMessage(ConsensusMessage::NewView(
                new_view,
            )));
        }

        // Buffered-message replay may push the view further; ViewChanged
        // names the view reached.
        self.finish_view_advance(entry.view, advance);
        Ok(())
    }
}

/// AM48 1.3: the view a TC entry enters and whether its HighQC set it.
#[derive(Debug, Clone, Copy)]
struct TcEntry {
    view: ViewNumber,
    qc_wins: bool,
}

impl TcEntry {
    /// The entry certificate journalled for this entry: the HighQC when it
    /// won strictly, else the TC.
    fn certificate(&self, tc: &TimeoutCertificate) -> super::view_entry::EntryCertificate {
        if self.qc_wins {
            super::view_entry::EntryCertificate::Qc(tc.high_qc.clone())
        } else {
            super::view_entry::EntryCertificate::Tc(Box::new(tc.clone()))
        }
    }
}
