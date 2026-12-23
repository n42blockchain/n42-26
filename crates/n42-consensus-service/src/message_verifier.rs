//! The checks of [`n42_network::message_checks`] against the member sets.
//!
//! Runs on the network's worker threads and reads an immutable snapshot, so a
//! busy consensus loop delays no check.

use arc_swap::ArcSwap;
use n42_consensus::ValidatorSet;
use n42_network::gossipsub::profile1::h2_message_view;
use n42_network::h2_v4::H2V4Envelope;
use n42_network::message_checks::{Checked, MessageVerifier};
use std::sync::Arc;

use crate::h2_finality::{H2V4ShadowError, verify_h2_v4_certificates, verify_h2_v4_sender};

/// The member sets known at one moment.
pub struct MemberSets {
    /// Ascending; a view uses the last one that begins at or below it.
    sets: Vec<(u64, ValidatorSet)>,
    /// The set of a later view is not known yet.
    known_through: u64,
    /// In views; 0 = a single epoch.
    epoch_length: u64,
}

impl MemberSets {
    /// One set for every view (Profile 1 has no epoch schedule).
    pub fn fixed(set: ValidatorSet, epoch_length: u64) -> Self {
        Self::new([(0, set)], u64::MAX, epoch_length)
    }

    /// `sets` as (first view, set), ascending.
    pub fn new(
        sets: impl IntoIterator<Item = (u64, ValidatorSet)>,
        known_through: u64,
        epoch_length: u64,
    ) -> Self {
        Self {
            sets: sets.into_iter().collect(),
            known_through,
            epoch_length,
        }
    }

    fn of(&self, view: u64) -> Option<&ValidatorSet> {
        if view > self.known_through {
            return None;
        }
        self.sets
            .iter()
            .rev()
            .find(|(first, _)| *first <= view)
            .map(|(_, set)| set)
    }
}

pub struct SetVerifier(ArcSwap<MemberSets>);

impl SetVerifier {
    pub fn new(sets: MemberSets) -> Self {
        Self(ArcSwap::from_pointee(sets))
    }

    pub fn replace(&self, sets: MemberSets) {
        self.0.store(Arc::new(sets));
    }

    fn check(
        &self,
        envelope: &H2V4Envelope,
        bad: Checked,
        check: impl FnOnce(&ValidatorSet, u64) -> Result<(), H2V4ShadowError>,
    ) -> Checked {
        let sets = self.0.load();
        let Some(members) = sets.of(h2_message_view(&envelope.message)) else {
            return Checked::NotYet;
        };
        match check(members, sets.epoch_length) {
            Ok(()) => Checked::Good,
            Err(error) => {
                tracing::debug!(target: "n42::net::checks", %error, "consensus message failed its check");
                bad
            }
        }
    }
}

impl MessageVerifier for SetVerifier {
    fn sender(&self, envelope: &H2V4Envelope) -> Checked {
        self.check(envelope, Checked::BadSender, |members, _| {
            verify_h2_v4_sender(envelope, members, n42_consensus::leader_schedule())
        })
    }

    fn certificates(&self, envelope: &H2V4Envelope) -> Checked {
        self.check(
            envelope,
            Checked::BadCertificate,
            |members, epoch_length| {
                verify_h2_v4_certificates(
                    envelope,
                    members,
                    n42_consensus::leader_schedule(),
                    epoch_length,
                )
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, B256};
    use n42_chainspec::ValidatorInfo;
    use n42_network::h2_bridge::consensus_to_h2_v4;
    use n42_network::h2_v4::{
        H2V4ChainIdentity, decode_gossip, encode_gossip, proposal_signing_message,
        timeout_signing_message,
    };
    use n42_primitives::BlsSecretKey;
    use n42_primitives::consensus::{
        ConsensusMessage, Proposal, QuorumCertificate, TimeoutMessage,
    };

    /// A chain starts with the genesis QC, in the form the bridge sends and the
    /// decoder takes.
    #[test]
    fn the_first_views_messages_hold_after_the_wire() {
        let identity = H2V4ChainIdentity {
            chain_id: 94,
            genesis_hash: B256::repeat_byte(0x11),
        };
        let keys: Vec<_> = (1..=4u8)
            .map(|seed| BlsSecretKey::key_gen(&[seed; 32]).unwrap())
            .collect();
        let infos: Vec<_> = keys
            .iter()
            .map(|key| ValidatorInfo {
                address: Address::ZERO,
                bls_public_key: key.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let verifier = SetVerifier::new(MemberSets::fixed(ValidatorSet::new(&infos, 1), 0));
        let schedule = n42_consensus::leader_schedule();
        let leader = n42_consensus::leader_index(1, 4, schedule.tenure);
        let block_hash = B256::repeat_byte(2);
        let proposal = ConsensusMessage::Proposal(Proposal {
            view: 1,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: leader,
            signature: keys[leader as usize].sign_h2_v4(&proposal_signing_message(
                identity,
                1,
                block_hash,
                B256::ZERO,
            )),
            prepare_qc: None,
            tx_root_hash: Some(B256::ZERO),
            validator_changes: None,
        });
        let timeout = ConsensusMessage::Timeout(TimeoutMessage {
            view: 1,
            high_qc: QuorumCertificate::genesis(),
            sender: 2,
            signature: keys[2].sign_h2_v4(&timeout_signing_message(identity, 1)),
        });
        for message in [proposal, timeout] {
            let sent = encode_gossip(&consensus_to_h2_v4(identity, &message).unwrap()).unwrap();
            let envelope = decode_gossip(&sent, identity).unwrap();
            assert_eq!(verifier.sender(&envelope), Checked::Good);
            assert_eq!(verifier.certificates(&envelope), Checked::Good);
        }
    }
}
