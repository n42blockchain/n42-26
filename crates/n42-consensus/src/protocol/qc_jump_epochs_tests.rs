//! A QC jump across tens of thousands of epoch boundaries (mxcp1s v3).
//!
//! A node at view 8 of a chain with `epochLength` 200 received a message
//! carrying a verified QC at view 14,701,376. The jump crossed 73,506 epoch
//! boundaries one by one and emitted an EpochTransition for each into the
//! bounded output channel; the channel filled, the jump failed half-applied
//! (lock raised, epoch manager partly advanced, view still 8), and the node
//! stayed at view 8 for over two minutes while every later message moved the
//! epoch manager another channel's worth forward.
//!
//! These tests pin the fix: the jump lands at `qc.view + 1` in the right
//! epoch in one step, emits no EpochTransition when membership is
//! unchanged (at most one when it changes), and is all-or-nothing when the
//! output channel is full or closed.

use alloy_primitives::{Address, B256};
use n42_chainspec::ValidatorInfo;
use n42_primitives::BlsSecretKey;
use n42_primitives::consensus::{ConsensusMessage, Decide, Proposal, QuorumCertificate};
use tokio::sync::mpsc;

use super::qc_adopt::QcAdoption;
use super::quorum::{VoteCollector, commit_signing_message, proposal_signing_message};
use super::state_machine::{ConsensusEngine, ConsensusEvent, EngineOutput};
use crate::validator::{DEFAULT_MAX_HISTORICAL_EPOCHS, EpochManager, ValidatorSet};

/// The live numbers: a node at view 8, a QC at 14,701,376, epoch length 200.
const START_VIEW: u64 = 8;
const QC_VIEW: u64 = 14_701_376;
const TARGET_VIEW: u64 = QC_VIEW + 1;
const EPOCH_LENGTH: u64 = 200;
/// `(TARGET_VIEW - 1) / EPOCH_LENGTH`: 73,506 boundaries from epoch 0.
const TARGET_EPOCH: u64 = 73_506;
/// Small enough that one output per boundary would overflow it at once.
const CHANNEL: usize = 8;

fn keys() -> Vec<BlsSecretKey> {
    (0..4u8)
        .map(|i| BlsSecretKey::key_gen(&[0x70 + i; 32]).unwrap())
        .collect()
}

fn infos(sks: &[BlsSecretKey]) -> Vec<ValidatorInfo> {
    sks.iter()
        .enumerate()
        .map(|(i, sk)| ValidatorInfo {
            address: Address::with_last_byte(i as u8),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        })
        .collect()
}

/// Validator `index` of a fixed-membership (Profile 1 style) committee at
/// view 8 with an output channel of `capacity`.
fn engine_at_view_8(
    index: u32,
    capacity: usize,
) -> (
    ConsensusEngine,
    Vec<BlsSecretKey>,
    ValidatorSet,
    mpsc::Receiver<EngineOutput>,
) {
    let sks = keys();
    let vs = ValidatorSet::new(&infos(&sks), 1);
    let mut epochs = EpochManager::with_epoch_length(vs.clone(), EPOCH_LENGTH);
    epochs.set_fixed_membership(true);
    let (tx, mut rx) = mpsc::channel(capacity);
    let mut engine = ConsensusEngine::with_epoch_manager(
        index,
        sks[index as usize].clone(),
        epochs,
        60_000,
        120_000,
        tx,
    );
    engine.advance_to_view(START_VIEW).unwrap();
    while rx.try_recv().is_ok() {}
    assert_eq!(engine.current_view(), START_VIEW);
    assert_eq!(engine.epoch_manager().current_epoch(), 0);
    (engine, sks, vs, rx)
}

fn prepare_qc(view: u64, hash: B256, sks: &[BlsSecretKey], vs: &ValidatorSet) -> QuorumCertificate {
    let mut collector = VoteCollector::new(view, hash, vs.len());
    for i in 0..3u32 {
        collector
            .add_vote(
                i,
                sks[i as usize].sign(&super::quorum::signing_message(view, &hash)),
            )
            .unwrap();
    }
    collector.build_qc(vs).unwrap()
}

