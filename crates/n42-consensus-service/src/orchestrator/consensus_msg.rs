//! AM42 transport (`/rpc/consensus_msg/1/ssz_snappy`) in the node: the
//! delivered-to-engine set, the live settings the network's receiver reads,
//! and the sender of this node's own Timeouts.
//!
//! The network service runs the receiver's order up to and including the
//! sender's BLS check (off this loop, on the blocking pool) and answers the
//! request. A Timeout that passed arrives here as
//! [`NetworkEvent::ConsensusMsgTimeout`]; it reaches the engine only if the
//! delivered set does not already hold it, and the engine does not check the
//! sender's signature again for exactly that Timeout while the key that
//! verified it is still the sender's.
//!
//! The delivered set is apart from gossip's duplicate handling: gossip
//! validation and forwarding never read it, so an rpc delivery never
//! suppresses gossip forwarding. Either path reads it before the engine and
//! fills it only after the engine kept the Timeout
//! ([`n42_consensus::ConsensusEngine::keeps_timeout`]): a copy dropped before
//! the engine (the view-jump throttle) or refused by it never holds back the
//! other path's copy. Entries live `base_eff / 2`, so a re-send one
//! `base_eff` later reaches the engine again.

use std::time::{Duration, Instant};

use alloy_primitives::B256;
use metrics::counter;
use n42_network::NetworkEvent;
use n42_network::consensus_msg::{DeliveredSet, delivered_key, rate_limit_window};
use n42_network::h2_wire::H2Message;
use n42_primitives::ConsensusMessage;
use tracing::debug;

use super::ConsensusService;

/// The node's AM42 transport state.
#[derive(Debug)]
pub(super) struct ConsensusMsgNode {
    pub(super) delivered: DeliveredSet,
    /// The base timeout last handed to the network.
    pushed_base_eff: Option<Duration>,
    /// The epoch whose keys were last handed to the network.
    pushed_keys_epoch: Option<u64>,
    /// Timeouts from the receiver handed to the engine.
    pub(super) rpc_delivered: u64,
    /// Timeouts from the receiver the engine already had.
    pub(super) rpc_not_redelivered: u64,
    /// Gossip Timeouts the engine already had (still forwarded by gossip).
    pub(super) gossip_not_redelivered: u64,
}

impl Default for ConsensusMsgNode {
    fn default() -> Self {
        Self {
            // Replaced by the live value on the first sync.
            delivered: DeliveredSet::new(rate_limit_window(Duration::from_secs(12))),
            pushed_base_eff: None,
            pushed_keys_epoch: None,
            rpc_delivered: 0,
            rpc_not_redelivered: 0,
            gossip_not_redelivered: 0,
        }
    }
}

impl ConsensusService {
    /// Whether this node runs the AM42 transport: a Profile-1 H2-v4
    /// participant that signs (not a follower).
    pub(super) fn consensus_msg_enabled(&self) -> bool {
        self.profile1.is_some() && self.h2_v4_identity.is_some() && !self.follower
    }

    /// Keeps the network receiver's settings current: the live effective
    /// base timeout (its window and the delivered set's lifetime are half
    /// of it, never a constant) and the members' keys. Cheap when nothing
    /// changed; run every loop turn.
    pub(super) fn consensus_msg_sync(&mut self) {
        if !self.consensus_msg_enabled() {
            return;
        }
        let base_eff = self.engine.pacemaker().timeout_duration(0);
        let epoch = self.engine.epoch_manager().current_epoch();
        let node = &mut self.consensus_msg;
        if node.pushed_base_eff != Some(base_eff) {
            node.pushed_base_eff = Some(base_eff);
            node.delivered.set_ttl(rate_limit_window(base_eff));
            self.network.set_consensus_msg_base_eff(base_eff);
        }
        if node.pushed_keys_epoch != Some(epoch) {
            node.pushed_keys_epoch = Some(epoch);
            let keys = self
                .engine
                .epoch_manager()
                .current_validator_set()
                .all_public_keys()
                .into_iter()
                .cloned()
                .collect();
            self.network.set_consensus_msg_keys(keys);
        }
    }

    /// The gossip side of the delivered set, for an H2 message about to be
    /// handed to the engine: true when it is a Timeout the engine already
    /// kept (from rpc or an earlier gossip copy) within the set's lifetime.
    /// The gossip verdict and forwarding were decided before this, by the
    /// network; this only keeps the engine from taking the Timeout twice.
    /// The set is filled by [`Self::consensus_msg_note_kept`], after the
    /// engine.
    pub(super) fn consensus_msg_gossip_redelivery(&mut self, message: &H2Message) -> bool {
        if !self.consensus_msg_enabled() || !matches!(message, H2Message::Timeout(_)) {
            return false;
        }
        let Some(id) = delivered_key(message) else {
            return false;
        };
        let held = self.consensus_msg.delivered.contains(&id, Instant::now());
        if held {
            self.consensus_msg.gossip_not_redelivered += 1;
            counter!("n42_consensus_msg_gossip_not_redelivered_total").increment(1);
        }
        held
    }

