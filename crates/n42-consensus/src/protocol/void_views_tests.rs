//! The void views ([`crate::void_views`]) at the engine: every message and certificate with
//! real signatures at the borders of the range. One range is in force in this process, and
//! no other test uses its views.

use super::quorum::{
    VoteCollector, commit_signing_message, newview_signing_message, proposal_signing_message,
    signing_message, timeout_signing_message, verify_commit_qc, verify_qc, verify_tc,
};
use super::state_machine::{ConsensusEngine, ConsensusEvent};
use crate::error::{ConsensusError, ConsensusResult};
use crate::validator::{EpochManager, ValidatorSet};
use crate::void_views::{self, TEST_RANGE};
use alloy_primitives::{Address, B256};
use n42_chainspec::ValidatorInfo;
use n42_primitives::BlsSecretKey;
use n42_primitives::bls::AggregateSignature;
use n42_primitives::consensus::{
    CommitVote, ConsensusMessage, Decide, NewView, PrepareQC, Proposal, QuorumCertificate,
    TimeoutCertificate, TimeoutMessage, Vote,
};
use tokio::sync::mpsc;

const L: u64 = TEST_RANGE.after;
const F: u64 = TEST_RANGE.through;
const BLOCK: B256 = B256::repeat_byte(0x65);

fn set() -> (Vec<BlsSecretKey>, ValidatorSet) {
    let keys: Vec<_> = (0..4u8)
        .map(|i| BlsSecretKey::key_gen(&[0x65 + i; 32]).unwrap())
        .collect();
    let infos: Vec<_> = (0u8..)
        .zip(&keys)
        .map(|(i, key)| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: key.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    void_views::set(TEST_RANGE).unwrap();
    (keys, ValidatorSet::new(&infos, 1))
}

/// Three signatures by hand: a collector makes no certificate of a void view.
fn quorum(
    keys: &[BlsSecretKey],
    message: &[u8],
) -> (
    n42_primitives::BlsSignature,
    bitvec::vec::BitVec<u8, bitvec::order::Msb0>,
) {
    let signatures: Vec<_> = keys[..3].iter().map(|key| key.sign(message)).collect();
    let mut signers = bitvec::vec::BitVec::repeat(false, keys.len());
    signers[..3].fill(true);
    let aggregate = AggregateSignature::aggregate(&signatures.iter().collect::<Vec<_>>()).unwrap();
    (aggregate, signers)
}

fn qc(keys: &[BlsSecretKey], view: u64, message: &[u8]) -> QuorumCertificate {
    let (aggregate_signature, signers) = quorum(keys, message);
    QuorumCertificate {
        view,
        block_hash: BLOCK,
        aggregate_signature,
        signers,
    }
}

fn vote_qc(keys: &[BlsSecretKey], view: u64) -> QuorumCertificate {
    qc(keys, view, &signing_message(view, &BLOCK))
}

fn commit_qc(keys: &[BlsSecretKey], view: u64) -> QuorumCertificate {
    qc(
        keys,
        view,
        &commit_signing_message(view, &BLOCK, &B256::ZERO),
    )
}

fn tc(keys: &[BlsSecretKey], view: u64, high_qc: QuorumCertificate) -> TimeoutCertificate {
    let (aggregate_signature, signers) = quorum(keys, &timeout_signing_message(view));
    TimeoutCertificate {
        view,
        aggregate_signature,
        signers,
        high_qc,
    }
}

fn is_void<T>(result: &ConsensusResult<T>) -> bool {
    matches!(result, Err(ConsensusError::VoidView { .. }))
}

#[test]
fn no_certificate_of_a_void_view_is_verified_or_made() {
    let (keys, set) = set();
    for (view, void) in [(L, false), (L + 1, true), (F, true), (F + 1, false)] {
        let (vote, commit) = (vote_qc(&keys, view), commit_qc(&keys, view));
        let result = verify_qc(&vote, &set);
        assert_eq!(is_void(&result), void, "vote QC of {view}");
        assert_eq!(result.is_ok(), !void);
        let result = verify_commit_qc(&commit, &set, &B256::ZERO);
        assert_eq!(is_void(&result), void, "CommitQC of {view}");
        assert_eq!(result.is_ok(), !void);

        let mut votes = VoteCollector::new(view, BLOCK, set.len());
        for (at, key) in (0..).zip(&keys[..3]) {
            votes
                .add_vote(at, key.sign(&signing_message(view, &BLOCK)))
                .unwrap();
        }
        let made = votes.build_qc(&set);
        assert_eq!(
            (is_void(&made), made.is_ok()),
            (void, !void),
            "own QC of {view}"
        );
    }
    // The view of a TC may be void, that of its high QC may not.
    for view in [L + 1, F, F + 1] {
        assert!(
            verify_tc(&tc(&keys, view, vote_qc(&keys, L)), &set).is_ok(),
            "TC of {view}"
        );
        assert!(is_void(&verify_qc(
            &tc(&keys, view, vote_qc(&keys, L + 1)).high_qc,
            &set
        )));
    }
}

fn engine(keys: &[BlsSecretKey], set: &ValidatorSet, view: u64) -> ConsensusEngine {
    let (output, outputs) = mpsc::channel(1024);
    std::mem::forget(outputs);
    ConsensusEngine::with_recovered_state(
        3,
        keys[3].clone(),
        EpochManager::new(set.clone()),
        60_000,
        120_000,
        output,
        view,
        vote_qc(keys, L),
        commit_qc(keys, L),
        0,
        0,
    )
}

/// Every kind of message, each certificate in it once at `cert`; the message's own view is
/// `view`. A new kind of message does not compile here before it has its line.
fn roads(keys: &[BlsSecretKey], view: u64, cert: u64) -> Vec<(&'static str, ConsensusMessage)> {
    let leader = (view % 4) as usize;
    let signature = |message: &[u8]| keys[leader].sign(message);
    let proposal = |justify_qc, prepare_qc| {
        ConsensusMessage::Proposal(Proposal {
            view,
            block_hash: BLOCK,
            justify_qc,
            proposer: leader as u32,
            signature: signature(&proposal_signing_message(view, &BLOCK, &None)),
            prepare_qc,
            tx_root_hash: None,
            validator_changes: None,
        })
    };
    let list = vec![
        ("proposal, justify QC", proposal(vote_qc(keys, cert), None)),
        (
            "proposal, prepare QC",
            proposal(vote_qc(keys, L), Some(vote_qc(keys, cert))),
        ),
        (
            "prepare QC",
            ConsensusMessage::PrepareQC(PrepareQC {
                view: cert,
                block_hash: BLOCK,
                qc: vote_qc(keys, cert),
            }),
        ),
        (
            "decide",
            ConsensusMessage::Decide(Decide {
                view: cert,
                block_hash: BLOCK,
                commit_qc: commit_qc(keys, cert),
                validator_changes_hash: B256::ZERO,
            }),
        ),
        (
            "timeout",
            ConsensusMessage::Timeout(TimeoutMessage {
                view,
                high_qc: vote_qc(keys, cert),
                sender: 1,
                signature: keys[1].sign(&timeout_signing_message(view)),
            }),
        ),
        (
            "new view",
            ConsensusMessage::NewView(NewView {
                view,
                timeout_cert: tc(keys, view - 1, vote_qc(keys, cert)),
                leader: leader as u32,
                signature: signature(&newview_signing_message(view)),
            }),
        ),
        (
            "vote",
            ConsensusMessage::Vote(Vote {
                view: cert,
                block_hash: BLOCK,
                voter: 1,
                signature: keys[1].sign(&signing_message(cert, &BLOCK)),
            }),
        ),
        (
            "commit vote",
            ConsensusMessage::CommitVote(CommitVote {
                view: cert,
                block_hash: BLOCK,
                voter: 1,
                signature: keys[1].sign(&commit_signing_message(cert, &BLOCK, &B256::ZERO)),
            }),
        ),
    ];
    for (_, message) in &list {
        match message {
            ConsensusMessage::Proposal(_)
            | ConsensusMessage::Vote(_)
            | ConsensusMessage::CommitVote(_)
            | ConsensusMessage::PrepareQC(_)
            | ConsensusMessage::Timeout(_)
            | ConsensusMessage::NewView(_)
            | ConsensusMessage::Decide(_) => {}
        }
    }
    list
}

#[test]
fn every_message_with_a_void_certificate_is_refused_as_a_whole() {
    let (keys, set) = set();
    let view = F + 8;
    for (cert, void) in [(L, false), (L + 1, true), (F, true), (F + 1, false)] {
        for (road, message) in roads(&keys, view, cert) {
            let mut engine = engine(&keys, &set, view - 1);
            let before = (
                engine.current_view(),
                engine.locked_qc().view,
                engine.last_committed_qc().view,
            );
            let result = engine.process_event(ConsensusEvent::Message(message));
            assert_eq!(is_void(&result), void, "{road}, certificate of {cert}");
            if void {
                let after = (
                    engine.current_view(),
                    engine.locked_qc().view,
                    engine.last_committed_qc().view,
                );
                assert_eq!(after, before, "{road}: nothing is taken from it");
            }
        }
    }
}

/// Timeouts, NewViews and TCs of the void views themselves go on: that is how the members
/// leave them.
#[test]
fn the_void_views_are_left_by_timeouts() {
    let (keys, set) = set();
    for view in [L + 2, F] {
        let mut engine = engine(&keys, &set, view - 1);
        for (road, message) in roads(&keys, view, L) {
            if matches!(road, "timeout" | "new view") {
                assert!(
                    void_views::in_message(&message).is_none(),
                    "{road} of {view}"
                );
            }
            if road == "new view" {
                engine
                    .process_event(ConsensusEvent::Message(message))
                    .unwrap();
                assert_eq!(engine.current_view(), view, "the NewView leads on");
            }
        }
        // A proposal in such a view is refused, whatever it carries.
        let (_, proposal) = roads(&keys, view, L).remove(0);
        assert!(is_void(
            &engine.process_event(ConsensusEvent::Message(proposal))
        ));
    }
}

/// A block that was refused by its header is refused by name, too.
#[test]
fn a_proposal_of_a_refused_block_is_refused() {
    let (keys, _) = set();
    let refused = B256::repeat_byte(0x66);
    void_views::note_void_block(refused);
    let (_, mut message) = roads(&keys, F + 8, L).remove(0);
    assert_eq!(void_views::in_message(&message), None);
    let ConsensusMessage::Proposal(proposal) = &mut message else {
        unreachable!()
    };
    proposal.block_hash = refused;
    assert_eq!(void_views::in_message(&message), Some(F + 8));
}

/// The leader of a view above the range does not propose its build of a void view.
#[test]
fn a_leader_proposes_no_block_with_a_void_header_view() {
    let (keys, set) = set();
    for (header_view, void) in [(F, true), (F + 1, false)] {
        let view = F + 7; // led by member 3
        assert_eq!(view % 4, 3);
        let mut engine = engine(&keys, &set, view);
        let header = header(header_view);
        crate::remember_gov5_native_header(&header.encode());
        let result = engine.process_event(ConsensusEvent::BlockReady(header.hash(), None));
        assert_eq!(is_void(&result), void, "header view {header_view}");
    }
}

fn header(view: u64) -> n42_chainspec::profile1::Profile1Header {
    n42_chainspec::profile1::Profile1Header {
        header: alloy_consensus::Header {
            number: 65,
            base_fee_per_gas: Some(0),
            withdrawals_root: Some(B256::ZERO),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            requests_hash: Some(B256::ZERO),
            block_access_list_hash: Some(B256::ZERO),
            slot_number: Some(65),
            extra_data: [b"N42H".as_slice(), &view.to_le_bytes(), &[0; 96]]
                .concat()
                .into(),
            ..Default::default()
        },
        mobile_registry_root: B256::ZERO,
    }
}