fn commit_qc(view: u64, hash: B256, sks: &[BlsSecretKey], vs: &ValidatorSet) -> QuorumCertificate {
    let message = commit_signing_message(view, &hash, &B256::ZERO);
    let mut collector = VoteCollector::new(view, hash, vs.len());
    for i in 0..3u32 {
        collector
            .add_vote(i, sks[i as usize].sign(&message))
            .unwrap();
    }
    collector.build_qc_with_message(vs, &message).unwrap()
}

/// The leader's proposal for `TARGET_VIEW`, justified by the QC at
/// `QC_VIEW`: a message far beyond the buffering window whose QC drives
/// the jump.
fn far_proposal(engine: &ConsensusEngine, sks: &[BlsSecretKey], vs: &ValidatorSet) -> Proposal {
    let justify_qc = prepare_qc(QC_VIEW, B256::repeat_byte(0x76), sks, vs);
    let block_hash = B256::repeat_byte(0x77);
    let proposer = engine.leader_index_of_view(TARGET_VIEW);
    let message = proposal_signing_message(TARGET_VIEW, &block_hash, &None);
    Proposal {
        view: TARGET_VIEW,
        block_hash,
        justify_qc,
        proposer,
        signature: sks[proposer as usize].sign(&message),
        prepare_qc: None,
        tx_root_hash: None,
        validator_changes: None,
    }
}

fn drain(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<EngineOutput> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn epoch_transitions(outputs: &[EngineOutput]) -> usize {
    outputs
        .iter()
        .filter(|output| matches!(output, EngineOutput::EpochTransition { .. }))
        .count()
}

/// The proposal, then the import reporting its block with the justify block
/// as parent (the extends rule needs the parent before any Round-1 vote).
fn deliver(engine: &mut ConsensusEngine, proposal: &Proposal) -> crate::error::ConsensusResult<()> {
    engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
        proposal.clone(),
    )))?;
    engine.process_event(ConsensusEvent::BlockImportedWithParent {
        block_hash: proposal.block_hash,
        parent_hash: proposal.justify_qc.block_hash,
    })
}

/// Fills the output channel to capacity so the next reservation fails.
fn fill(engine: &ConsensusEngine) -> mpsc::Sender<EngineOutput> {
    let tx = engine.output_tx.clone();
    while tx
        .try_send(EngineOutput::ViewChanged { new_view: 0 })
        .is_ok()
    {}
    tx
}

/// The engine is exactly where it was before a refused jump.
fn assert_untouched(engine: &ConsensusEngine) {
    assert_eq!(engine.current_view(), START_VIEW);
    assert_eq!(engine.locked_qc().view, 0, "the lock is not raised");
    assert_eq!(engine.last_committed_qc().view, 0, "nothing is committed");
    assert_eq!(engine.epoch_manager().current_epoch(), 0, "no epoch moved");
    assert_eq!(engine.epoch_manager().historical_epoch_count(), 0);
}