    /// The delivered-set key and `(view, sender)` of a Timeout about to go
    /// to the engine; `None` for anything else or when the transport is off.
    /// The key is the hash of the canonical H2 encoding, as the receiver
    /// and the gossip check compute it.
    pub(super) fn consensus_msg_timeout_key(
        &self,
        message: &ConsensusMessage,
    ) -> Option<(B256, u64, u32)> {
        let ConsensusMessage::Timeout(timeout) = message else {
            return None;
        };
        if !self.consensus_msg_enabled() {
            return None;
        }
        let identity = self.h2_v4_identity?;
        let envelope = n42_network::consensus_to_h2_v4(identity, message).ok()?;
        Some((
            delivered_key(&envelope.message)?,
            timeout.view,
            timeout.sender,
        ))
    }

    /// After the engine processed a Timeout from either path: fills the
    /// delivered set only when the engine returned Ok and keeps the
    /// Timeout. A Timeout dropped before the engine (`None`), refused, or
    /// discarded leaves the set as it was, so the other path's copy still
    /// reaches the engine.
    pub(super) fn consensus_msg_note_kept(
        &mut self,
        key: Option<(B256, u64, u32)>,
        result: &Option<Result<(), n42_consensus::N42ConsensusError>>,
    ) -> bool {
        let Some((id, view, sender)) = key else {
            return false;
        };
        if !matches!(result, Some(Ok(()))) || !self.engine.keeps_timeout(view, sender) {
            return false;
        }
        self.consensus_msg.delivered.note(id, Instant::now());
        true
    }

    /// A Timeout from the AM42 receiver: the delivered set, then the engine
    /// with the off-loop signature check, then the delivered set again if
    /// the engine kept it.
    pub(super) async fn handle_consensus_msg_timeout(&mut self, event: NetworkEvent) {
        let NetworkEvent::ConsensusMsgTimeout {
            source,
            envelope,
            verified_key,
        } = event
        else {
            return;
        };
        if !self.consensus_msg_enabled() || Some(envelope.identity) != self.h2_v4_identity {
            return;
        }
        let Some(id) = delivered_key(&envelope.message) else {
            return;
        };
        if self.consensus_msg.delivered.contains(&id, Instant::now()) {
            self.consensus_msg.rpc_not_redelivered += 1;
            counter!("n42_consensus_msg_rpc_not_redelivered_total").increment(1);
            debug!(target: "n42::interop::h2v4", %source, "consensus_msg: Timeout already delivered");
            return;
        }
        let timeout = match n42_network::consensus_from_h2_v4(*envelope) {
            Ok(ConsensusMessage::Timeout(timeout)) => timeout,
            Ok(_) => return,
            Err(error) => {
                counter!("n42_h2_v4_participant_rejected_total", "reason" => "conversion")
                    .increment(1);
                debug!(target: "n42::interop::h2v4", %source, %error, "consensus_msg: Timeout does not convert");
                return;
            }
        };
        let key = Some((id, timeout.view, timeout.sender));
        let message = Box::new(ConsensusMessage::Timeout(timeout.clone()));
        let authenticated = self.engine.timeout_checked_off_loop(timeout, verified_key);
        let result = self
            .process_consensus_message(source, message, Some(Some(authenticated)))
            .await;
        if self.consensus_msg_note_kept(key, &result) {
            self.consensus_msg.rpc_delivered += 1;
            counter!("n42_consensus_msg_delivered_total").increment(1);
        }
    }

    /// The sender: this node's own Timeout also goes to every connected
    /// peer over the AM42 transport, so a byte-identical re-send is not
    /// held back by gossip's duplicate caches. Gossip stays the primary
    /// path; a failure is ignored.
    pub(super) fn consensus_msg_send_own_timeout(&self, message: &ConsensusMessage) {
        if !self.consensus_msg_enabled() {
            return;
        }
        // The qualification forge flag corrupts the gossip copy's signature
        // (debug builds only); an rpc copy with the real signature would
        // reach peers first and hide what the run observes, so none is sent.
        #[cfg(debug_assertions)]
        if std::env::var("N42_QUALIFICATION_FORGE_CONSENSUS")
            .ok()
            .as_deref()
            == Some("1")
        {
            return;
        }
        let Some(identity) = self.h2_v4_identity else {
            return;
        };
        match n42_network::consensus_to_h2_v4(identity, message) {
            Ok(envelope) => {
                if let Err(error) = self.network.send_consensus_msg(envelope) {
                    debug!(target: "n42::interop::h2v4", %error, "consensus_msg: send not queued");
                }
            }
            Err(error) => {
                debug!(target: "n42::interop::h2v4", %error, "consensus_msg: Timeout does not convert");
            }
        }
    }
}
