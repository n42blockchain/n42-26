//! Cross-client rule: adopting a verified QC advances the view.
//!
//! A node takes some QCs outside a consensus message: a `commit_qc/1` answer
//! during range catch-up, and the CP1 bundle's anchor Commit QC at start.
//! Before this rule such a QC fed only the importer, so a node (or a whole
//! fleet) started from a CP1 bundle stayed at view 1 until a peer above it
//! sent a message carrying a QC, and every TC moves only one tenure further:
//! a fleet in which every member starts from the bundle never reached its
//! vote floor (cold-start stall).
//!
//! The rule: a QC this node adopts, pulled or fetched, is verified by the
//! engine like a message-carried QC and then
//! - at or above the current view (so `qc.view + 1` is ahead): goes through
//!   the QC jump (lock on it, move to
//!   `qc.view + 1`, ask for sync, emit `ViewChanged`), exactly as the QC of
//!   a far-future message. The jump is journalled as the jump always is: the
//!   lock is offered as the view entry before the first signature in the new
//!   view, and the orchestrator snapshots on `ViewChanged`;
//! - below the view and above the lock: taken as the lock (AM38 item 1).
//!
//! The vote floor (AM43) and every vote clock are untouched: the jump casts
//! no vote, and the floor is never lowered. No client depends on a peer
//! advancing first.

use n42_primitives::consensus::QuorumCertificate;

use super::state_machine::ConsensusEngine;
use crate::error::ConsensusResult;

/// What [`ConsensusEngine::adopt_verified_qc`] did with a QC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QcAdoption {
    /// At or above the view, verified: the engine jumped to `qc.view + 1`.
    Jumped,
    /// Below the view (or the genesis QC): no jump; the QC raised the lock
    /// if it was above it and verified.
    NotAbove,
    /// At or above the view but it does not verify: ignored.
    Unverified,
}