/// The live case: view 8 → 14,701,377 across 73,506 boundaries with an
/// output channel of 8. One step, the right epoch, no EpochTransition
/// (membership is fixed), and the node then votes on the leader's block.
#[test]
fn a_qc_jump_across_73k_epochs_lands_in_one_step_and_votes() {
    // The test node is a follower of the target view; the proposal comes
    // from its leader.
    let leader = engine_at_view_8(0, CHANNEL)
        .0
        .leader_index_of_view(TARGET_VIEW);
    let follower = (leader + 1) % 4;
    let (mut engine, sks, vs, mut rx) = engine_at_view_8(follower, CHANNEL);
    let proposal = far_proposal(&engine, &sks, &vs);
    assert_eq!(proposal.proposer, leader);

    let started = std::time::Instant::now();
    deliver(&mut engine, &proposal).expect("the jump succeeds with a small channel");
    let elapsed = started.elapsed();

    assert_eq!(engine.current_view(), TARGET_VIEW);
    assert_eq!(engine.epoch_manager().current_epoch(), TARGET_EPOCH);
    assert_eq!(
        engine.epoch_manager().epoch_for_view(TARGET_VIEW),
        TARGET_EPOCH
    );
    assert_eq!(engine.locked_qc().view, QC_VIEW);
    assert!(
        engine.epoch_manager().historical_epoch_count() <= DEFAULT_MAX_HISTORICAL_EPOCHS,
        "history is bounded, not one entry per crossed epoch"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "bounded work: {elapsed:?}"
    );

    let outputs = drain(&mut rx);
    assert_eq!(epoch_transitions(&outputs), 0, "{outputs:?}");
    assert!(outputs.iter().any(|output| matches!(
        output,
        EngineOutput::SyncRequired {
            local_view: START_VIEW,
            target_view: TARGET_VIEW
        }
    )));
    assert!(outputs.iter().any(|output| matches!(
        output,
        EngineOutput::ViewChanged {
            new_view: TARGET_VIEW
        }
    )));
    // The node proceeds normally in the new view: it accepts the leader's
    // proposal and votes for it.
    assert!(
        outputs.iter().any(|output| matches!(
            output,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote))
                | EngineOutput::BroadcastMessage(ConsensusMessage::Vote(vote))
                if vote.view == TARGET_VIEW && vote.block_hash == proposal.block_hash
        )),
        "{outputs:?}"
    );
}

/// A full output channel refuses the jump without changing anything; a
/// later message carrying the QC completes it.
#[test]
fn a_full_output_channel_leaves_the_jump_unapplied_and_a_later_message_completes_it() {
    let (mut engine, sks, vs, mut rx) = engine_at_view_8(1, CHANNEL);
    let proposal = far_proposal(&engine, &sks, &vs);

    let filler = fill(&engine);
    assert!(deliver(&mut engine, &proposal).is_err());
    assert_untouched(&engine);
    let held = drain(&mut rx);
    assert_eq!(held.len(), CHANNEL, "only the filler outputs");
    assert!(
        held.iter()
            .all(|output| matches!(output, EngineOutput::ViewChanged { new_view: 0 }))
    );
    drop(filler);

    deliver(&mut engine, &proposal).expect("the retried jump succeeds");
    assert_eq!(engine.current_view(), TARGET_VIEW);
    assert_eq!(engine.epoch_manager().current_epoch(), TARGET_EPOCH);
    assert_eq!(engine.locked_qc().view, QC_VIEW);
    assert_eq!(epoch_transitions(&drain(&mut rx)), 0);
}

/// A closed output channel also refuses the jump with the engine intact.
#[test]
fn a_closed_output_channel_leaves_the_jump_unapplied() {
    let (mut engine, sks, vs, rx) = engine_at_view_8(1, CHANNEL);
    let proposal = far_proposal(&engine, &sks, &vs);
    drop(rx);
    assert!(deliver(&mut engine, &proposal).is_err());
    assert_untouched(&engine);
}

/// PR #112's path: `adopt_verified_qc` with the same far QC jumps in one
/// step; with a full channel it changes nothing and a retry completes it.
#[test]
fn adopt_verified_qc_jumps_across_73k_epochs_atomically() {
    let (mut engine, sks, vs, mut rx) = engine_at_view_8(1, CHANNEL);
    let qc = commit_qc(QC_VIEW, B256::repeat_byte(0x78), &sks, &vs);

    let filler = fill(&engine);
    assert!(engine.adopt_verified_qc(&qc).is_err());
    assert_untouched(&engine);
    drain(&mut rx);
    drop(filler);

    assert_eq!(engine.adopt_verified_qc(&qc).unwrap(), QcAdoption::Jumped);
    assert_eq!(engine.current_view(), TARGET_VIEW);
    assert_eq!(engine.epoch_manager().current_epoch(), TARGET_EPOCH);
    assert_eq!(engine.locked_qc().view, QC_VIEW);
    let outputs = drain(&mut rx);
    assert_eq!(epoch_transitions(&outputs), 0);
    assert!(
        outputs.len() <= 2,
        "SyncRequired and ViewChanged: {outputs:?}"
    );
}

