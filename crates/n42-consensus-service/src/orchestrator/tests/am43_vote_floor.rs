//! AM43 interim through the real vote log: a start without the journal and
//! without the operator floor journals the "no floor" marker and abstains,
//! a restart abstains again, the operator floor K then lets it vote above K
//! only, and a knob below the journal's floor leaves the journal floor.

use super::*;
use crate::persistence::{
    FileVoteLog, JournalState, VoteFloorPlan, classify_journal, load_vote_log, plan_vote_floor,
};
use n42_consensus::{ConsensusEvent, VOTE_FLOOR_UNKNOWN, VoteLogWriter};
use n42_primitives::consensus::Proposal;

fn validator_set(count: u8) -> ValidatorSet {
    let validators: Vec<_> = (0..count)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: test_key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&validators, u32::from(count.saturating_sub(1)) / 3)
}

fn proposal(view: u64, block_hash: B256, proposer: u8) -> Proposal {
    let message =
        n42_consensus::protocol::quorum::proposal_signing_message(view, &block_hash, &None);
    Proposal {
        view,
        block_hash,
        justify_qc: QuorumCertificate::genesis(),
        proposer: u32::from(proposer),
        signature: test_key(proposer).sign(&message),
        prepare_qc: None,
        tx_root_hash: None,
        validator_changes: None,
    }
}

/// The start sequence of `bin/n42-node` for a fresh (no-snapshot) engine.
fn start(
    vote_log_path: &std::path::Path,
    knob: Option<u64>,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    let journal = classify_journal(vote_log_path).unwrap();
    let log = Arc::new(FileVoteLog::open(vote_log_path.to_path_buf()).unwrap());
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_epoch_manager_and_vote_log(
        0,
        test_key(0),
        EpochManager::new(validator_set(4)),
        60_000,
        120_000,
        output_tx,
        log.clone(),
    );
    match plan_vote_floor(journal, knob, true) {
        VoteFloorPlan::Floor(floor) => {
            log.record_vote_floor(floor).unwrap();
            engine.set_vote_floor(floor);
        }
        VoteFloorPlan::Abstain => {
            log.record_vote_floor(VOTE_FLOOR_UNKNOWN).unwrap();
            engine.allow_floor_from_reports();
            engine.abstain_without_vote_floor();
        }
        VoteFloorPlan::None => {}
    }
    (engine, output_rx)
}

fn votes(rx: &mut mpsc::Receiver<EngineOutput>) -> usize {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|o| {
            matches!(
                o,
                EngineOutput::SendToValidator(
                    _,
                    ConsensusMessage::Vote(_) | ConsensusMessage::CommitVote(_)
                )
            )
        })
        .count()
}

/// The proposal, then its import (the Round-1 vote needs the block's
/// parent; a genesis justify has no block to compare with).
fn offer(engine: &mut ConsensusEngine, view: u64, byte: u8) {
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal(view, B256::repeat_byte(byte), 1),
        )))
        .unwrap();
    engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: B256::repeat_byte(byte),
            parent_hash: B256::ZERO,
        })
        .unwrap();
}

#[test]
fn am43_floor_is_persisted_on_first_write_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let vote_log_path = dir.path().join("vote_log.bin");
    assert_eq!(
        classify_journal(&vote_log_path).unwrap(),
        JournalState::Missing
    );

    // ---- No journal, no knob: the marker is the first write; abstain. ----
    {
        let (mut engine, mut rx) = start(&vote_log_path, None);
        assert!(engine.is_abstaining());
        assert_eq!(
            load_vote_log(&vote_log_path).unwrap().vote_floor,
            VOTE_FLOOR_UNKNOWN
        );
        offer(&mut engine, 1, 0xA1);
        assert_eq!(votes(&mut rx), 0, "abstaining");
    }

    // ---- Restart still without the knob: the journal is present now, but
    // it recorded no floor source, so the node abstains again. ----
    {
        let (mut engine, mut rx) = start(&vote_log_path, None);
        assert!(engine.is_abstaining(), "the marker survives the restart");
        offer(&mut engine, 1, 0xA2);
        assert_eq!(votes(&mut rx), 0);
    }

    // ---- Restart with knob K = 1: votes only above 1; the floor is
    // journalled. ----
    {
        let (mut engine, mut rx) = start(&vote_log_path, Some(1));
        assert!(!engine.is_abstaining());
        assert_eq!(engine.vote_floor(), 1);
        assert_eq!(load_vote_log(&vote_log_path).unwrap().vote_floor, 1);
        offer(&mut engine, 1, 0xA3);
        assert_eq!(votes(&mut rx), 0, "no vote at K");
    }

    // ---- Restart without the knob: the journalled floor holds. ----
    let (engine, _rx) = start(&vote_log_path, None);
    assert!(!engine.is_abstaining());
    assert_eq!(engine.vote_floor(), 1);
}

#[test]
fn am43_operator_floor_on_a_missing_journal_votes_above_it() {
    let dir = tempfile::tempdir().unwrap();
    let vote_log_path = dir.path().join("vote_log.bin");
    let (mut engine, mut rx) = start(&vote_log_path, Some(0));
    assert!(!engine.is_abstaining());
    offer(&mut engine, 1, 0xB1);
    assert_eq!(votes(&mut rx), 1, "K = 0: votes in view 1");
}

#[test]
fn am43_knob_below_the_journal_floor_leaves_the_journal_floor() {
    let dir = tempfile::tempdir().unwrap();
    let vote_log_path = dir.path().join("vote_log.bin");
    let log = FileVoteLog::open(vote_log_path.clone()).unwrap();
    log.record_vote_floor(15).unwrap();
    drop(log);
    let (engine, _rx) = start(&vote_log_path, Some(4));
    assert_eq!(engine.vote_floor(), 15);
    assert_eq!(load_vote_log(&vote_log_path).unwrap().vote_floor, 15);
}