impl ConsensusEngine {
    /// Adopts a QC this node obtained outside a consensus message (a
    /// `commit_qc/1` answer, the CP1 anchor QC, a counted view report's QC).
    /// The caller may have verified it already; the engine verifies it again
    /// with the same check as a message-carried QC (either domain, the set
    /// of the QC's own epoch). The genesis QC is ignored.
    pub fn adopt_verified_qc(&mut self, qc: &QuorumCertificate) -> ConsensusResult<QcAdoption> {
        if qc.view == 0 {
            return Ok(QcAdoption::NotAbove);
        }
        if qc.view >= self.round_state.current_view() {
            return match self.verify_qc_any_domain_or_known(qc) {
                Ok(()) => {
                    self.note_verified_qc(qc);
                    self.jump_to_verified_qc(qc, qc.view)?;
                    Ok(QcAdoption::Jumped)
                }
                Err(error) => {
                    tracing::debug!(target: "n42::cl::engine", qc_view = qc.view, %error, "adopted QC above the view does not verify");
                    Ok(QcAdoption::Unverified)
                }
            };
        }
        self.adopt_qc_if_higher(qc, false);
        Ok(QcAdoption::NotAbove)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::quorum::{VoteCollector, signing_message};
    use crate::protocol::view_entry::EntryCertificate;
    use crate::{EngineOutput, ValidatorSet, VoteLogWriter};
    use alloy_primitives::{Address, B256};
    use n42_chainspec::ValidatorInfo;
    use n42_primitives::BlsSecretKey;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    fn keys(n: u8) -> Vec<BlsSecretKey> {
        (0..n)
            .map(|i| BlsSecretKey::key_gen(&[0x60 + i; 32]).unwrap())
            .collect()
    }

    fn set(sks: &[BlsSecretKey]) -> ValidatorSet {
        let infos: Vec<_> = sks
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        ValidatorSet::new(&infos, (sks.len() as u32 - 1) / 3)
    }

    fn qc(view: u64, hash: B256, sks: &[BlsSecretKey], vs: &ValidatorSet) -> QuorumCertificate {
        let mut collector = VoteCollector::new(view, hash, vs.len());
        for (i, sk) in sks.iter().enumerate().take(3) {
            collector
                .add_vote(i as u32, sk.sign(&signing_message(view, &hash)))
                .unwrap();
        }
        collector.build_qc(vs).unwrap()
    }

    /// Records the journal calls in order.
    #[derive(Debug, Default)]
    struct Journal(Mutex<Vec<String>>);

    impl VoteLogWriter for Journal {
        fn record_vote(&self, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("vote:{view}"));
            Ok(())
        }
        fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("commit:{view}"));
            Ok(())
        }
        fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("timeout:{view}"));
            Ok(())
        }
        fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("floor:{view}"));
            Ok(())
        }
        fn record_view_entry(&self, cert: &EntryCertificate) -> ConsensusResult<()> {
            let entry = match cert {
                EntryCertificate::Qc(qc) => format!("entry:qc:{}", qc.view),
                EntryCertificate::Tc(tc) => format!("entry:tc:{}", tc.view),
                EntryCertificate::Jc(_) => "entry:jc".to_string(),
            };
            self.0.lock().unwrap().push(entry);
            Ok(())
        }
    }

    fn engine(
        sks: &[BlsSecretKey],
        vs: &ValidatorSet,
        index: u32,
    ) -> (ConsensusEngine, Arc<Journal>, mpsc::Receiver<EngineOutput>) {
        let (tx, rx) = mpsc::channel(256);
        let mut engine = ConsensusEngine::new(
            index,
            sks[index as usize].clone(),
            vs.clone(),
            60_000,
            120_000,
            tx,
        );
        let journal = Arc::new(Journal::default());
        engine.set_vote_log(journal.clone());
        (engine, journal, rx)
    }

    fn drain(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<EngineOutput> {
        let mut outputs = Vec::new();
        while let Ok(output) = rx.try_recv() {
            outputs.push(output);
        }
        outputs
    }

    /// A fetched QC above the view moves a fresh engine to `qc.view + 1`
    /// through the QC jump: lock, sync request and `ViewChanged`. The jump
    /// is journalled (the lock is the view entry written before the first
    /// signature), the vote floor stays and no vote is cast at or below it.
    #[test]
    fn adopted_qc_above_the_view_jumps_locks_and_journals() {
        let sks = keys(4);
        let vs = set(&sks);
        let (mut engine, journal, mut rx) = engine(&sks, &vs, 3);
        engine.set_vote_floor(60);
        let fetched = qc(40, B256::repeat_byte(0x40), &sks, &vs);

        assert_eq!(
            engine.adopt_verified_qc(&fetched).unwrap(),
            QcAdoption::Jumped
        );
        assert_eq!(engine.current_view(), 41);
        assert_eq!(engine.locked_qc().view, 40);
        assert_eq!(engine.vote_floor(), 60, "the floor is never lowered");
        let outputs = drain(&mut rx);
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SyncRequired {
                local_view: 1,
                target_view: 41
            }
        )));
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::ViewChanged { new_view: 41 }))
        );
        assert!(
            journal.0.lock().unwrap().is_empty(),
            "the jump signs nothing"
        );

        // The first signature in the new view (a Timeout) is preceded by the
        // view entry the jump earned.
        engine.on_timeout().unwrap();
        let calls = journal.0.lock().unwrap().clone();
        assert_eq!(
            calls.first().map(String::as_str),
            Some("entry:qc:40"),
            "{calls:?}"
        );
        assert!(calls.contains(&"timeout:41".to_string()), "{calls:?}");
    }

    /// A QC at or below the view is not a jump; above the lock it becomes
    /// the lock. A forged QC above the view and the genesis QC change
    /// nothing, and a lower QC never lowers the lock or the view.
    #[test]
    fn adopted_qc_not_above_the_view_or_forged_does_not_jump() {
        let sks = keys(4);
        let vs = set(&sks);
        let (mut engine, _, mut rx) = engine(&sks, &vs, 0);

        let mut forged = qc(30, B256::repeat_byte(0x30), &sks, &vs);
        forged.block_hash = B256::repeat_byte(0x31);
        assert_eq!(
            engine.adopt_verified_qc(&forged).unwrap(),
            QcAdoption::Unverified
        );
        assert_eq!(engine.current_view(), 1);
        assert_eq!(
            engine
                .adopt_verified_qc(&QuorumCertificate::genesis())
                .unwrap(),
            QcAdoption::NotAbove
        );
        assert_eq!(engine.current_view(), 1);

        let high = qc(30, B256::repeat_byte(0x30), &sks, &vs);
        assert_eq!(engine.adopt_verified_qc(&high).unwrap(), QcAdoption::Jumped);
        assert_eq!(engine.current_view(), 31);
        drain(&mut rx);

        let lower = qc(20, B256::repeat_byte(0x20), &sks, &vs);
        assert_eq!(
            engine.adopt_verified_qc(&lower).unwrap(),
            QcAdoption::NotAbove
        );
        assert_eq!(engine.locked_qc().view, 30);
        assert_eq!(engine.current_view(), 31);
        // Adopting the same QC again is a no-op.
        assert_eq!(
            engine.adopt_verified_qc(&high).unwrap(),
            QcAdoption::NotAbove
        );
        assert!(drain(&mut rx).is_empty());
    }
}
