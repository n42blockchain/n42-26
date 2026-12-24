//! Ruling 52 (a), (d), (e), (f): a certificate restored from the entry record
//! whose block may be lost.
//!
//! The entry record is durable before the block that its certificate names. A
//! loss of power at every member in between leaves a QC for a block that
//! nobody has; as anybody's lock it stops the chain, because the leader has to
//! extend that block. So a Profile-1 node enters the view by such a record but
//! *withholds* the certificate: it isn't held (no view-cert reply, no view
//! report, no lock) until the block is durable here, or until another member
//! vouches for the certificate by sending it. A TC is withheld as a whole when
//! its high QC names such a block. Only a PrepareQC is withheld: the block of a
//! CommitQC can always be fetched (ruling 49 (b)). Withholding is never unsafe: a node that
//! sent a CommitVote for the block has it durably, with the lock.
//!
//! The others can't follow this node by a certificate that it doesn't send, and
//! with f members away they need its Timeout to leave their view. The same holds
//! for a node that joined the withholding ones by f+1 Timeouts: nobody enters by
//! its join certificate. So any node that can show no QC or TC leading past an
//! earlier view `w` answers a valid Timeout for `w` by one of its own
//! ([`ConsensusEngine::answer_late_timeout`]). That Timeout promises only what the
//! vote log already says: no vote at or below a view it gave up.

use super::own_signature::Signs;
use std::collections::BTreeMap;
use std::time::Instant;

use alloy_primitives::B256;
use n42_primitives::consensus::{ConsensusMessage, QuorumCertificate, TimeoutMessage, ViewNumber};

use super::state_machine::{AuthenticatedVoteProof, ConsensusEngine, EngineOutput};
use super::view_entry::EntryCertificate;
use crate::error::ConsensusResult;

/// How far below its own view a node still answers a Timeout.
const ANSWERED_VIEWS_BACK: ViewNumber = 50;

/// The restored certificate this node doesn't send.
#[derive(Debug)]
pub(crate) struct WithheldCertificate {
    cert: EntryCertificate,
}

/// The Timeouts signed again for earlier views (ruling 52 (e)).
#[derive(Debug, Default)]
pub(crate) struct LateAnswers {
    /// When Timeout(w) was last signed again, per `w`.
    answered: BTreeMap<ViewNumber, Instant>,
    /// The Timeout watermark known to be in the vote log.
    gave_up: ViewNumber,
}

/// The QC whose block decides about `cert` (a JC names none).
fn named_qc(cert: &EntryCertificate) -> Option<&QuorumCertificate> {
    match cert {
        EntryCertificate::Qc(qc) => Some(qc),
        EntryCertificate::Tc(tc) => Some(&tc.high_qc),
        EntryCertificate::Jc(_) => None,
    }
}

impl ConsensusEngine {
    /// Start: withholds the restored entry record when its block isn't durable
    /// here. A QC that is also the lock or the last CommitQC isn't withheld:
    /// it is held for another reason. A CommitQC never is; it becomes the lock. Called at the end of the restart view,
    /// when the vote log can see the blocks that execution persisted.
    pub(super) fn withhold_restored_certificate(&mut self) {
        if !self.vote_rules.profile1 {
            return;
        }
        let Some(cert) = self.view_entry.start_record.clone() else {
            return;
        };
        let Some(qc) = named_qc(&cert) else {
            return;
        };
        // The restart view has journalled a later entry: this record is replaced.
        if self.entry_enter(&cert) < self.durable_entry_enter() {
            return;
        }
        if self.is_commit_qc(qc) {
            // Ruling 49 (b): f+1 sound members sent a CommitVote for the block
            // and have it durably, so it can be fetched. The QC is this node's
            // lock and is sent; a CommitVote of its own waits for the block.
            // On another chain than the committed head it's a found fork: no lock.
            self.place_commit(qc);
            self.round_state.update_locked_qc(qc);
            self.offer_held_certificates();
            return;
        }
        if qc.view == 0 || self.names_held_qc(qc) {
            return;
        }
        if self.vote_log.block_is_durable(qc.block_hash) {
            self.lock_on_restored_certificate(&cert);
            return;
        }
        tracing::warn!(
            target: "n42::cl::view_entry",
            kind = cert.kind(),
            enter = self.entry_enter(&cert),
            qc_view = qc.view,
            block_hash = %qc.block_hash,
            "ruling 52: the block of the restored certificate is not durable here; the certificate is withheld and no view report is sent until the block is"
        );
        // With an operator floor the vote record may be lost, and with it a lock on
        // this block; the node still signs Timeouts with its older durable lock.
        // Silence until the block is here waits for ruling 52 (i), the operator's
        // word for a lost block: without it there would be no way out.
        self.view_entry.withheld = Some(WithheldCertificate { cert });
        self.view_entry.best = None;
        self.offer_held_certificates();
    }

