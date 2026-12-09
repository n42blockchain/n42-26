//! AM42 transport (`/rpc/consensus_msg/1/ssz_snappy`) in the node: the
//! delivered-to-engine set, the live settings the network's receiver reads,
//! and the sender of this node's own Timeouts.
//!
//! The network service runs the receiver's order up to and including the
//! sender's BLS check (off this loop, on the blocking pool) and answers the
//! request. A Timeout that passed arrives here as
//! [`NetworkEvent::ConsensusMsgTimeout`]; it reaches the engine only if the
//! delivered set does not already hold it, and the engine does not check the
//! sender's signature again while the key that verified it is still the
//! sender's.
//!
//! The delivered set is apart from gossip's duplicate handling: gossip
//! validation and forwarding never read it, so an rpc delivery never
//! suppresses gossip forwarding. A gossip Timeout checks and fills it only
//! to keep the engine from taking the same Timeout twice. Entries live
//! `base_eff / 2`, so a re-send one `base_eff` later reaches the engine
//! again even if the engine discarded the first copy.

use std::time::{Duration, Instant};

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
    /// took (over rpc or an earlier gossip copy) within the set's lifetime.
    /// The gossip verdict and forwarding were decided before this, by the
    /// network; this only keeps the engine from taking the Timeout twice.
    pub(super) fn consensus_msg_gossip_redelivery(&mut self, message: &H2Message) -> bool {
        if !self.consensus_msg_enabled() || !matches!(message, H2Message::Timeout(_)) {
            return false;
        }
        let Some(id) = delivered_key(message) else {
            return false;
        };
        let fresh = self.consensus_msg.delivered.note(id, Instant::now());
        if !fresh {
            self.consensus_msg.gossip_not_redelivered += 1;
            counter!("n42_consensus_msg_gossip_not_redelivered_total").increment(1);
        }
        !fresh
    }

    /// A Timeout from the AM42 receiver: the delivered set, then the engine
    /// with the off-loop signature check.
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
        if !self.consensus_msg.delivered.note(id, Instant::now()) {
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
        self.consensus_msg.rpc_delivered += 1;
        counter!("n42_consensus_msg_delivered_total").increment(1);
        let message = Box::new(ConsensusMessage::Timeout(timeout.clone()));
        let authenticated = self.engine.timeout_checked_off_loop(timeout, verified_key);
        let _ = self
            .process_consensus_message(source, message, Some(Some(authenticated)))
            .await;
    }

    /// The sender: this node's own Timeout also goes to every connected
    /// peer over the AM42 transport, so a byte-identical re-send is not
    /// held back by gossip's duplicate caches. Gossip stays the primary
    /// path; a failure is ignored.
    pub(super) fn consensus_msg_send_own_timeout(&self, message: &ConsensusMessage) {
        if !self.consensus_msg_enabled() {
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
