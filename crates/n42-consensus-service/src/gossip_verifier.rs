//! Content verifier for Profile-1 verify-before-forward (issue 15 item 4).
//!
//! The network service calls [`SetSnapshotVerifier::verify`] on its own
//! worker pool; it reads an immutable snapshot of the validator sets (an
//! `ArcSwap`), so a busy consensus loop never stalls gossip verdicts. The
//! check is the stateless [`verify_h2_v4_shadow_message`] (signer, leader,
//! embedded QC / TC), the same one the observer uses.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use n42_consensus::ValidatorSet;
use n42_network::gossip_verify::{Checked, GossipVerifier};
use n42_network::gossipsub::profile1::h2_message_view;
use n42_network::h2_v4::H2V4Envelope;

use crate::h2_finality::verify_h2_v4_shadow_message;

/// Validator sets known to the verifier.
#[derive(Clone)]
pub struct SetSnapshot {
    /// `(first view, set)` in ascending first-view order; a view uses the
    /// last entry whose first view is at or below it.
    pub sets: Vec<(u64, Arc<ValidatorSet>)>,
    /// Views above this have no known set yet (held, not judged).
    pub known_through_view: u64,
    /// Epoch length in views (0 = a single epoch).
    pub epoch_length: u64,
}

impl SetSnapshot {
    /// One set for every view (Profile 1: no epoch schedule).
    pub fn fixed(set: ValidatorSet, epoch_length: u64) -> Self {
        Self {
            sets: vec![(0, Arc::new(set))],
            known_through_view: u64::MAX,
            epoch_length,
        }
    }

    fn set_for(&self, view: u64) -> Option<&ValidatorSet> {
        if view > self.known_through_view {
            return None;
        }
        self.sets
            .iter()
            .rev()
            .find(|(first, _)| *first <= view)
            .map(|(_, set)| set.as_ref())
    }
}

pub struct SetSnapshotVerifier {
    snapshot: ArcSwap<SetSnapshot>,
    generation: AtomicU64,
}

impl SetSnapshotVerifier {
    pub fn new(snapshot: SetSnapshot) -> Self {
        Self {
            snapshot: ArcSwap::from_pointee(snapshot),
            generation: AtomicU64::new(0),
        }
    }

    /// Replaces the snapshot; held messages are retried.
    pub fn publish(&self, snapshot: SetSnapshot) {
        self.snapshot.store(Arc::new(snapshot));
        self.generation.fetch_add(1, Ordering::Release);
    }
}

impl GossipVerifier for SetSnapshotVerifier {
    fn verify(&self, envelope: &H2V4Envelope) -> Checked {
        let snapshot = self.snapshot.load();
        let Some(set) = snapshot.set_for(h2_message_view(&envelope.message)) else {
            return Checked::NotYet;
        };
        match verify_h2_v4_shadow_message(
            envelope,
            set,
            n42_consensus::leader_schedule(),
            snapshot.epoch_length,
        ) {
            Ok(_) => Checked::Valid,
            Err(error) => {
                tracing::debug!(target: "n42::net::refused", %error, "gossip message failed verification");
                Checked::Invalid
            }
        }
    }

    fn epoch_of(&self, view: u64) -> u64 {
        match self.snapshot.load().epoch_length {
            0 => 0,
            length => view.saturating_sub(1) / length,
        }
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn signer_count(&self, view: u64) -> Option<u32> {
        self.snapshot.load().set_for(view).map(ValidatorSet::len)
    }
}