/// Range catch-up's epoch advance: one call across 73,506 boundaries is
/// one step with no output and no view change, and needs no channel slot
/// when membership is unchanged.
#[test]
fn a_catch_up_epoch_advance_across_73k_epochs_is_one_step() {
    let (mut engine, _sks, _vs, mut rx) = engine_at_view_8(1, 1);
    let _filler = fill(&engine);
    engine.advance_epochs_for_committed_view(QC_VIEW).unwrap();
    assert_eq!(engine.current_view(), START_VIEW);
    assert_eq!(
        engine.epoch_manager().current_epoch(),
        (QC_VIEW - 1) / EPOCH_LENGTH
    );
    assert!(engine.epoch_manager().historical_epoch_count() <= DEFAULT_MAX_HISTORICAL_EPOCHS);
    assert_eq!(epoch_transitions(&drain(&mut rx)), 0);

    // Idempotent and never backwards.
    engine.advance_epochs_for_committed_view(QC_VIEW).unwrap();
    engine.advance_epochs_for_committed_view(9).unwrap();
    assert_eq!(
        engine.epoch_manager().current_epoch(),
        (QC_VIEW - 1) / EPOCH_LENGTH
    );
}

/// A staged set activated by a jump across many boundaries: exactly one
/// EpochTransition, for the final epoch, and the local index follows the
/// new set. With a full channel the advance is refused untouched, for the
/// view advance and the catch-up advance alike.
#[test]
fn a_membership_change_across_many_epochs_emits_one_transition() {
    let sks = keys();
    let old = infos(&sks);
    // Same keys, new order: validator 0 becomes index 2.
    let new = vec![
        old[1].clone(),
        old[3].clone(),
        old[0].clone(),
        old[2].clone(),
    ];
    let make = || {
        let mut epochs = EpochManager::with_epoch_length(ValidatorSet::new(&old, 1), EPOCH_LENGTH);
        epochs.stage_next_epoch(&new, 1).unwrap();
        let (tx, rx) = mpsc::channel(CHANNEL);
        let engine =
            ConsensusEngine::with_epoch_manager(0, sks[0].clone(), epochs, 60_000, 120_000, tx);
        (engine, rx)
    };

    // Live view advance.
    let (mut engine, mut rx) = make();
    let filler = fill(&engine);
    assert!(engine.advance_to_view(TARGET_VIEW).is_err());
    assert_eq!(engine.current_view(), 1);
    assert_eq!(engine.epoch_manager().current_epoch(), 0);
    assert!(engine.epoch_manager().has_staged_next(), "still staged");
    assert_eq!(engine.my_index(), 0);
    drain(&mut rx);
    drop(filler);

    engine.advance_to_view(TARGET_VIEW).unwrap();
    assert_eq!(engine.current_view(), TARGET_VIEW);
    assert_eq!(engine.epoch_manager().current_epoch(), TARGET_EPOCH);
    assert!(!engine.epoch_manager().has_staged_next());
    assert_eq!(engine.my_index(), 2);
    let transitions: Vec<_> = drain(&mut rx)
        .into_iter()
        .filter(|output| matches!(output, EngineOutput::EpochTransition { .. }))
        .collect();
    assert_eq!(transitions.len(), 1, "{transitions:?}");
    assert!(matches!(
        transitions[0],
        EngineOutput::EpochTransition {
            new_epoch: TARGET_EPOCH,
            validator_count: 4
        }
    ));

    // Catch-up advance.
    let (mut engine, mut rx) = make();
    let filler = fill(&engine);
    assert!(engine.advance_epochs_for_committed_view(QC_VIEW).is_err());
    assert_eq!(engine.epoch_manager().current_epoch(), 0);
    assert!(engine.epoch_manager().has_staged_next());
    drain(&mut rx);
    drop(filler);
    engine.advance_epochs_for_committed_view(QC_VIEW).unwrap();
    assert_eq!(engine.epoch_manager().current_epoch(), TARGET_EPOCH);
    assert_eq!(engine.my_index(), 2);
    assert_eq!(epoch_transitions(&drain(&mut rx)), 1);
}

