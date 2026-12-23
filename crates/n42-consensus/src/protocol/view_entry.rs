//! v1.4 entry record (devlog-223 section 10, accepted by n42-90).
//!
//! A node journals the certificate it entered its view by (QC, TC or JC)
//! before it signs anything in that view. The record lives in its own file
//! (`view_entry.bin`, written by the node's [`crate::VoteLogWriter`]), so the
//! pin's journals keep their formats and a rollback needs no action.
//!
//! - **Write order.** For a view `w`, the record whose `enter >= w` is
//!   durable strictly before the vote-log watermark for `w` and before the
//!   first signature in `w` (proposal, vote, CommitVote, Timeout(w) or
//!   NewView(w)). [`ConsensusEngine::ensure_view_entry_durable`] is called
//!   on each of those paths before the watermark is written.
//! - **Start.** `E` is the largest `enter()` over the certificates the node
//!   holds (the snapshot's QCs, the durable lock and the record); `S` is the
//!   highest view this node's key may have signed in: the vote log's
//!   watermarks or the vote floor, whichever is higher. `E >= S` is
//!   consistent; `E < S` with a vote log is *unbacked*: the node signs by
//!   its vote log as the pin does but withholds V14-1 view reports until a
//!   durable entry with `enter >= S` backs them again.

use n42_primitives::BlsSignature;
use n42_primitives::consensus::{QuorumCertificate, TimeoutCertificate, ViewNumber};

use super::state_machine::ConsensusEngine;
use crate::error::{ConsensusError, ConsensusResult};

/// `cert_kind` of a QC in `view_entry.bin`. The engine keeps no domain tag
/// on its QCs, so a Vote- and a Commit-domain QC share this kind.
pub const ENTRY_KIND_QC: u8 = 1;
/// `cert_kind` of a TC.
pub const ENTRY_KIND_TC: u8 = 3;
/// `cert_kind` of a JC (the f+1 join).
pub const ENTRY_KIND_JC: u8 = 4;

/// A join certificate: f+1 verified `(signer, view)` Timeout entries and one
/// aggregate over their Timeout messages. `JC.view = min(view_i) - 1`, and
/// it enters `min(view_i)`.
#[derive(Clone, Debug)]
pub struct JoinCertificate {
    /// `(signer, view)`, ascending by view, then signer.
    pub entries: Vec<(u32, ViewNumber)>,
    pub aggregate_signature: BlsSignature,
}

impl JoinCertificate {
    /// `min(view_i)`: the view the JC enters (0 for an empty JC, which is
    /// never built).
    pub fn enter(&self) -> ViewNumber {
        self.entries
            .iter()
            .map(|(_, view)| *view)
            .min()
            .unwrap_or(0)
    }
}

/// The certificate a view was entered by.
#[derive(Clone, Debug)]
pub enum EntryCertificate {
    Qc(QuorumCertificate),
    Tc(Box<TimeoutCertificate>),
    Jc(JoinCertificate),
}

impl EntryCertificate {
    /// The `cert_kind` byte of the record.
    pub fn kind(&self) -> u8 {
        match self {
            Self::Qc(_) => ENTRY_KIND_QC,
            Self::Tc(_) => ENTRY_KIND_TC,
            Self::Jc(_) => ENTRY_KIND_JC,
        }
    }
}

/// How a start reads its journals (devlog-223 section 10, with the
/// "E < S" correction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewEntryStart {
    /// No vote log and no entry record.
    Fresh,
    /// `enter >= signed`: the journals back a view report.
    Consistent {
        enter: ViewNumber,
        signed: ViewNumber,
    },
    /// `enter < signed` with a vote log (also a missing or damaged record):
    /// the first-upgrade state, or a vote floor (it counts in `signed`) the
    /// node has not reached yet. The node signs by its vote log and withholds
    /// view reports until an entry with `enter >= signed` is durable.
    Unbacked {
        enter: ViewNumber,
        signed: ViewNumber,
    },
}

