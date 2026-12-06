//! Read-only verification of chain-bound gov5 H2-v4 consensus traffic.

use alloy_primitives::B256;
use n42_consensus::protocol::quorum::{ConsensusSigningProfile, commit_changes_hash_admissible};
use n42_consensus::{LeaderSchedule, ValidatorSet, certifiable_view};
use n42_network::h2_v4::{
    H2V4Envelope, commit_signing_message, new_view_signing_message, proposal_signing_message,
    timeout_signing_message, vote_signing_message,
};
use n42_network::h2_wire::{
    H2Decide, H2Message, H2MessageKind, H2QuorumCertificate, H2TimeoutCertificate,
};
use n42_primitives::BlsSignature;
use n42_primitives::bls::AggregateSignature;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct H2V4FinalityProof {
    pub view: u64,
    pub block_hash: alloy_primitives::B256,
    pub changes_hash: alloy_primitives::B256,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum H2V4FinalityError {
    #[error("H2-v4 message is not a Decide")]
    NotDecide,
    #[error("H2-v4 Decide does not match its CommitQC")]
    DecideQcMismatch,
    #[error("H2-v4 signer bitmap is not canonical for validator set size {expected}")]
    InvalidBitmap { expected: usize },
    #[error("H2-v4 CommitQC has {actual} signers; quorum requires {required}")]
    InsufficientQuorum { actual: usize, required: usize },
    #[error("H2-v4 CommitQC signature is invalid")]
    InvalidSignature,
    #[error("H2-v4 CommitQC is for view 2^64-1, which no certificate may name (AM34)")]
    LastView,
    #[error("H2-v4 Decide carries a non-zero changes_hash; the Commit domain is signed over zero")]
    NonZeroChangesHash,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct H2V4ShadowProof {
    pub kind: H2MessageKind,
    pub view: u64,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum H2V4ShadowError {
    #[error("H2-v4 {component} fields are inconsistent")]
    FieldMismatch { component: &'static str },
    #[error("H2-v4 {kind} sender {index} is not in validator set of size {set_size}")]
    InvalidSender {
        kind: &'static str,
        index: u32,
        set_size: u32,
    },
    #[error("H2-v4 {kind} sender {actual} is not the expected leader {expected}")]
    WrongLeader {
        kind: &'static str,
        actual: u32,
        expected: u32,
    },
    #[error("H2-v4 {component} signer bitmap is not canonical for validator set size {expected}")]
    InvalidBitmap {
        component: &'static str,
        expected: usize,
    },
    #[error("H2-v4 {component} has {actual} signers; quorum requires {required}")]
    InsufficientQuorum {
        component: &'static str,
        actual: usize,
        required: usize,
    },
    #[error("H2-v4 {component} signature is invalid")]
    InvalidSignature { component: &'static str },
    #[error("H2-v4 {component} is not the canonical genesis QC")]
    InvalidGenesisQc { component: &'static str },
    #[error("H2-v4 {component} is for view 2^64-1, which no certificate may name (AM34)")]
    LastView { component: &'static str },
    #[error(
        "H2-v4 {component} carries a non-zero changes_hash; the Commit domain is signed over zero"
    )]
    NonZeroChangesHash { component: &'static str },
}

/// Ruling A through the one rule of every Commit-domain path
/// ([`commit_changes_hash_admissible`]): on H2-v4 a non-zero changes_hash
/// carried with a Commit-domain signature or certificate is refused before
/// any pairing.
fn zero_changes_hash(identity: n42_network::h2_v4::H2V4ChainIdentity, changes_hash: B256) -> bool {
    commit_changes_hash_admissible(ConsensusSigningProfile::H2V4(identity), &changes_hash)
}

/// Verifies an H2-v4 Decide as a finality proof. This function is deliberately
/// side-effect free: observers may use the result as a sync target, but it
/// never enters the voting state machine. A non-zero envelope changes_hash
/// is refused first (ruling A: the Commit domain is signed over zero).
pub fn verify_h2_v4_decide(
    envelope: &H2V4Envelope,
    validator_set: &ValidatorSet,
) -> Result<H2V4FinalityProof, H2V4FinalityError> {
    let H2Message::Decide(decide) = &envelope.message else {
        return Err(H2V4FinalityError::NotDecide);
    };
    verify_decide_fields(decide)?;
    if !certifiable_view(decide.commit_qc.view) {
        return Err(H2V4FinalityError::LastView);
    }
    if !zero_changes_hash(envelope.identity, envelope.changes_hash) {
        return Err(H2V4FinalityError::NonZeroChangesHash);
    }

    let signer_indices = signer_indices(&decide.commit_qc, validator_set.len() as usize)?;
    let required = validator_set.quorum_size();
    if signer_indices.len() < required {
        return Err(H2V4FinalityError::InsufficientQuorum {
            actual: signer_indices.len(),
            required,
        });
    }
    let public_keys = validator_set
        .public_keys_for_signers(&signer_indices)
        .map_err(|_| H2V4FinalityError::InvalidBitmap {
            expected: validator_set.len() as usize,
        })?;
    let signature_bytes: [u8; 96] = decide
        .commit_qc
        .aggregate_signature
        .as_slice()
        .try_into()
        .map_err(|_| H2V4FinalityError::InvalidSignature)?;
    let signature = BlsSignature::from_bytes(&signature_bytes)
        .map_err(|_| H2V4FinalityError::InvalidSignature)?;
    let message = commit_signing_message(
        envelope.identity,
        decide.view,
        decide.block_hash,
        envelope.changes_hash,
    );
    AggregateSignature::verify_h2_v4_aggregate(&message, &signature, &public_keys)
        .map_err(|_| H2V4FinalityError::InvalidSignature)?;

    Ok(H2V4FinalityProof {
        view: decide.view,
        block_hash: decide.block_hash,
        changes_hash: envelope.changes_hash,
    })
}

/// Verdict of [`verify_h2_v4_sync_anchor`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum H2V4AnchorVerdict {
    /// A commit-domain QC with a quorum of the given set: a sync anchor.
    Verified,
    /// A valid quorum, but in the vote/prepare domain: not an anchor.
    PrepareDomain,
    /// Wrong bitmap shape, too few signers, or a signature that verifies in
    /// no domain. A provable fault of whoever served it.
    Invalid,
}

/// Strict sync-anchor check of the N42 sync standard section 3.3: `qc` is an
/// anchor only when it carries at least `2f+1` signers of `validator_set`
/// (the set of the QC's own epoch, resolved by the caller with no fallback)
/// and its aggregate verifies over the H2-v4 COMMIT message with a zero
/// changes hash. A QC signed over a non-zero changes hash cannot be checked
/// here and reports `Invalid`, which the caller treats as fail-closed.
pub fn verify_h2_v4_sync_anchor(
    qc: &H2QuorumCertificate,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    validator_set: &ValidatorSet,
) -> H2V4AnchorVerdict {
    // AM34: no certificate names view 2^64-1.
    if qc.view == 0 || !certifiable_view(qc.view) || qc.block_hash == B256::ZERO {
        return H2V4AnchorVerdict::Invalid;
    }
    let n = validator_set.len() as usize;
    let Some(signers) = canonical_signer_indices(qc, n) else {
        return H2V4AnchorVerdict::Invalid;
    };
    let required = validator_set
        .quorum_size()
        .max(2 * (n.saturating_sub(1) / 3) + 1);
    if signers.len() < required {
        return H2V4AnchorVerdict::Invalid;
    }
    let Ok(public_keys) = validator_set.public_keys_for_signers(&signers) else {
        return H2V4AnchorVerdict::Invalid;
    };
    let Ok(signature_bytes) = <[u8; 96]>::try_from(qc.aggregate_signature.as_slice()) else {
        return H2V4AnchorVerdict::Invalid;
    };
    let Ok(signature) = BlsSignature::from_bytes(&signature_bytes) else {
        return H2V4AnchorVerdict::Invalid;
    };
    let commit = commit_signing_message(identity, qc.view, qc.block_hash, B256::ZERO);
    if AggregateSignature::verify_h2_v4_aggregate(&commit, &signature, &public_keys).is_ok() {
        return H2V4AnchorVerdict::Verified;
    }
    let vote = vote_signing_message(identity, qc.view, qc.block_hash);
    if AggregateSignature::verify_h2_v4_aggregate(&vote, &signature, &public_keys).is_ok() {
        return H2V4AnchorVerdict::PrepareDomain;
    }
    H2V4AnchorVerdict::Invalid
}

fn verify_decide_fields(decide: &H2Decide) -> Result<(), H2V4FinalityError> {
    if decide.view != decide.commit_qc.view || decide.block_hash != decide.commit_qc.block_hash {
        return Err(H2V4FinalityError::DecideQcMismatch);
    }
    Ok(())
}

/// Cryptographically validates one H2-v4 message without mutating consensus
/// state. This is the admission gate for mixed-client shadow traffic: sender
/// signatures, quorum certificates, timeout certificates, leader selection,
/// and wrapper identities are checked under the Gov5 H2-v4 POP domain.
///
/// Leaders and the view a NewView's TC leads to follow `schedule`, the
/// process's [`n42_consensus::leader_schedule`] in a node; `epoch_length` is
/// the chain's epoch length in views (0 = a single epoch), which bounds a
/// rotate-on-timeout jump.
pub fn verify_h2_v4_shadow_message(
    envelope: &H2V4Envelope,
    validator_set: &ValidatorSet,
    schedule: LeaderSchedule,
    epoch_length: u64,
) -> Result<H2V4ShadowProof, H2V4ShadowError> {
    let identity = envelope.identity;
    let changes_hash = envelope.changes_hash;
    let (kind, view) = match &envelope.message {
        H2Message::Proposal(proposal) => {
            verify_leader("Proposal", proposal.view, proposal.proposer, validator_set, schedule.tenure)?;
            verify_single_signature(
                "Proposal",
                proposal.proposer,
                &proposal.signature,
                &proposal_signing_message(
                    identity,
                    proposal.view,
                    proposal.block_hash,
                    changes_hash,
                ),
                validator_set,
            )?;
            verify_embedded_qc(
                "Proposal JustifyQC",
                &proposal.justify_qc,
                identity,
                changes_hash,
                validator_set,
                true,
            )?;
            if let Some(prepare_qc) = &proposal.prepare_qc {
                verify_qc(
                    "Proposal PrepareQC",
                    prepare_qc,
                    &[
                        vote_signing_message(identity, prepare_qc.view, prepare_qc.block_hash)
                            .as_slice(),
                    ],
                    validator_set,
                )?;
            }
            (H2MessageKind::Proposal, proposal.view)
        }
        H2Message::Vote(vote) => {
            verify_single_signature(
                "Vote",
                vote.voter,
                &vote.signature,
                &vote_signing_message(identity, vote.view, vote.block_hash),
                validator_set,
            )?;
            if let Some(high_tc) = &vote.high_tc {
                verify_tc(
                    "Vote HighTC",
                    high_tc,
                    identity,
                    changes_hash,
                    validator_set,
                )?;
            }
            (H2MessageKind::Vote, vote.view)
        }
        H2Message::CommitVote(vote) => {
            if !zero_changes_hash(identity, changes_hash) {
                return Err(H2V4ShadowError::NonZeroChangesHash {
                    component: "CommitVote",
                });
            }
            verify_single_signature(
                "CommitVote",
                vote.voter,
                &vote.signature,
                &commit_signing_message(identity, vote.view, vote.block_hash, changes_hash),
                validator_set,
            )?;
            if let Some(high_tc) = &vote.high_tc {
                verify_tc(
                    "CommitVote HighTC",
                    high_tc,
                    identity,
                    changes_hash,
                    validator_set,
                )?;
            }
            (H2MessageKind::CommitVote, vote.view)
        }
        H2Message::PrepareQc(prepare) => {
            if prepare.view != prepare.qc.view || prepare.block_hash != prepare.qc.block_hash {
                return Err(H2V4ShadowError::FieldMismatch {
                    component: "PrepareQC",
                });
            }
            let message = vote_signing_message(identity, prepare.view, prepare.block_hash);
            verify_qc(
                "PrepareQC",
                &prepare.qc,
                &[message.as_slice()],
                validator_set,
            )?;
            (H2MessageKind::PrepareQc, prepare.view)
        }
        H2Message::Timeout(timeout) => {
            verify_single_signature(
                "Timeout",
                timeout.sender,
                &timeout.signature,
                &timeout_signing_message(identity, timeout.view),
                validator_set,
            )?;
            verify_embedded_qc(
                "Timeout HighQC",
                &timeout.high_qc,
                identity,
                changes_hash,
                validator_set,
                true,
            )?;
            if let Some(high_tc) = &timeout.high_tc {
                verify_tc(
                    "Timeout HighTC",
                    high_tc,
                    identity,
                    changes_hash,
                    validator_set,
                )?;
            }
            (H2MessageKind::Timeout, timeout.view)
        }
        H2Message::NewView(new_view) => {
            verify_leader("NewView", new_view.view, new_view.leader, validator_set, schedule.tenure)?;
            // AM34: the view after a TC for 2^64-1 is undefined.
            if !certifiable_view(new_view.timeout_certificate.view) {
                return Err(H2V4ShadowError::LastView {
                    component: "NewView TimeoutCertificate",
                });
            }
            // The view a TC leads to: TC view + 1, or the next tenure window
            // under rotate-on-timeout (sync standard 10.2).
            if new_view.view == 0
                || schedule.view_after_tc(new_view.timeout_certificate.view, epoch_length)
                    != new_view.view
            {
                return Err(H2V4ShadowError::FieldMismatch {
                    component: "NewView TimeoutCertificate",
                });
            }
            verify_single_signature(
                "NewView",
                new_view.leader,
                &new_view.signature,
                &new_view_signing_message(identity, new_view.view),
                validator_set,
            )?;
            verify_tc(
                "NewView TimeoutCertificate",
                &new_view.timeout_certificate,
                identity,
                changes_hash,
                validator_set,
            )?;
            (H2MessageKind::NewView, new_view.view)
        }
        H2Message::Decide(decide) => {
            if decide.view != decide.commit_qc.view
                || decide.block_hash != decide.commit_qc.block_hash
            {
                return Err(H2V4ShadowError::FieldMismatch {
                    component: "Decide CommitQC",
                });
            }
            if !zero_changes_hash(identity, changes_hash) {
                return Err(H2V4ShadowError::NonZeroChangesHash {
                    component: "Decide CommitQC",
                });
            }
            let message =
                commit_signing_message(identity, decide.view, decide.block_hash, changes_hash);
            verify_qc(
                "Decide CommitQC",
                &decide.commit_qc,
                &[message.as_slice()],
                validator_set,
            )?;
            (H2MessageKind::Decide, decide.view)
        }
    };
    Ok(H2V4ShadowProof { kind, view })
}

fn verify_leader(
    kind: &'static str,
    view: u64,
    actual: u32,
    validator_set: &ValidatorSet,
    tenure: u64,
) -> Result<(), H2V4ShadowError> {
    let set_size = validator_set.len();
    if set_size == 0 {
        return Err(H2V4ShadowError::InvalidSender {
            kind,
            index: actual,
            set_size,
        });
    }
    let expected = n42_consensus::leader_index(view, u64::from(set_size), tenure);
    if actual != expected {
        return Err(H2V4ShadowError::WrongLeader {
            kind,
            actual,
            expected,
        });
    }
    Ok(())
}

fn verify_single_signature(
    component: &'static str,
    index: u32,
    signature: &BlsSignature,
    message: &[u8],
    validator_set: &ValidatorSet,
) -> Result<(), H2V4ShadowError> {
    let public_key =
        validator_set
            .get_public_key(index)
            .map_err(|_| H2V4ShadowError::InvalidSender {
                kind: component,
                index,
                set_size: validator_set.len(),
            })?;
    AggregateSignature::verify_h2_v4_aggregate(message, signature, &[public_key])
        .map_err(|_| H2V4ShadowError::InvalidSignature { component })
}

fn verify_embedded_qc(
    component: &'static str,
    qc: &H2QuorumCertificate,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    changes_hash: B256,
    validator_set: &ValidatorSet,
    allow_genesis: bool,
) -> Result<(), H2V4ShadowError> {
    if qc.view == 0 {
        if allow_genesis && is_canonical_genesis_qc(qc) {
            return Ok(());
        }
        return Err(H2V4ShadowError::InvalidGenesisQc { component });
    }
    // Either domain may be the embedded QC's; a non-zero changes_hash is
    // refused whatever the domain, as for a view report's TC (ruling A).
    if !zero_changes_hash(identity, changes_hash) {
        return Err(H2V4ShadowError::NonZeroChangesHash { component });
    }
    let vote = vote_signing_message(identity, qc.view, qc.block_hash);
    let commit = commit_signing_message(identity, qc.view, qc.block_hash, changes_hash);
    verify_qc(
        component,
        qc,
        &[vote.as_slice(), commit.as_slice()],
        validator_set,
    )
}

fn verify_tc(
    component: &'static str,
    tc: &H2TimeoutCertificate,
    identity: n42_network::h2_v4::H2V4ChainIdentity,
    changes_hash: B256,
    validator_set: &ValidatorSet,
) -> Result<(), H2V4ShadowError> {
    let synthetic_qc = H2QuorumCertificate {
        view: tc.view,
        block_hash: B256::ZERO,
        aggregate_signature: tc.aggregate_signature.clone(),
        signers_bitmap: tc.signers_bitmap.clone(),
    };
    let message = timeout_signing_message(identity, tc.view);
    verify_qc(
        component,
        &synthetic_qc,
        &[message.as_slice()],
        validator_set,
    )?;
    verify_embedded_qc(
        component,
        &tc.high_qc,
        identity,
        changes_hash,
        validator_set,
        true,
    )
}

fn verify_qc(
    component: &'static str,
    qc: &H2QuorumCertificate,
    messages: &[&[u8]],
    validator_set: &ValidatorSet,
) -> Result<(), H2V4ShadowError> {
    // AM34: a QC or TC (checked here as a synthetic QC) for view 2^64-1 is
    // invalid however it is signed.
    if !certifiable_view(qc.view) {
        return Err(H2V4ShadowError::LastView { component });
    }
    let signer_indices = canonical_signer_indices(qc, validator_set.len() as usize).ok_or(
        H2V4ShadowError::InvalidBitmap {
            component,
            expected: validator_set.len() as usize,
        },
    )?;
    let required = validator_set.quorum_size();
    if signer_indices.len() < required {
        return Err(H2V4ShadowError::InsufficientQuorum {
            component,
            actual: signer_indices.len(),
            required,
        });
    }
    let public_keys = validator_set
        .public_keys_for_signers(&signer_indices)
        .map_err(|_| H2V4ShadowError::InvalidBitmap {
            component,
            expected: validator_set.len() as usize,
        })?;
    let signature_bytes: [u8; 96] = qc
        .aggregate_signature
        .as_slice()
        .try_into()
        .map_err(|_| H2V4ShadowError::InvalidSignature { component })?;
    let signature = BlsSignature::from_bytes(&signature_bytes)
        .map_err(|_| H2V4ShadowError::InvalidSignature { component })?;
    if messages.iter().any(|message| {
        AggregateSignature::verify_h2_v4_aggregate(message, &signature, &public_keys).is_ok()
    }) {
        Ok(())
    } else {
        Err(H2V4ShadowError::InvalidSignature { component })
    }
}

fn is_canonical_genesis_qc(qc: &H2QuorumCertificate) -> bool {
    qc.view == 0
        && qc.block_hash == B256::ZERO
        && qc.aggregate_signature.is_empty()
        && qc.signers_bitmap == [0, 0]
}

fn signer_indices(
    qc: &H2QuorumCertificate,
    expected_count: usize,
) -> Result<Vec<u32>, H2V4FinalityError> {
    canonical_signer_indices(qc, expected_count).ok_or(H2V4FinalityError::InvalidBitmap {
        expected: expected_count,
    })
}

fn canonical_signer_indices(qc: &H2QuorumCertificate, expected_count: usize) -> Option<Vec<u32>> {
    let bitmap = &qc.signers_bitmap;
    let encoded_count = bitmap
        .get(..2)
        .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
        .map(u16::from_le_bytes)
        .map(usize::from);
    let byte_count = expected_count.div_ceil(8);
    if encoded_count != Some(expected_count) || bitmap.len() != 2 + byte_count {
        return None;
    }
    if !expected_count.is_multiple_of(8) {
        let used_mask = (1u16 << (expected_count % 8)) as u8 - 1;
        if bitmap.last().is_some_and(|last| last & !used_mask != 0) {
            return None;
        }
    }
    Some(
        (0..expected_count)
            .filter(|index| bitmap[2 + index / 8] & (1 << (index % 8)) != 0)
            .map(|index| index as u32)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, B256};
    use n42_chainspec::ValidatorInfo;
    use n42_network::h2_v4::{
        H2V4ChainIdentity, decode_envelope, new_view_signing_message, proposal_signing_message,
        timeout_signing_message, vote_signing_message,
    };
    use n42_network::h2_wire::{
        H2Decide, H2NewView, H2PrepareQc, H2Proposal, H2Timeout, H2TimeoutCertificate, H2Vote,
    };
    use n42_primitives::{BlsPublicKey, BlsSecretKey};
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Fixture {
        schema: String,
        chain_id: u64,
        genesis_hash: String,
        changes_hash: String,
        validator_public_keys: Vec<String>,
        envelope_hex: String,
    }

    fn fixture() -> (H2V4Envelope, ValidatorSet) {
        let fixture: Fixture =
            serde_json::from_str(include_str!("../testdata/h2_v4_finality_v1.json")).unwrap();
        assert_eq!(fixture.schema, "n42-h2-v4-finality-v1");
        let identity = H2V4ChainIdentity {
            chain_id: fixture.chain_id,
            genesis_hash: B256::from_slice(&hex::decode(fixture.genesis_hash).unwrap()),
        };
        let envelope =
            decode_envelope(&hex::decode(fixture.envelope_hex).unwrap(), identity).unwrap();
        assert_eq!(
            envelope.changes_hash,
            B256::from_slice(&hex::decode(fixture.changes_hash).unwrap())
        );
        let validators = fixture
            .validator_public_keys
            .iter()
            .enumerate()
            .map(|(index, encoded)| {
                let bytes: [u8; 48] = hex::decode(encoded).unwrap().try_into().unwrap();
                ValidatorInfo {
                    address: Address::with_last_byte(index as u8 + 1),
                    bls_public_key: BlsPublicKey::from_bytes(&bytes).unwrap(),
                    p2p_peer_id: None,
                }
            })
            .collect::<Vec<_>>();
        (envelope, ValidatorSet::new(&validators, 1))
    }

    fn shadow_validators() -> (Vec<BlsSecretKey>, ValidatorSet) {
        let keys = (1..=4)
            .map(|seed| BlsSecretKey::key_gen(&[seed; 32]).unwrap())
            .collect::<Vec<_>>();
        let validators = keys
            .iter()
            .enumerate()
            .map(|(index, key)| ValidatorInfo {
                address: Address::with_last_byte(index as u8 + 1),
                bls_public_key: key.public_key(),
                p2p_peer_id: None,
            })
            .collect::<Vec<_>>();
        let validator_set = ValidatorSet::new(&validators, 1);
        (keys, validator_set)
    }

    fn signer_bitmap(count: usize, signers: &[usize]) -> Vec<u8> {
        let mut bitmap = Vec::with_capacity(2 + count.div_ceil(8));
        bitmap.extend_from_slice(&(count as u16).to_le_bytes());
        bitmap.resize(2 + count.div_ceil(8), 0);
        for signer in signers {
            bitmap[2 + signer / 8] |= 1 << (signer % 8);
        }
        bitmap
    }

    fn aggregate_qc(
        keys: &[BlsSecretKey],
        identity: H2V4ChainIdentity,
        changes_hash: B256,
        view: u64,
        block_hash: B256,
        commit: bool,
    ) -> H2QuorumCertificate {
        let message = if commit {
            commit_signing_message(identity, view, block_hash, changes_hash).to_vec()
        } else {
            vote_signing_message(identity, view, block_hash).to_vec()
        };
        let signatures = keys[..3]
            .iter()
            .map(|key| key.sign_h2_v4(&message))
            .collect::<Vec<_>>();
        let refs = signatures.iter().collect::<Vec<_>>();
        H2QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: AggregateSignature::aggregate(&refs)
                .unwrap()
                .to_bytes()
                .to_vec(),
            signers_bitmap: signer_bitmap(keys.len(), &[0, 1, 2]),
        }
    }

    fn aggregate_tc(
        keys: &[BlsSecretKey],
        identity: H2V4ChainIdentity,
        view: u64,
    ) -> H2TimeoutCertificate {
        let message = timeout_signing_message(identity, view);
        let signatures = keys[..3]
            .iter()
            .map(|key| key.sign_h2_v4(&message))
            .collect::<Vec<_>>();
        let refs = signatures.iter().collect::<Vec<_>>();
        H2TimeoutCertificate {
            view,
            aggregate_signature: AggregateSignature::aggregate(&refs)
                .unwrap()
                .to_bytes()
                .to_vec(),
            signers_bitmap: signer_bitmap(keys.len(), &[0, 1, 2]),
            high_qc: H2QuorumCertificate {
                view: 0,
                block_hash: B256::ZERO,
                aggregate_signature: Vec::new(),
                signers_bitmap: vec![0, 0],
            },
        }
    }

    #[test]
    fn sync_anchor_requires_the_commit_domain_and_a_quorum_of_the_given_set() {
        let (keys, set) = shadow_validators();
        let identity = H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: B256::repeat_byte(7),
        };
        let hash = B256::repeat_byte(0x55);
        let commit = aggregate_qc(&keys, identity, B256::ZERO, 12, hash, true);
        assert_eq!(
            verify_h2_v4_sync_anchor(&commit, identity, &set),
            H2V4AnchorVerdict::Verified
        );
        let prepare = aggregate_qc(&keys, identity, B256::ZERO, 12, hash, false);
        assert_eq!(
            verify_h2_v4_sync_anchor(&prepare, identity, &set),
            H2V4AnchorVerdict::PrepareDomain
        );
        let changes = aggregate_qc(&keys, identity, B256::repeat_byte(1), 12, hash, true);
        assert_eq!(
            verify_h2_v4_sync_anchor(&changes, identity, &set),
            H2V4AnchorVerdict::Invalid,
            "a non-zero changes hash cannot be checked and fails closed"
        );
        let mut forged = commit.clone();
        forged.block_hash = B256::repeat_byte(0x56);
        assert_eq!(
            verify_h2_v4_sync_anchor(&forged, identity, &set),
            H2V4AnchorVerdict::Invalid
        );
        let mut thin = commit.clone();
        thin.signers_bitmap = signer_bitmap(4, &[0, 1]);
        assert_eq!(
            verify_h2_v4_sync_anchor(&thin, identity, &set),
            H2V4AnchorVerdict::Invalid
        );
        // A same-size set of other keys (a retired epoch) is not a match.
        let other_keys = (11..=14)
            .map(|seed| BlsSecretKey::key_gen(&[seed; 32]).unwrap())
            .collect::<Vec<_>>();
        let retired = aggregate_qc(&other_keys, identity, B256::ZERO, 12, hash, true);
        assert_eq!(
            verify_h2_v4_sync_anchor(&retired, identity, &set),
            H2V4AnchorVerdict::Invalid
        );
    }

    /// AM34 item 3 (v1.2): a QC or TC for view 2^64-1 is refused by every
    /// H2-v4 check -- sync anchors (`commit_qc/1`, header QCs), Decide
    /// finality and the shadow admission gate -- even with a valid quorum
    /// signature; the view before it still verifies.
    #[test]
    fn am34_last_view_certificates_are_refused() {
        let (keys, set) = shadow_validators();
        let identity = H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: B256::repeat_byte(0x34),
        };
        let hash = B256::repeat_byte(0x35);
        let schedule = LeaderSchedule {
            tenure: 1,
            rotate_on_timeout_from: Some(0),
        };
        for view in [u64::MAX, u64::MAX - 1] {
            let last = view == u64::MAX;
            let commit = aggregate_qc(&keys, identity, B256::ZERO, view, hash, true);
            let prepare = aggregate_qc(&keys, identity, B256::ZERO, view, hash, false);
            assert_eq!(
                verify_h2_v4_sync_anchor(&commit, identity, &set),
                if last { H2V4AnchorVerdict::Invalid } else { H2V4AnchorVerdict::Verified },
                "view {view}"
            );
            let envelope = |message| H2V4Envelope {
                identity,
                changes_hash: B256::ZERO,
                message,
            };
            let decide = envelope(H2Message::Decide(H2Decide {
                view,
                block_hash: hash,
                commit_qc: commit.clone(),
            }));
            let finality = verify_h2_v4_decide(&decide, &set);
            let shadow_decide = verify_h2_v4_shadow_message(&decide, &set, schedule, 0);
            let shadow_prepare = verify_h2_v4_shadow_message(
                &envelope(H2Message::PrepareQc(H2PrepareQc {
                    view,
                    block_hash: hash,
                    qc: prepare.clone(),
                })),
                &set,
                schedule,
                0,
            );
            let tc = aggregate_tc(&keys, identity, view);
            // Under tenure 1 the TC leads to view + 1; for the last view the
            // successor is undefined, so try the saturated one.
            let nv_view = view.saturating_add(1);
            let nv_leader = (nv_view % 4) as u32;
            let shadow_new_view = verify_h2_v4_shadow_message(
                &envelope(H2Message::NewView(H2NewView {
                    view: nv_view,
                    timeout_certificate: tc.clone(),
                    leader: nv_leader,
                    signature: keys[nv_leader as usize]
                        .sign_h2_v4(&new_view_signing_message(identity, nv_view)),
                })),
                &set,
                schedule,
                0,
            );
            let sender = (view % 4) as u32;
            let shadow_timeout_with_high_tc = verify_h2_v4_shadow_message(
                &envelope(H2Message::Timeout(H2Timeout {
                    view: 5,
                    high_qc: H2QuorumCertificate {
                        view: 0,
                        block_hash: B256::ZERO,
                        aggregate_signature: Vec::new(),
                        signers_bitmap: vec![0, 0],
                    },
                    sender,
                    signature: keys[sender as usize]
                        .sign_h2_v4(&timeout_signing_message(identity, 5)),
                    high_tc: Some(tc),
                })),
                &set,
                schedule,
                0,
            );
            if last {
                assert_eq!(finality, Err(H2V4FinalityError::LastView));
                for (what, result) in [
                    ("Decide", shadow_decide),
                    ("PrepareQC", shadow_prepare),
                    ("NewView", shadow_new_view),
                    ("Timeout HighTC", shadow_timeout_with_high_tc),
                ] {
                    assert!(
                        matches!(result, Err(H2V4ShadowError::LastView { .. })),
                        "{what}: {result:?}"
                    );
                }
            } else {
                assert_eq!(finality.unwrap().view, view);
                shadow_decide.unwrap();
                shadow_prepare.unwrap();
                shadow_new_view.unwrap();
                shadow_timeout_with_high_tc.unwrap();
            }
        }
    }

    /// gov5's pinned fixture is a quorum-signed Decide over changes_hash
    /// 0x33..33. Under ruling A (H2-v4 Commit domain over zero only) it is
    /// refused before any pairing; its bytes and sha pin are unchanged. The
    /// same Decide re-signed over zero is accepted, and the checks after
    /// the changes_hash rule still bind the domain and the quorum.
    #[test]
    fn verifies_gov5_finality_fixture_and_binds_domain() {
        let (envelope, validator_set) = fixture();
        assert_eq!(envelope.changes_hash, B256::repeat_byte(0x33));
        let H2Message::Decide(decide) = &envelope.message else {
            unreachable!()
        };
        assert_eq!(
            (decide.view, decide.block_hash),
            (9001, B256::repeat_byte(0x44))
        );
        assert_eq!(
            verify_h2_v4_decide(&envelope, &validator_set),
            Err(H2V4FinalityError::NonZeroChangesHash)
        );
        assert_eq!(
            verify_h2_v4_shadow_message(&envelope, &validator_set, LeaderSchedule::default(), 0),
            Err(H2V4ShadowError::NonZeroChangesHash {
                component: "Decide CommitQC"
            })
        );
        // The fixture's aggregate is over 0x33..33: with the zero hash it
        // does not verify.
        let mut zero = envelope.clone();
        zero.changes_hash = B256::ZERO;
        assert_eq!(
            verify_h2_v4_decide(&zero, &validator_set),
            Err(H2V4FinalityError::InvalidSignature)
        );

        // A quorum-signed Decide over zero is a finality proof.
        let (keys, shadow_set) = shadow_validators();
        let identity = envelope.identity;
        let (view, block_hash) = (9001, B256::repeat_byte(0x44));
        let decide = H2V4Envelope {
            identity,
            changes_hash: B256::ZERO,
            message: H2Message::Decide(H2Decide {
                view,
                block_hash,
                commit_qc: aggregate_qc(&keys, identity, B256::ZERO, view, block_hash, true),
            }),
        };
        let proof = verify_h2_v4_decide(&decide, &shadow_set).unwrap();
        assert_eq!((proof.view, proof.block_hash), (view, block_hash));
        assert_eq!(proof.changes_hash, B256::ZERO);
        let envelope = decide;
        let validator_set = shadow_set;

        let mut insufficient = envelope;
        let H2Message::Decide(decide) = &mut insufficient.message else {
            unreachable!()
        };
        decide.commit_qc.signers_bitmap[2] = 0b0000_0011;
        assert_eq!(
            verify_h2_v4_decide(&insufficient, &validator_set),
            Err(H2V4FinalityError::InsufficientQuorum {
                actual: 2,
                required: 3,
            })
        );
    }

    #[test]
    fn shadow_verifies_all_seven_h2_v4_message_kinds() {
        let (keys, validator_set) = shadow_validators();
        let identity = H2V4ChainIdentity {
            chain_id: 94,
            genesis_hash: B256::repeat_byte(0x11),
        };
        let view = 5;
        let block_hash = B256::repeat_byte(0x44);
        let genesis_qc = H2QuorumCertificate {
            view: 0,
            block_hash: B256::ZERO,
            aggregate_signature: Vec::new(),
            signers_bitmap: vec![0, 0],
        };
        // Ruling A: with the zero changes_hash every kind verifies; with a
        // non-zero one the Commit-domain kinds (CommitVote, Decide) and any
        // embedded non-genesis QC are refused before pairing, and the kinds
        // that never use the hash in the Commit domain still verify.
        for changes_hash in [B256::ZERO, B256::repeat_byte(0x22)] {
            let commit_high = aggregate_qc(&keys, identity, changes_hash, 4, block_hash, true);
            let prepare_qc = aggregate_qc(&keys, identity, changes_hash, view, block_hash, false);
            let commit_qc = aggregate_qc(&keys, identity, changes_hash, view, block_hash, true);
            let tc = aggregate_tc(&keys, identity, 7);

            let proposal = H2Message::Proposal(H2Proposal {
                view,
                block_hash,
                justify_qc: genesis_qc.clone(),
                proposer: 1,
                signature: keys[1].sign_h2_v4(&proposal_signing_message(
                    identity,
                    view,
                    block_hash,
                    changes_hash,
                )),
                prepare_qc: None,
                tx_root_hash: B256::repeat_byte(0x55),
            });
            let vote = H2Message::Vote(H2Vote {
                view,
                block_hash,
                voter: 2,
                signature: keys[2].sign_h2_v4(&vote_signing_message(identity, view, block_hash)),
                high_tc: None,
            });
            let commit_vote = H2Message::CommitVote(H2Vote {
                view,
                block_hash,
                voter: 3,
                signature: keys[3].sign_h2_v4(&commit_signing_message(
                    identity,
                    view,
                    block_hash,
                    changes_hash,
                )),
                high_tc: None,
            });
            let prepare = H2Message::PrepareQc(H2PrepareQc {
                view,
                block_hash,
                qc: prepare_qc,
            });
            let timeout = H2Message::Timeout(H2Timeout {
                view: 6,
                high_qc: genesis_qc.clone(),
                sender: 2,
                signature: keys[2].sign_h2_v4(&timeout_signing_message(identity, 6)),
                high_tc: None,
            });
            let new_view = H2Message::NewView(H2NewView {
                view: 8,
                timeout_certificate: tc,
                leader: 0,
                signature: keys[0].sign_h2_v4(&new_view_signing_message(identity, 8)),
            });
            let decide = H2Message::Decide(H2Decide {
                view,
                block_hash,
                commit_qc,
            });

            let timeout_commit_high = H2Message::Timeout(H2Timeout {
                view: 6,
                high_qc: commit_high,
                sender: 2,
                signature: keys[2].sign_h2_v4(&timeout_signing_message(identity, 6)),
                high_tc: None,
            });

            let non_zero = changes_hash != B256::ZERO;
            for (message, refused_as) in [
                (proposal, None),
                (vote, None),
                (commit_vote, Some("CommitVote")),
                (prepare, None),
                (timeout, None),
                (timeout_commit_high, Some("Timeout HighQC")),
                (new_view, None),
                (decide, Some("Decide CommitQC")),
            ] {
                let expected_kind = message.kind();
                let envelope = H2V4Envelope {
                    identity,
                    changes_hash,
                    message,
                };
                let got = verify_h2_v4_shadow_message(
                    &envelope,
                    &validator_set,
                    LeaderSchedule::default(),
                    0,
                );
                match refused_as {
                    Some(component) if non_zero => {
                        assert_eq!(got, Err(H2V4ShadowError::NonZeroChangesHash { component }))
                    }
                    _ => assert_eq!(got.unwrap().kind, expected_kind),
                }
            }
        }
    }

    /// Sync standard section 10.2 item 5: the H2-v4 NewView check follows
    /// the view a TC leads to. Tenure 4 over the shadow set: TC(1) leads to
    /// view 4 (leader 1) under rotation and to view 2 (leader 0) without.
    #[test]
    fn shadow_new_view_follows_rotate_on_timeout() {
        let (keys, validator_set) = shadow_validators();
        assert_eq!(validator_set.len(), 4);
        let identity = H2V4ChainIdentity {
            chain_id: 94,
            genesis_hash: B256::repeat_byte(0x11),
        };
        let tc = aggregate_tc(&keys, identity, 1);
        let new_view = |view: u64, leader: u32| H2V4Envelope {
            identity,
            changes_hash: B256::ZERO,
            message: H2Message::NewView(H2NewView {
                view,
                timeout_certificate: tc.clone(),
                leader,
                signature: keys[leader as usize]
                    .sign_h2_v4(&new_view_signing_message(identity, view)),
            }),
        };
        for active in [true, false] {
            let schedule = LeaderSchedule {
                tenure: 4,
                rotate_on_timeout_from: active.then_some(0),
            };
            let (accepted, rejected) = if active {
                (new_view(4, 1), new_view(2, 0))
            } else {
                (new_view(2, 0), new_view(4, 1))
            };
            verify_h2_v4_shadow_message(&accepted, &validator_set, schedule, 0)
                .unwrap_or_else(|error| panic!("active = {active}: {error:?}"));
            assert!(
                matches!(
                    verify_h2_v4_shadow_message(&rejected, &validator_set, schedule, 0),
                    Err(H2V4ShadowError::FieldMismatch {
                        component: "NewView TimeoutCertificate"
                    })
                ),
                "active = {active}"
            );
        }
    }

    #[test]
    fn shadow_rejects_wrong_leader_and_cross_changes_hash_replay() {
        let (keys, validator_set) = shadow_validators();
        let identity = H2V4ChainIdentity {
            chain_id: 94,
            genesis_hash: B256::repeat_byte(0x11),
        };
        let changes_hash = B256::repeat_byte(0x22);
        let view = 5;
        let block_hash = B256::repeat_byte(0x44);
        let mut envelope = H2V4Envelope {
            identity,
            changes_hash,
            message: H2Message::Proposal(H2Proposal {
                view,
                block_hash,
                justify_qc: H2QuorumCertificate {
                    view: 0,
                    block_hash: B256::ZERO,
                    aggregate_signature: Vec::new(),
                    signers_bitmap: vec![0, 0],
                },
                proposer: 1,
                signature: keys[1].sign_h2_v4(&proposal_signing_message(
                    identity,
                    view,
                    block_hash,
                    changes_hash,
                )),
                prepare_qc: None,
                tx_root_hash: B256::ZERO,
            }),
        };
        envelope.changes_hash[0] ^= 1;
        assert_eq!(
            verify_h2_v4_shadow_message(&envelope, &validator_set, LeaderSchedule::default(), 0),
            Err(H2V4ShadowError::InvalidSignature {
                component: "Proposal"
            })
        );

        let H2Message::Proposal(proposal) = &mut envelope.message else {
            unreachable!()
        };
        proposal.proposer = 0;
        assert_eq!(
            verify_h2_v4_shadow_message(&envelope, &validator_set, LeaderSchedule::default(), 0),
            Err(H2V4ShadowError::WrongLeader {
                kind: "Proposal",
                actual: 0,
                expected: 1,
            })
        );
    }

    /// Byte-exact contract with gov5; see the equivalent check in
    /// `n42-network::h2_v4` for why the raw bytes are hashed rather than the
    /// parsed JSON.
    #[test]
    fn vendored_finality_fixture_matches_the_gov5_contract() {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(include_bytes!("../testdata/h2_v4_finality_v1.json").as_slice());
        assert_eq!(
            hex::encode(hasher.finalize()),
            "feacd6d0d2dc3babcbe3440384021ee9291b68103baaf7d47cd0ff1c6b703488",
            "h2_v4_finality_v1.json no longer matches the fixture gov5 pins"
        );
    }
}
