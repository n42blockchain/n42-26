//! Copies of one signed proposal that differ in the justify, through the
//! orchestrator: no layer in front of the engine drops the later copy, in
//! one batch or in two, so the genuine one still gets the Round-1 vote.

use super::*;
use n42_consensus::protocol::quorum::ConsensusSigningProfile;
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_primitives::consensus::Proposal;

const VIEW: u64 = 9;

fn identity() -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x42),
    }
}

fn qc(profile: ConsensusSigningProfile, view: u64, block_hash: B256) -> QuorumCertificate {
    let message = profile.vote_message(view, block_hash);
    let signatures: Vec<_> = (1..4u8)
        .map(|i| profile.sign(&test_key(i), &message))
        .collect();
    let refs: Vec<_> = signatures.iter().collect();
    QuorumCertificate {
        view,
        block_hash,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..4).map(|i| i != 0).collect(),
    }
}

/// Member 0 in [`VIEW`], locked on genesis, on Profile 1 or native.
fn member(p1: bool) -> (ConsensusService, ConsensusSigningProfile) {
    let validators: Vec<_> = (0..4u8)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: test_key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    let (output_tx, output_rx) = mpsc::channel(256);
    let mut engine = ConsensusEngine::with_recovered_state(
        0,
        test_key(0),
        EpochManager::new(ValidatorSet::new(&validators, 1)),
        60_000,
        120_000,
        output_tx,
        VIEW,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        0,
    );
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_tx, net_rx) = mpsc::channel(64);
    let profile = if p1 {
        engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
        ConsensusSigningProfile::H2V4(identity())
    } else {
        ConsensusSigningProfile::Native
    };
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_rx, output_rx);
    if p1 {
        orch = orch.with_h2_v4_participant(identity());
    }
    (orch, profile)
}

#[tokio::test]
async fn a_stale_copy_first_does_not_cost_the_genuine_one_its_vote() {
    for p1 in [true, false] {
        for one_batch in [true, false] {
            let (mut orch, profile) = member(p1);
            let leader = orch.engine.leader_index_of_view(VIEW);
            assert_ne!(leader, 0, "this node follows");
            let (block, parent) = (B256::repeat_byte(0x99), B256::repeat_byte(0x88));
            let message = profile.proposal_message(VIEW, block, &None);
            let copy = |justify_qc| {
                let message = ConsensusMessage::Proposal(Proposal {
                    view: VIEW,
                    block_hash: block,
                    justify_qc,
                    proposer: leader,
                    signature: profile.sign(&test_key(leader as u8), &message),
                    prepare_qc: None,
                    tx_root_hash: None,
                    validator_changes: None,
                });
                let source = PeerId::random();
                if p1 {
                    NetworkEvent::H2V4Message {
                        source,
                        envelope: Box::new(
                            n42_network::consensus_to_h2_v4(identity(), &message).unwrap(),
                        ),
                    }
                } else {
                    NetworkEvent::ConsensusMessage {
                        source,
                        message: Box::new(message),
                    }
                }
            };
            let stale = copy(qc(profile, 7, B256::repeat_byte(0x77)));
            let genuine = copy(qc(profile, 8, parent));
            if one_batch {
                orch.handle_consensus_event_batch(vec![stale, genuine])
                    .await;
            } else {
                orch.handle_consensus_event_batch(vec![stale]).await;
                orch.handle_consensus_event_batch(vec![genuine]).await;
            }
            assert_eq!(orch.engine.locked_qc().view, 8, "both copies processed");
            orch.engine
                .process_event(n42_consensus::ConsensusEvent::BlockImportedWithParent {
                    block_hash: block,
                    parent_hash: parent,
                })
                .unwrap();
            let votes: Vec<_> = std::iter::from_fn(|| orch.output_rx.try_recv().ok())
                .filter_map(|output| match output {
                    EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote)) => {
                        Some((vote.view, vote.block_hash))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(votes, vec![(VIEW, block)], "p1={p1} one_batch={one_batch}");
        }
    }
}