/// The engine's view-entry bookkeeping.
#[derive(Debug, Default)]
pub(crate) struct ViewEntryState {
    /// The held certificate with the largest `enter()`, and that value.
    pub(super) best: Option<(ViewNumber, EntryCertificate)>,
    /// `enter()` of the record durable in the entry journal (0: none).
    durable_enter: ViewNumber,
    /// `enter()` of the best certificate durable at start (the snapshot's
    /// QCs, the durable lock and the record).
    start_enter: ViewNumber,
    /// The last view a signature was made in without a durable entry
    /// (logged once per view).
    unbacked_view: ViewNumber,
    /// The highest view a verified certificate was about to move this node
    /// to, set before the entry record is written. Above the current view
    /// only when that entry did not go through (a failed write, a full
    /// output channel).
    entering: ViewNumber,
    /// The record read at start (`None`: absent or damaged).
    pub(super) start_record: Option<EntryCertificate>,
    /// The certificate of the durable record (`durable_enter`), so a QC
    /// unverified at restore does not back view reports (AM50; PR #170
    /// second review N3).
    durable_cert: Option<EntryCertificate>,
    /// The start record while its block may be lost (ruling 52).
    pub(super) withheld: Option<super::withheld::WithheldCertificate>,
    /// Answers to late Timeouts (ruling 52 (e)).
    pub(super) late_answers: super::withheld::LateAnswers,
}

impl ConsensusEngine {
    /// `enter(cert)`: a QC enters `view + 1`, a TC the view after it under
    /// this chain's leader schedule, a JC `min(view_i)`.
    pub fn entry_enter(&self, cert: &EntryCertificate) -> ViewNumber {
        match cert {
            EntryCertificate::Qc(qc) => qc.view.saturating_add(1),
            EntryCertificate::Tc(tc) => self.view_after_tc(tc.view),
            EntryCertificate::Jc(jc) => jc.enter(),
        }
    }

    /// The highest view this node's journal says it signed in: the R1 vote,
    /// CommitVote and Timeout watermarks.
    pub fn signed_watermark(&self) -> ViewNumber {
        self.round_state
            .last_voted_view()
            .max(self.round_state.last_commit_voted_view())
            .max(self.round_state.last_timeout_view())
    }

    /// S of V14-1: the highest view this node's key may have signed in. After
    /// a lost vote record only the vote floor bounds what the key signed
    /// (devlog-294), so S is the higher of the journal's watermarks and the
    /// floor. A view reserved for this leader's proposal counts too: its block
    /// may be sealed (released) before the self-vote raises the watermark. After
    /// a restart the reservation is the Round-1 watermark. An abstaining node has
    /// no such bound at all.
    pub fn view_report_watermark(&self) -> ViewNumber {
        self.signed_watermark()
            .max(self.proposal_reserved_view())
            .max(self.round_state.vote_floor())
    }

    /// A verified certificate is about to move this node to `view`. Called
    /// before anything of the entry can fail.
    pub(super) fn note_entering(&mut self, view: ViewNumber) {
        self.view_entry.entering = self.view_entry.entering.max(view);
    }

    /// A header or a certificate on this node's disk names `view`: an
    /// abstaining node may have signed there before it lost its record, so a
    /// floor that comes later covers it (rule 5e).
    pub fn note_stored_view(&mut self, view: ViewNumber) {
        self.note_entering(view);
    }

    /// The highest view this node is in, was about to enter, or could enter on
    /// a certificate that it holds; and every view noted from its disk
    /// ([`Self::note_stored_view`]). A PrepareQC of the current view is held
    /// without a move, and leads to the next view.
    pub(super) fn entered_or_entering_view(&self) -> ViewNumber {
        let after = |qc: &QuorumCertificate| match qc.view {
            0 => 0,
            view => view.saturating_add(1),
        };
        self.round_state
            .current_view()
            .max(self.view_entry.entering)
            .max(self.view_entry.durable_enter)
            .max(self.view_entry.best.as_ref().map_or(0, |(enter, _)| *enter))
            .max(after(self.round_state.locked_qc()))
            .max(after(self.round_state.last_committed_qc()))
    }