    /// Whether `qc` is valid in the commit domain.
    fn is_commit_qc(&self, qc: &QuorumCertificate) -> bool {
        qc.view > 0
            && self.resolve_qc_validator_set(qc).is_ok_and(|set| {
                super::quorum::verify_commit_qc_with_profile(
                    qc,
                    set,
                    &B256::ZERO,
                    self.signing_profile,
                )
                .is_ok()
            })
    }

    fn names_held_qc(&self, qc: &QuorumCertificate) -> bool {
        [
            self.round_state.locked_qc(),
            self.round_state.last_committed_qc(),
        ]
        .into_iter()
        .any(|held| held.view == qc.view && held.block_hash == qc.block_hash)
    }

    /// Whether this node withholds its restored certificate (ruling 52).
    pub fn withholds_certificate(&self) -> bool {
        self.view_entry.withheld.is_some()
    }

    /// The block to fetch for the withheld certificate, and its view.
    pub fn withheld_block(&self) -> Option<(B256, ViewNumber)> {
        let qc = named_qc(&self.view_entry.withheld.as_ref()?.cert)?;
        Some((qc.block_hash, qc.view))
    }

    /// Lets the withheld certificate go once its block is durable here (an
    /// executed block is made durable now), or another member sent the same
    /// certificate. A newer entry record ends the withholding by itself.
    pub(super) fn retry_withheld_certificate(&mut self) {
        let Some(withheld) = self.view_entry.withheld.as_ref() else {
            return;
        };
        let Some(qc) = named_qc(&withheld.cert) else {
            return;
        };
        let (view, block_hash) = (qc.view, qc.block_hash);
        let vouched = match &withheld.cert {
            EntryCertificate::Tc(tc) => self
                .highest_verified_tc
                .as_ref()
                .is_some_and(|held| held.view == tc.view && held.high_qc == tc.high_qc),
            _ => self.names_held_qc(qc),
        };
        let durable = vouched
            || self.vote_log.block_is_durable(block_hash)
            || (self.imported_blocks.contains(&block_hash)
                && match self.vote_log.ensure_block_durable(view, block_hash) {
                    Ok(durability) => matches!(durability, crate::BlockDurability::Durable),
                    Err(error) => {
                        tracing::warn!(target: "n42::cl::view_entry", view, %block_hash, %error,
                            "ruling 52: the block of the withheld certificate was not written; still withheld");
                        false
                    }
                });
        if !durable {
            return;
        }
        if let Some(withheld) = self.view_entry.withheld.take() {
            tracing::info!(target: "n42::cl::view_entry", view, %block_hash, vouched,
                "ruling 52: the withheld certificate is let go");
            self.lock_on_restored_certificate(&withheld.cert);
            self.offer_entry_certificate(withheld.cert);
        }
    }

