//! The native profile's Round-1 vote through the orchestrator (n42-52
//! ruling 2026-12-09): the eager import's completion reports the block with
//! its parent, and only a parent equal to the justify block releases the
//! vote. Cached block data alone gives no vote.

use super::*;
use n42_consensus::ConsensusEvent;
use n42_primitives::consensus::{ConsensusMessage, Proposal};

/// A view-2 proposal for `block` justified by QC(1) on `justify`, signed by
/// `proposer`.
fn proposal(block: B256, justify: B256, proposer: u8) -> Proposal {
    let message = n42_consensus::protocol::quorum::proposal_signing_message(2, &block, &None);
    let signing = n42_consensus::protocol::quorum::signing_message(1, &justify);
    let signatures: Vec<_> = [1u8, 2, 3]
        .iter()
        .map(|i| test_key(*i).sign(&signing))
        .collect();
    let refs: Vec<_> = signatures.iter().collect();
    let mut signers = QuorumCertificate::genesis().signers;
    signers.resize(4, false);
    for i in 1..4 {
        signers.set(i, true);
    }
    Proposal {
        view: 2,
        block_hash: block,
        justify_qc: QuorumCertificate {
            view: 1,
            block_hash: justify,
            aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs)
                .expect("aggregate"),
            signers,
        },
        proposer: u32::from(proposer),
        signature: test_key(proposer).sign(&message),
        prepare_qc: None,
        tx_root_hash: None,
        validator_changes: None,
    }
}

/// Delivers the view-2 proposal to a native follower (index 0) and returns
/// the service with the outputs drained.
pub(super) fn follower_with_proposal(block: B256, justify: B256) -> ConsensusService {
    let (engine, output_rx) = make_test_engine_with_validator_count(4, 0);
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    assert!(orch.h2_v4_identity.is_none(), "native profile");
    let accepted = (1..4u8).any(|proposer| {
        orch.engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal(block, justify, proposer),
            )))
            .is_ok()
            && orch.engine.current_view() == 2
    });
    assert!(accepted, "the view-2 leader's proposal is accepted");
    while orch.output_rx.try_recv().is_ok() {}
    orch
}

pub(super) fn votes(orch: &mut ConsensusService) -> usize {
    std::iter::from_fn(|| orch.output_rx.try_recv().ok())
        .filter(|output| {
            matches!(
                output,
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
            )
        })
        .count()
}

#[tokio::test]
async fn native_vote_waits_for_the_eager_import_and_its_parent() {
    let (block, justify) = (B256::repeat_byte(0xB1), B256::repeat_byte(0xA1));
    let mut orch = follower_with_proposal(block, justify);
    assert_eq!(votes(&mut orch), 0, "no vote on the proposal alone");
    orch.handle_eager_import_done(block, 1, justify, 2, false, None)
        .await;
    assert_eq!(
        votes(&mut orch),
        1,
        "the import with the justify parent votes"
    );
}

#[tokio::test]
async fn native_eager_import_with_another_parent_gives_no_vote() {
    let (block, justify) = (B256::repeat_byte(0xB2), B256::repeat_byte(0xA1));
    let mut orch = follower_with_proposal(block, justify);
    orch.handle_eager_import_done(block, 1, B256::repeat_byte(0x77), 2, false, None)
        .await;
    assert_eq!(votes(&mut orch), 0);
}

/// LOW-2 must not stop a normal start: on a fresh genesis the view-1
/// proposal carries the genesis QC (no block), and the eager import of the
/// first block, reporting the genesis block as parent, releases the vote.
#[tokio::test]
async fn native_fresh_genesis_first_block_is_voted_on_its_eager_import() {
    let (engine, output_rx) = make_test_engine_with_validator_count(4, 0);
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    let (block, genesis) = (B256::repeat_byte(0xB3), B256::repeat_byte(0x10));
    let message = n42_consensus::protocol::quorum::proposal_signing_message(1, &block, &None);
    let accepted = (1..4u8).any(|proposer| {
        orch.engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                Proposal {
                    view: 1,
                    block_hash: block,
                    justify_qc: QuorumCertificate::genesis(),
                    proposer: u32::from(proposer),
                    signature: test_key(proposer).sign(&message),
                    prepare_qc: None,
                    tx_root_hash: None,
                    validator_changes: None,
                },
            )))
            .is_ok()
    });
    assert!(accepted, "the view-1 leader's proposal is accepted");
    assert_eq!(votes(&mut orch), 0, "no vote before the import");
    orch.handle_eager_import_done(block, 1, genesis, 1, false, None)
        .await;
    assert_eq!(votes(&mut orch), 1, "the first block is voted");
}