    /// While this node abstains, a verified QC that leads above its view is
    /// written as the entry record at once: an operator floor comes with a
    /// restart, which must still know how far this key may have been (rule 5e).
    /// A failed write leaves the QC known in memory only.
    pub(super) fn keep_certificate_while_abstaining(&mut self, qc: &QuorumCertificate) {
        if !self.round_state.abstaining() || qc.view < self.round_state.current_view() {
            return;
        }
        self.note_entering(qc.view.saturating_add(1));
        if let Err(error) = self.journal_view_entry(EntryCertificate::Qc(qc.clone())) {
            tracing::warn!(target: "n42::cl::view_entry", qc_view = qc.view, %error,
                "abstaining: a verified QC was not written; a restart does not know it");
        }
    }

    /// `enter()` of the record durable in the entry journal (0: none).
    pub fn durable_entry_enter(&self) -> ViewNumber {
        self.view_entry.durable_enter
    }

    /// The held certificate with the largest `enter()` (QC, TC or JC), as
    /// last offered to the entry bookkeeping; it includes the record read
    /// at start. The V14-1 responder considers it beside the lock, the last
    /// CommitQC and the highest verified TC.
    pub fn best_entry_certificate(&self) -> Option<&EntryCertificate> {
        self.view_entry.best.as_ref().map(|(_, cert)| cert)
    }

    /// V14-1: whether this node's journals back a view report: a durable
    /// certificate enters at or above every view its key may have signed in
    /// ([`Self::view_report_watermark`]). Never while it abstains: its record
    /// is lost and nothing bounds what the key signed. The requester's floor
    /// is safe only under this invariant (devlog-292, devlog-294).
    ///
    /// This is the stricter of the two forms the spec allows (n42-90,
    /// 2026-12-03): an `E < S` node answers once a certificate with
    /// `enter >= S` is *journalled* (the entry record, or the durable lock
    /// and snapshot QCs read at start), not merely held in memory.
    ///
    /// AM50 (PR #170 second review N3): a durable record that is a QC
    /// unverified at restore backs nothing until it is verified.
    pub fn view_reports_backed(&self) -> bool {
        // Ruling 52 (f): the best certificate left would understate the views
        // this node has been in.
        if self.round_state.abstaining() || self.withholds_certificate() {
            return false;
        }
        let durable = match self.view_entry.durable_cert.as_ref() {
            Some(EntryCertificate::Qc(qc)) if self.unverified_at_restore(qc) => 0,
            _ => self.view_entry.durable_enter,
        };
        durable.max(self.view_entry.start_enter) >= self.view_report_watermark()
    }

    /// AM50 (PR #170 second review N3): [`Self::restore_view_entry`] ran
    /// before the restart view marked a lock or committed QC unverified, so
    /// it held them as entry certificates. Called by the restart view once
    /// the marks are set: a marked QC is dropped from the held best
    /// certificate (it is not offered to view-cert or view-report requests)
    /// and from `start_enter`; the start record and the other held
    /// certificates are offered again.
    pub(super) fn exclude_unverified_from_view_entry(&mut self) {
        let marked = |engine: &Self, cert: &EntryCertificate| matches!(cert, EntryCertificate::Qc(qc) if engine.unverified_at_restore(qc));
        if !self
            .view_entry
            .best
            .as_ref()
            .is_some_and(|(_, cert)| marked(self, cert))
        {
            return;
        }
        self.view_entry.best = None;
        if let Some(record) = self.view_entry.start_record.clone()
            && !marked(self, &record)
        {
            self.offer_entry_certificate(record);
        }
        self.offer_held_certificates();
        let held = self.view_entry.best.as_ref().map_or(0, |(enter, _)| *enter);
        self.view_entry.start_enter = self.view_entry.start_enter.min(held);
    }