/// The Decide path the live node took alongside the jump: a Decide far
/// above the view used to raise the lock, record the commit and send
/// BlockCommitted, then fail in the view advance with the view still at 8
/// (snapshot refused: `locked_qc.view (14701392) > current_view (8)`).
/// With a full channel nothing moves now; the retry commits and advances.
#[test]
fn a_far_decide_with_a_full_channel_moves_nothing_and_the_retry_commits() {
    let (mut engine, sks, vs, mut rx) = engine_at_view_8(1, CHANNEL);
    let block_hash = B256::repeat_byte(0x79);
    let decide = Decide {
        view: QC_VIEW,
        block_hash,
        commit_qc: commit_qc(QC_VIEW, block_hash, &sks, &vs),
        validator_changes_hash: B256::ZERO,
    };
    let send = |engine: &mut ConsensusEngine| {
        engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
            decide.clone(),
        )))
    };

    let filler = fill(&engine);
    assert!(send(&mut engine).is_err());
    assert_untouched(&engine);
    drain(&mut rx);
    drop(filler);

    send(&mut engine).expect("the retried Decide commits");
    assert_eq!(engine.current_view(), TARGET_VIEW);
    assert_eq!(engine.epoch_manager().current_epoch(), TARGET_EPOCH);
    assert_eq!(engine.locked_qc().view, QC_VIEW);
    assert_eq!(engine.last_committed_qc().view, QC_VIEW);
    let outputs = drain(&mut rx);
    assert_eq!(epoch_transitions(&outputs), 0);
    assert_eq!(
        outputs
            .iter()
            .filter(|output| matches!(output, EngineOutput::BlockCommitted { .. }))
            .count(),
        1,
        "{outputs:?}"
    );
    assert!(outputs.iter().any(|output| matches!(
        output,
        EngineOutput::ViewChanged {
            new_view: TARGET_VIEW
        }
    )));
}

/// Records the journal calls in order (view entry and vote-log watermarks).
#[derive(Debug, Default)]
struct Journal(std::sync::Mutex<Vec<String>>);