    /// The PrepareQC that a restored certificate carries is this node's lock again
    /// once its block is durable here, as it was before the restart: the node sent
    /// no CommitVote for it, or the QC would be the durable lock.
    fn lock_on_restored_certificate(&mut self, cert: &EntryCertificate) {
        let Some(qc) = named_qc(cert) else {
            return;
        };
        if qc.view <= self.round_state.locked_qc().view {
            return;
        }
        let verified = self
            .resolve_qc_validator_set(qc)
            .and_then(|set| super::quorum::verify_qc_with_profile(qc, set, self.signing_profile));
        match verified {
            Ok(()) => self.round_state.update_locked_qc(qc),
            Err(error) => tracing::warn!(target: "n42::cl::view_entry", view = qc.view, %error,
                "the QC of the restored certificate does not verify; it is not taken as the lock"),
        }
    }

    /// Whether this node can send a certificate by which others enter a view above
    /// `w`. A join certificate doesn't count: nobody enters by another's.
    fn can_show_an_entry_past(&self, w: ViewNumber) -> bool {
        let qcs = [
            self.round_state.locked_qc(),
            self.round_state.last_committed_qc(),
        ];
        qcs.into_iter()
            .any(|qc| qc.view > 0 && qc.view >= w && !self.unverified_at_restore(qc))
            || self
                .highest_verified_tc
                .as_ref()
                .is_some_and(|tc| self.entry_enter(&EntryCertificate::Tc(Box::new(tc.clone()))) > w)
            || self
                .view_entry
                .best
                .as_ref()
                .is_some_and(|(enter, cert)| *enter > w && !matches!(cert, EntryCertificate::Jc(_)))
    }

    /// Ruling 52 (e): on Profile 1, a valid Timeout for an earlier view `w` that no
    /// certificate of this node leads past is answered by this node's Timeout(w),
    /// with the lock in force as its high QC, at most once per timeout interval and
    /// `w`.
    ///
    /// Only for a `w` above the lock's view and above the vote floor (at or
    /// below them this node may have voted, and the lock would not say so), at
    /// most [`ANSWERED_VIEWS_BACK`] below the view, and at or below a view that
    /// the vote log records as given up. An abstaining node doesn't know what
    /// it signed and answers nothing.
    pub(super) fn answer_late_timeout(
        &mut self,
        timeout: &TimeoutMessage,
        proof: Option<AuthenticatedVoteProof>,
    ) -> ConsensusResult<()> {
        self.retry_withheld_certificate();
        let w = timeout.view;
        let current = self.round_state.current_view();
        let gave_up = self.round_state.last_timeout_view();
        let interval = self.pacemaker.timeout_duration(0);
        let answers = &self.view_entry.late_answers;
        if !self.vote_rules.profile1
            || self.signs_nothing()
            || timeout.sender == self.my_index
            || w >= current
            || current - w > ANSWERED_VIEWS_BACK
            || w <= self.round_state.locked_qc().view
            || w <= self.round_state.vote_floor()
            || w > gave_up
            || !self.is_local_validator_active_for_view(w)
            || answers
                .answered
                .get(&w)
                .is_some_and(|last| last.elapsed() < interval)
            || self.can_show_an_entry_past(w)
        {
            return Ok(());
        }
        let record_known = answers.gave_up >= w;
        let Ok(pk) = self
            .validator_set_for_view(w)
            .get_public_key(timeout.sender)
        else {
            return Ok(());
        };
        if !self.timeout_signature_holds(pk, timeout, proof) {
            return Ok(());
        }
        // The watermark in memory rises before its write, which may have
        // failed: the promise is on disk before it is given again, and the entry
        // record before the promise, as in `journal_timeout`.
        if !record_known {
            self.ensure_view_entry_durable(gave_up)?;
            self.vote_log.record_timeout(gave_up)?;
        }
        let message = self.signing_profile.timeout_message(w);
        let signature = self.sign_consensus_message(Signs::Timeout(w), &message)?;
        let answer = TimeoutMessage {
            view: w,
            high_qc: self.round_state.locked_qc().clone(),
            sender: self.my_index,
            signature,
        };
        self.emit(EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(
            answer,
        )))?;
        let answers = &mut self.view_entry.late_answers;
        answers.gave_up = answers.gave_up.max(gave_up);
        answers.answered.insert(w, Instant::now());
        while answers.answered.len() > ANSWERED_VIEWS_BACK as usize {
            answers.answered.pop_first();
        }
        tracing::info!(target: "n42::cl::timeout", view = current, timeout_view = w, asked_by = timeout.sender,
            "ruling 52: Timeout signed again for an earlier view that no certificate of this node leads past");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::view_entry::JoinCertificate;
    use super::*;
    use crate::{ConsensusEvent, EpochManager, ValidatorSet, VoteLogWriter};
    use alloy_primitives::Address;
    use n42_chainspec::ValidatorInfo;
    use n42_primitives::BlsSecretKey;
    use n42_primitives::consensus::{H2V4ChainIdentity, h2_v4_timeout_signing_message};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    fn key(i: u8) -> BlsSecretKey {
        BlsSecretKey::key_gen(&[i + 1; 32]).unwrap()
    }