    /// Start: classifies the journals and seeds the entry bookkeeping. Call
    /// once the engine holds its recovered lock, committed QC, vote
    /// watermarks (including the E7a timeout floor) and vote floor. `record` is
    /// the entry record read from disk (`None` when absent or damaged), and
    /// `vote_log_present` whether the vote log records anything.
    pub fn restore_view_entry(
        &mut self,
        record: Option<EntryCertificate>,
        vote_log_present: bool,
    ) -> ViewEntryStart {
        let fresh = !vote_log_present && record.is_none();
        if let Some(cert) = record {
            let enter = self.entry_enter(&cert);
            self.view_entry.durable_enter = enter;
            self.view_entry.start_record = Some(cert.clone());
            self.view_entry.durable_cert = Some(cert.clone());
            self.offer_entry_certificate(cert);
        }
        self.offer_held_certificates();
        let enter = self.view_entry.best.as_ref().map_or(0, |(e, _)| *e);
        self.view_entry.start_enter = enter;
        let signed = self.view_report_watermark();
        if fresh {
            ViewEntryStart::Fresh
        } else if enter >= signed {
            ViewEntryStart::Consistent { enter, signed }
        } else {
            ViewEntryStart::Unbacked { enter, signed }
        }
    }

    /// Records `cert` as held when it enters further than the best one.
    pub(super) fn offer_entry_certificate(&mut self, cert: EntryCertificate) {
        let enter = self.entry_enter(&cert);
        if self
            .view_entry
            .best
            .as_ref()
            .is_none_or(|(best, _)| enter > *best)
        {
            self.view_entry.best = Some((enter, cert));
        }
    }

    /// The certificates the engine holds anyway: its lock, its durable lock,
    /// its last CommitQC and its highest verified TC.
    pub(super) fn offer_held_certificates(&mut self) {
        let qcs = [
            self.round_state.locked_qc().clone(),
            self.durable_locked_qc.clone(),
            self.round_state.last_committed_qc().clone(),
        ];
        for qc in qcs {
            // AM50 items 3 and 7a: not held while unverified at restore.
            if self.unverified_at_restore(&qc) {
                continue;
            }
            self.offer_entry_certificate(EntryCertificate::Qc(qc));
        }
        if let Some(tc) = self.highest_verified_tc.clone() {
            self.offer_entry_certificate(EntryCertificate::Tc(Box::new(tc)));
        }
    }

    /// AM48 F8 and section 4: journals `cert` as the entry record before
    /// the entry it backs moves the lock or the view. Called by every entry
    /// on a QC or a TC (the QC jump, a received or formed TC). A failed write
    /// is an error and changes nothing, not even the held best certificate,
    /// so the caller adopts nothing (the node stays in its view, the lock
    /// where it was). A record already durable at or above `enter(cert)`
    /// is not rewritten.
    pub(super) fn journal_view_entry(&mut self, cert: EntryCertificate) -> ConsensusResult<()> {
        let enter = self.entry_enter(&cert);
        if self.view_entry.durable_enter < enter {
            self.vote_log.record_view_entry(&cert).map_err(|e| {
                ConsensusError::VoteLogFsync(format!("view entry for view {enter}: {e}"))
            })?;
            self.view_entry.durable_enter = enter;
            self.view_entry.durable_cert = Some(cert.clone());
            self.view_entry.withheld = None;
        }
        self.offer_entry_certificate(cert);
        Ok(())
    }