impl Journal {
    fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl crate::VoteLogWriter for Journal {
    fn record_vote(&self, view: u64) -> crate::error::ConsensusResult<()> {
        self.0.lock().unwrap().push(format!("vote:{view}"));
        Ok(())
    }
    fn record_commit_vote(&self, view: u64) -> crate::error::ConsensusResult<()> {
        self.0.lock().unwrap().push(format!("commit:{view}"));
        Ok(())
    }
    fn record_timeout(&self, view: u64) -> crate::error::ConsensusResult<()> {
        self.0.lock().unwrap().push(format!("timeout:{view}"));
        Ok(())
    }
    fn record_vote_floor(&self, view: u64) -> crate::error::ConsensusResult<()> {
        self.0.lock().unwrap().push(format!("floor:{view}"));
        Ok(())
    }
    fn record_view_entry(
        &self,
        cert: &super::view_entry::EntryCertificate,
    ) -> crate::error::ConsensusResult<()> {
        use super::view_entry::EntryCertificate;
        let entry = match cert {
            EntryCertificate::Qc(qc) => format!("entry:qc:{}", qc.view),
            EntryCertificate::Tc(tc) => format!("entry:tc:{}", tc.view),
            EntryCertificate::Jc(_) => "entry:jc".to_string(),
        };
        self.0.lock().unwrap().push(entry);
        Ok(())
    }
}

fn journalled(engine: &mut ConsensusEngine) -> std::sync::Arc<Journal> {
    let journal = std::sync::Arc::new(Journal::default());
    engine.set_vote_log(journal.clone());
    journal
}

/// Write order on the message QC jump: the jump itself signs and writes
/// nothing; the first signature in the new view (the vote on the leader's
/// proposal) is preceded by the durable view entry the jump earned (the
/// QC at 14,701,376, which enters 14,701,377).
#[test]
fn the_message_qc_jump_journals_its_entry_before_the_first_vote() {
    let leader = engine_at_view_8(0, CHANNEL)
        .0
        .leader_index_of_view(TARGET_VIEW);
    let (mut engine, sks, vs, _rx) = engine_at_view_8((leader + 1) % 4, CHANNEL);
    let journal = journalled(&mut engine);
    let proposal = far_proposal(&engine, &sks, &vs);
    deliver(&mut engine, &proposal).unwrap();
    assert_eq!(
        journal.calls(),
        [format!("entry:qc:{QC_VIEW}"), format!("vote:{TARGET_VIEW}")]
    );
}

/// Write order on the adoption path (`adopt_verified_qc`: range catch-up's
/// fetched QC and the CP1 anchor seeding): nothing at the jump, the entry
/// before the first Timeout in the new view.
#[test]
fn an_adopted_far_qc_journals_its_entry_before_the_first_timeout() {
    let (mut engine, sks, vs, _rx) = engine_at_view_8(1, CHANNEL);
    let journal = journalled(&mut engine);
    let qc = commit_qc(QC_VIEW, B256::repeat_byte(0x7A), &sks, &vs);
    assert_eq!(engine.adopt_verified_qc(&qc).unwrap(), QcAdoption::Jumped);
    assert!(journal.calls().is_empty(), "the jump signs nothing");
    engine.on_timeout().unwrap();
    assert_eq!(
        journal.calls(),
        [
            format!("entry:qc:{QC_VIEW}"),
            format!("timeout:{TARGET_VIEW}")
        ]
    );
}

/// Write order on the TC advance: a TC for view 8 enters view 9; the TC is
/// durable before NewView(9) (when this node leads 9) and before the
/// first Timeout in 9.
#[test]
fn a_tc_advance_journals_the_tc_before_any_signature_in_the_new_view() {
    for index in 0..4u32 {
        let (mut engine, sks, _vs, mut rx) = engine_at_view_8(index, CHANNEL);
        let journal = journalled(&mut engine);
        for sender in (0..4u32).filter(|sender| *sender != index) {
            let message = engine.signing_profile.timeout_message(START_VIEW);
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                    n42_primitives::consensus::TimeoutMessage {
                        view: START_VIEW,
                        high_qc: QuorumCertificate::genesis(),
                        sender,
                        signature: engine.signing_profile.sign(&sks[sender as usize], &message),
                    },
                )))
                .unwrap();
        }
        assert_eq!(engine.current_view(), START_VIEW + 1, "validator {index}");
        let new_view_sent = drain(&mut rx).iter().any(|output| {
            matches!(
                output,
                EngineOutput::BroadcastMessage(ConsensusMessage::NewView(_))
            )
        });
        // The f+1 join may have signed Timeout(8) on the way (AM33(b));
        // what follows it belongs to view 9.
        let in_view_9 = || {
            let calls = journal.calls();
            let start = calls
                .iter()
                .rposition(|call| *call == format!("timeout:{START_VIEW}"))
                .map_or(0, |i| i + 1);
            calls[start..].to_vec()
        };
        let entry = format!("entry:tc:{START_VIEW}");
        if new_view_sent {
            assert_eq!(
                in_view_9(),
                std::slice::from_ref(&entry),
                "validator {index}"
            );
        } else {
            assert!(
                in_view_9().is_empty(),
                "validator {index}: {:?}",
                in_view_9()
            );
        }
        engine.on_timeout().unwrap();
        assert_eq!(
            in_view_9(),
            [entry, format!("timeout:{}", START_VIEW + 1)],
            "validator {index}"
        );
    }
}