    const IDENTITY: H2V4ChainIdentity = H2V4ChainIdentity {
        chain_id: 1,
        genesis_hash: B256::repeat_byte(0xEE),
    };

    /// The writes in order; `fail_timeout` and `fail_entry` refuse one.
    #[derive(Debug, Default)]
    struct Log {
        fail_timeout: AtomicBool,
        fail_entry: AtomicBool,
        closed: AtomicBool,
        written: Mutex<Vec<&'static str>>,
    }

    impl Log {
        fn write(&self, fail: &AtomicBool, what: &'static str) -> ConsensusResult<()> {
            if fail.load(Ordering::SeqCst) {
                return Err(crate::error::ConsensusError::VoteLogFsync("full".into()));
            }
            self.written.lock().unwrap().push(what);
            Ok(())
        }
    }

    impl VoteLogWriter for Log {
        fn record_vote(&self, _view: u64) -> ConsensusResult<()> {
            Ok(())
        }
        fn record_commit_vote(&self, _view: u64) -> ConsensusResult<()> {
            Ok(())
        }
        fn record_timeout(&self, _view: u64) -> ConsensusResult<()> {
            self.write(&self.fail_timeout, "timeout")
        }
        fn record_vote_floor(&self, _view: u64) -> ConsensusResult<()> {
            Ok(())
        }
        fn record_view_entry(&self, _cert: &EntryCertificate) -> ConsensusResult<()> {
            self.write(&self.fail_entry, "entry")
        }
        fn signing_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }
    }

    /// Member `me` of four in view 5, locked on nothing.
    fn member(me: u8, log: &Arc<Log>) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let infos: Vec<_> = (0..4)
            .map(|i| ValidatorInfo {
                address: Address::with_last_byte(i),
                bls_public_key: key(i).public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let (tx, rx) = mpsc::channel(64);
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            0,
            key(me),
            EpochManager::new(ValidatorSet::new(&infos, 1)),
            60_000,
            120_000,
            tx,
            5,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log.clone(),
        );
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
        engine.enable_h2_v4_signing(IDENTITY);
        (engine, rx)
    }

    /// Whether the event was taken, and how many Timeouts for view 4 were sent.
    fn ask(
        engine: &mut ConsensusEngine,
        rx: &mut mpsc::Receiver<EngineOutput>,
        sender: u8,
    ) -> (bool, usize) {
        let asked = ConsensusMessage::Timeout(TimeoutMessage {
            view: 4,
            high_qc: QuorumCertificate::genesis(),
            sender: sender.into(),
            signature: key(sender).sign_h2_v4(&h2_v4_timeout_signing_message(IDENTITY, 4)),
        });
        let taken = engine.process_event(ConsensusEvent::Message(asked)).is_ok();
        let sent = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|output| {
                matches!(output, EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(sent)) if sent.view == 4)
            })
            .count();
        (taken, sent)
    }

    /// Only the memory says that view 5 is given up, since a write of the first
    /// Timeout failed: no answer for view 4 before the entry record and then the vote
    /// log have it.
    #[test]
    fn an_answer_waits_for_the_vote_log() {
        for entry_fails in [false, true] {
            let log = Arc::new(Log::default());
            let (mut engine, mut rx) = member(0, &log);
            // A certificate that enters 5, so that there is an entry to write; as a
            // join certificate it leads nobody else past 4.
            engine.offer_entry_certificate(EntryCertificate::Jc(JoinCertificate {
                entries: vec![(1, 5), (2, 5)],
                aggregate_signature: key(1).sign(b"not looked at"),
            }));
            let fail = if entry_fails {
                &log.fail_entry
            } else {
                &log.fail_timeout
            };
            fail.store(true, Ordering::SeqCst);
            engine.on_timeout().unwrap_err();
            assert_eq!(engine.current_view(), 5);
            assert_eq!(engine.round_state.last_timeout_view(), 5, "in memory");
            assert_eq!(ask(&mut engine, &mut rx, 1), (false, 0));
            fail.store(false, Ordering::SeqCst);
            assert_eq!(ask(&mut engine, &mut rx, 1), (true, 1));
            assert_eq!(*log.written.lock().unwrap(), ["entry", "timeout"]);
        }
    }

    /// A closed vote log ends the signatures that need no new record too: the answer to an
    /// earlier view whose promise is on disk, and a view report.
    #[test]
    fn a_closed_vote_log_answers_nothing() {
        for closed in [false, true] {
            let log = Arc::new(Log::default());
            let (mut engine, mut rx) = member(0, &log);
            engine.on_timeout().unwrap();
            engine.view_entry.late_answers.gave_up = 5;
            log.closed.store(closed, Ordering::SeqCst);
            let sent = usize::from(!closed);
            assert_eq!(ask(&mut engine, &mut rx, 1), (true, sent));
            let report = engine.sign_view_report(4, B256::ZERO, B256::ZERO);
            assert_eq!(report.is_none(), closed);
            let signed = engine.sign_consensus_message(Signs::Timeout(1), b"any");
            assert_eq!(signed.is_err(), closed);
        }
    }

    /// A resolver that found a fork.
    #[derive(Debug)]
    struct Forked;

    impl crate::committed_head::CommittedHeadResolver for Forked {
        fn verdict(&self, _: B256, _: Option<B256>) -> crate::committed_head::Verdict {
            self.child_verdict(B256::ZERO)
        }
        fn child_verdict(&self, _: B256) -> crate::committed_head::Verdict {
            crate::committed_head::Verdict::Refuse(crate::committed_head::Refuse::Diverged)
        }
        fn diverged(&self) -> bool {
            true
        }
    }

    /// No answer to its own Timeout, from a node that is no validator, off Profile 1,
    /// or after a found fork; the Timeout itself is taken.
    #[test]
    fn who_does_not_answer() {
        for (me, sender, profile1, forked, sent) in [
            (0, 1, true, false, 1),
            (0, 0, true, false, 0),
            (9, 1, true, false, 0),
            (0, 1, false, false, 0),
            (0, 1, true, true, 0),
        ] {
            let (mut engine, mut rx) = member(me, &Arc::default());
            engine.on_timeout().unwrap();
            engine.set_timeout_floor(5);
            if !profile1 {
                engine.set_vote_rules(crate::VoteRules::default());
            }
            if forked {
                engine.set_committed_head_resolver(Arc::new(Forked));
                // Nor is a restored certificate the lock again.
                let mut restored = QuorumCertificate::genesis();
                restored.view = 1;
                engine.round_state.update_locked_qc(&restored);
                assert_eq!(engine.locked_qc().view, 0);
            }
            let (taken, answers) = ask(&mut engine, &mut rx, sender);
            assert_eq!(answers, sent, "{me} {sender} {profile1} {forked}");
            assert!(taken || !forked);
            if forked {
                let announced = engine.announce_timeout().unwrap();
                assert_eq!(announced, crate::RejoinEntry::Silent);
                let report = engine.sign_view_report(4, B256::ZERO, B256::ZERO);
                assert!(report.is_none());
            }
        }
    }
}