    /// Write order: before the first signature in `view` and before its
    /// vote-log watermark, makes the best held entry certificate durable
    /// when the journal does not yet back `view`. A failed write is an
    /// error: the caller does not sign. Without any certificate that enters
    /// `view` (a start in a view past every held certificate) the node still
    /// signs by its vote log, but its view reports are withheld until a
    /// later entry backs them.
    pub(super) fn ensure_view_entry_durable(&mut self, view: ViewNumber) -> ConsensusResult<()> {
        if self.view_entry.durable_enter >= view {
            return Ok(());
        }
        self.offer_held_certificates();
        if let Some((enter, cert)) = self.view_entry.best.as_ref()
            && *enter > self.view_entry.durable_enter
        {
            let enter = *enter;
            self.vote_log.record_view_entry(cert).map_err(|e| {
                ConsensusError::VoteLogFsync(format!("view entry for view {view}: {e}"))
            })?;
            self.view_entry.durable_enter = enter;
            self.view_entry.durable_cert = Some(cert.clone());
            self.view_entry.withheld = None;
        }
        if self
            .view_entry
            .durable_enter
            .max(self.view_entry.start_enter)
            < view
            && self.view_entry.unbacked_view < view
        {
            self.view_entry.unbacked_view = view;
            tracing::warn!(
                target: "n42::cl::engine",
                view,
                entry_enter = self.view_entry.durable_enter,
                "signing without a durable entry certificate for this view; V14-1 view reports are withheld until one backs them"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::quorum::TimeoutCollector;
    use crate::{EngineOutput, EpochManager, ValidatorSet, VoteLogWriter};
    use alloy_primitives::Address;
    use n42_chainspec::ValidatorInfo;
    use n42_primitives::BlsSecretKey;
    use n42_primitives::bls::AggregateSignature;
    use n42_primitives::consensus::ConsensusMessage;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    fn key(i: u8) -> BlsSecretKey {
        BlsSecretKey::key_gen(&[i + 1; 32]).unwrap()
    }

    fn set() -> ValidatorSet {
        let infos: Vec<_> = (0..4)
            .map(|i| ValidatorInfo {
                address: Address::with_last_byte(i),
                bls_public_key: key(i).public_key(),
                p2p_peer_id: None,
            })
            .collect();
        ValidatorSet::new(&infos, 1)
    }

    /// Records the journal calls in order; `fail_entry` refuses entries.
    #[derive(Debug, Default)]
    struct Journal {
        calls: Mutex<Vec<String>>,
        fail_entry: bool,
    }

    impl VoteLogWriter for Journal {
        fn record_vote(&self, view: u64) -> ConsensusResult<()> {
            self.calls.lock().unwrap().push(format!("vote:{view}"));
            Ok(())
        }
        fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
            self.calls.lock().unwrap().push(format!("commit:{view}"));
            Ok(())
        }
        fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
            self.calls.lock().unwrap().push(format!("timeout:{view}"));
            Ok(())
        }
        fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
            self.calls.lock().unwrap().push(format!("floor:{view}"));
            Ok(())
        }
        fn record_view_entry(&self, cert: &EntryCertificate) -> ConsensusResult<()> {
            if self.fail_entry {
                return Err(ConsensusError::VoteLogFsync("disk full".into()));
            }
            let view = match cert {
                EntryCertificate::Qc(qc) => qc.view,
                EntryCertificate::Tc(tc) => tc.view,
                EntryCertificate::Jc(jc) => jc.enter(),
            };
            self.calls
                .lock()
                .unwrap()
                .push(format!("entry:{}:{view}", cert.kind()));
            Ok(())
        }
    }

