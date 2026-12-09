//! E7a through the real vote log: a node that broadcast Timeout(v), crashed
//! and restarted still refuses to vote in v, because the timeout view is
//! journalled in `vote_log.bin` before the Timeout leaves the node.

use super::*;
use crate::persistence::{FileVoteLog, VoteLogRecord, load_vote_log};
use n42_consensus::ConsensusEvent;
use n42_primitives::consensus::{PrepareQC, Proposal};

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

fn prepare_qc(view: u64, block_hash: B256) -> PrepareQC {
    let message = n42_consensus::protocol::quorum::signing_message(view, &block_hash);
    let signatures: Vec<_> = [1u8, 2, 3]
        .iter()
        .map(|i| test_key(*i).sign(&message))
        .collect();
    let refs: Vec<_> = signatures.iter().collect();
    let mut signers = QuorumCertificate::genesis().signers;
    signers.resize(4, false);
    for i in 1..4 {
        signers.set(i, true);
    }
    PrepareQC {
        view,
        block_hash,
        qc: QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs)
                .expect("aggregate"),
            signers,
        },
    }
}

fn is_vote(output: &EngineOutput) -> bool {
    matches!(
        output,
        EngineOutput::SendToValidator(
            _,
            ConsensusMessage::Vote(_) | ConsensusMessage::CommitVote(_)
        )
    )
}

#[test]
fn e7a_restart_after_timeout_still_refuses_to_vote_in_that_view() {
    let dir = tempfile::tempdir().unwrap();
    let vote_log_path = dir.path().join("vote_log.bin");
    let block_hash = B256::repeat_byte(0xE7);

    // ---- Live: Timeout(1) is journalled and broadcast, then the crash ----
    {
        let (mut engine, mut output_rx) = make_test_engine_with_validator_count(4, 0);
        engine.set_vote_log(Arc::new(FileVoteLog::open(vote_log_path.clone()).unwrap()));
        engine.on_timeout().unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| output_rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) if t.view == 1
        )));
    }

    // ---- Restart: restore as bin/n42-node does ----
    let record = load_vote_log(&vote_log_path).unwrap();
    assert_eq!(
        record,
        VoteLogRecord {
            last_voted_view: 0,
            last_commit_voted_view: 0,
            last_timeout_view: 1,
            vote_floor: 0,
        }
    );
    let (output_tx, mut output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        0,
        test_key(0),
        EpochManager::new(validator_set(4)),
        60_000,
        120_000,
        output_tx,
        1,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        Arc::new(FileVoteLog::open(vote_log_path.clone()).unwrap()),
    );
    engine.set_timeout_floor(record.last_timeout_view);

    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal(1, block_hash, 1),
        )))
        .unwrap();
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
            prepare_qc(1, block_hash),
        )))
        .unwrap();
    let outputs: Vec<_> = std::iter::from_fn(|| output_rx.try_recv().ok()).collect();
    assert!(
        !outputs.iter().any(is_vote),
        "no Round-1 vote and no CommitVote in a view timed out before the restart"
    );
    assert_eq!(
        load_vote_log(&vote_log_path).unwrap(),
        record,
        "nothing new was signed"
    );

    // Control: without the restored floor the same restart votes, so the
    // refusal above comes from the journalled timeout.
    let (output_tx, mut output_rx) = mpsc::channel(64);
    let mut unguarded = ConsensusEngine::with_recovered_state(
        0,
        test_key(0),
        EpochManager::new(validator_set(4)),
        60_000,
        120_000,
        output_tx,
        1,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        0,
    );
    unguarded
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal(1, block_hash, 1),
        )))
        .unwrap();
    unguarded
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash,
            parent_hash: B256::ZERO,
        })
        .unwrap();
    let outputs: Vec<_> = std::iter::from_fn(|| output_rx.try_recv().ok()).collect();
    assert!(outputs.iter().any(is_vote));
}