    fn engine(journal: Arc<Journal>) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let (tx, rx) = mpsc::channel(64);
        let engine = ConsensusEngine::with_epoch_manager_and_vote_log(
            0,
            key(0),
            EpochManager::new(set()),
            60_000,
            120_000,
            tx,
            journal,
        );
        (engine, rx)
    }

    #[test]
    fn the_entry_is_journalled_once_per_view_before_its_first_watermark() {
        let journal = Arc::new(Journal::default());
        let (mut engine, _rx) = engine(journal.clone());
        engine.on_timeout().unwrap();
        engine.on_timeout().unwrap();
        assert_eq!(
            *journal.calls.lock().unwrap(),
            ["entry:1:0", "timeout:1", "timeout:1"],
            "the genesis QC enters view 1; written once"
        );
        assert!(engine.view_reports_backed());
        assert_eq!(engine.durable_entry_enter(), 1);
    }

    /// A CommitVote in a view without a Round-1 vote there (the proposal
    /// was missed) still writes the entry before the lock and its watermark.
    #[test]
    fn a_commit_vote_without_a_round1_vote_journals_the_entry_first() {
        let journal = Arc::new(Journal::default());
        let (mut engine, mut rx) = engine(journal.clone());
        let block_hash = alloy_primitives::B256::repeat_byte(0xB1);
        let message = crate::protocol::quorum::signing_message(1, &block_hash);
        let signatures: Vec<_> = (1..4u8).map(|i| key(i).sign(&message)).collect();
        let refs: Vec<_> = signatures.iter().collect();
        let qc = QuorumCertificate {
            view: 1,
            block_hash,
            aggregate_signature: AggregateSignature::aggregate(&refs).unwrap(),
            signers: (0..4).map(|i| i > 0).collect(),
        };
        engine
            .process_event(crate::ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 1,
                    block_hash,
                    qc,
                },
            )))
            .unwrap();
        let sent = std::iter::from_fn(|| rx.try_recv().ok()).any(|output| {
            matches!(
                output,
                EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(_))
            )
        });
        assert!(sent, "the CommitVote leaves");
        // The best held certificate is written: the PrepareQC itself, now
        // the lock (it enters 2 >= 1).
        assert_eq!(*journal.calls.lock().unwrap(), ["entry:1:1", "commit:1"]);
    }

    #[test]
    fn a_failed_entry_write_aborts_the_signature() {
        let journal = Arc::new(Journal {
            fail_entry: true,
            ..Journal::default()
        });
        let (mut engine, mut rx) = engine(journal.clone());
        assert!(engine.on_timeout().is_err());
        assert!(journal.calls.lock().unwrap().is_empty(), "no watermark");
        while let Ok(output) = rx.try_recv() {
            assert!(
                !matches!(
                    output,
                    EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(_))
                ),
                "no Timeout leaves the node"
            );
        }
    }

    /// The next leader forms TC(3) from three timeouts whose high QC is at
    /// view 2: the entry record is written (fsync) before the in-memory lock
    /// moves to that QC, as on the vote path.
    fn form_tc_as_next_leader(engine: &mut ConsensusEngine) -> ConsensusResult<()> {
        let view = 3;
        let next_view = engine.view_after_tc(view);
        assert!(engine.is_leader_for_view(next_view));
        let message = crate::protocol::quorum::timeout_signing_message(view);
        let mut high_qc = QuorumCertificate::genesis();
        high_qc.view = 2;
        high_qc.block_hash = alloy_primitives::B256::repeat_byte(0x22);
        let mut collector = TimeoutCollector::new(view, 4);
        for i in 1..4u8 {
            collector
                .add_verified_timeout(u32::from(i), key(i).sign(&message), high_qc.clone())
                .unwrap();
        }
        engine.timeout_collector = Some(collector);
        engine.try_form_tc_and_advance(view, next_view)
    }

    #[test]
    fn a_failed_entry_write_on_the_tc_path_leaves_the_lock() {
        let journal = Arc::new(Journal {
            fail_entry: true,
            ..Journal::default()
        });
        let (mut failing, mut rx) = engine(journal.clone());
        assert!(form_tc_as_next_leader(&mut failing).is_err());
        assert_eq!(
            failing.round_state.locked_qc().view,
            0,
            "the lock moved before the entry record was durable"
        );
        assert_eq!(failing.round_state.current_view(), 1);
        while let Ok(output) = rx.try_recv() {
            assert!(
                !matches!(
                    output,
                    EngineOutput::BroadcastMessage(ConsensusMessage::NewView(_))
                ),
                "no NewView leaves the node"
            );
        }

        // Control: with a working journal the entry is written, then the
        // lock moves and the view advances.
        let journal = Arc::new(Journal::default());
        let (mut control, _rx) = engine(journal.clone());
        form_tc_as_next_leader(&mut control).unwrap();
        assert_eq!(
            *journal.calls.lock().unwrap(),
            [format!("entry:{ENTRY_KIND_TC}:3")]
        );
        assert_eq!(control.round_state.locked_qc().view, 2);
        assert_eq!(control.round_state.current_view(), 4);
    }

    fn recovered(lock_view: u64, signed: u64) -> ConsensusEngine {
        let (tx, _rx) = mpsc::channel(8);
        let mut lock = QuorumCertificate::genesis();
        lock.view = lock_view;
        ConsensusEngine::with_recovered_state(
            0,
            key(0),
            EpochManager::new(set()),
            60_000,
            120_000,
            tx,
            signed,
            lock,
            QuorumCertificate::genesis(),
            0,
            signed,
        )
    }

    fn qc(view: u64) -> EntryCertificate {
        let mut qc = QuorumCertificate::genesis();
        qc.view = view;
        EntryCertificate::Qc(qc)
    }

    #[test]
    fn restore_takes_the_largest_enter_over_held_certificates() {
        // The snapshot lock QC(7) enters 8, below S = 9; a record QC(8)
        // entering 9 backs it.
        let mut engine = recovered(7, 9);
        assert_eq!(
            engine.restore_view_entry(Some(qc(8)), true),
            ViewEntryStart::Consistent {
                enter: 9,
                signed: 9
            }
        );
        assert!(engine.view_reports_backed());
        // An older record loses to the lock, which still leaves S unbacked.
        let mut engine = recovered(7, 9);
        assert_eq!(
            engine.restore_view_entry(Some(qc(3)), true),
            ViewEntryStart::Unbacked {
                enter: 8,
                signed: 9
            }
        );
        assert!(!engine.view_reports_backed());
        // A lock that enters S backs it without a record.
        let mut engine = recovered(8, 9);
        assert_eq!(
            engine.restore_view_entry(None, true),
            ViewEntryStart::Consistent {
                enter: 9,
                signed: 9
            }
        );
        // No vote log and no record: fresh.
        let mut engine = recovered(0, 0);
        assert_eq!(
            engine.restore_view_entry(None, false),
            ViewEntryStart::Fresh
        );
    }

    #[test]
    fn the_join_certificate_takes_the_lowest_f_plus_1_verified_timeouts() {
        let view = 12;
        let message = crate::protocol::quorum::timeout_signing_message(view);
        let mut collector = TimeoutCollector::new(view, 4);
        for i in [3u8, 1, 2] {
            collector
                .add_verified_timeout(
                    u32::from(i),
                    key(i).sign(&message),
                    QuorumCertificate::genesis(),
                )
                .unwrap();
        }
        // Unverified timeouts never count.
        collector
            .add_timeout(0, key(0).sign(&message), QuorumCertificate::genesis())
            .unwrap();
        let jc = collector.build_join_certificate(2).unwrap();
        assert_eq!(jc.entries, [(1, view), (2, view)]);
        assert_eq!(jc.enter(), view);
        let pks = [key(1).public_key(), key(2).public_key()];
        let refs: Vec<_> = pks.iter().collect();
        AggregateSignature::verify_aggregate(&message, &jc.aggregate_signature, &refs).unwrap();
        assert!(collector.build_join_certificate(4).is_err());
        assert!(collector.build_join_certificate(0).is_err());
    }
}
