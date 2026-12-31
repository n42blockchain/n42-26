//! A full block sent to the voters while it waits for its view
//! (`N42_BODY_AHEAD=1`, perf, default off).
//!
//! The proposal still leaves only when the view opens. Until it names the
//! block's hash the body is bytes in memory: not decoded, cached, journalled,
//! relayed, served or voted on. Then it is handled as block data that arrives
//! at that moment, with every check of that path.

use super::{BlockDataBroadcast, ConsensusService};
use crate::net_port::ConsensusNetwork;
use alloy_primitives::B256;
use n42_network::PeerId;
use std::sync::{Arc, OnceLock};
use tracing::{debug, info};

/// Last bytes of a body ahead. The block data before them is unchanged.
const TRAILER: [u8; 8] = *b"N42BHA02";
/// Largest body held, trailer included.
const MAX_BYTES: usize = 64 << 20;
/// Bodies held at most.
const MAX_HELD: usize = 2;
/// Smaller blocks are not sent ahead: there is nothing to gain.
pub(super) const MIN_TXS: usize = 10_000;

/// Only for blocks pushed whole, one block ahead.
pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("N42_BODY_AHEAD").is_ok_and(|v| v == "1") && super::build_ahead_depth() == 1
    })
}

/// A body whose proposal has not come.
pub(super) struct Held {
    pub(super) view: u64,
    hash: B256,
    data: Vec<u8>,
}

/// What a leader sent before the permit.
pub(super) struct SentAhead {
    /// The block data as sent, without the trailer.
    pub(super) envelope: Arc<Vec<u8>>,
    pub(super) payload_len: usize,
    /// The peers it was handed to the network for.
    pub(super) peers: Vec<PeerId>,
}

/// Sends `block`, with `payload` as its payload, to every validator peer.
/// `None` leaves the block to its usual broadcast.
pub(super) async fn send(
    network: Arc<dyn ConsensusNetwork>,
    payload: Arc<Vec<u8>>,
    mut block: BlockDataBroadcast,
) -> Option<SentAhead> {
    let targets = network.all_validator_peers();
    let (hash, view) = (block.block_hash, block.view);
    let (envelope, wire, payload_len) = tokio::task::spawn_blocking(move || {
        block.payload_json = super::compress_execution_payload(&payload);
        let envelope = bincode::serialize(&block).ok()?;
        let mut wire = Vec::with_capacity(envelope.len() + TRAILER.len());
        wire.extend_from_slice(&envelope);
        wire.extend_from_slice(&TRAILER);
        (wire.len() <= MAX_BYTES)
            .then(|| (Arc::new(envelope), Arc::new(wire), block.payload_json.len()))
    })
    .await
    .ok()??;
    let mut peers = Vec::with_capacity(targets.len());
    for (_, peer) in targets {
        match network.send_block_direct_reliable(peer, Arc::clone(&wire)).await {
            Ok(()) => peers.push(peer),
            Err(error) => {
                debug!(target: "n42::cl::exec_bridge", %peer, %error, "body ahead not sent");
            }
        }
    }
    info!(target: "n42::cl::exec_bridge", %hash, view, bytes = wire.len(), peers = peers.len(),
        "N42_BODY_AHEAD: block sent before its proposal");
    Some(SentAhead { envelope, payload_len, peers })
}

/// Whether `data` is a body ahead.
pub(super) fn is_body_ahead(data: &[u8]) -> bool {
    data.ends_with(&TRAILER)
}

impl ConsensusService {
    /// Holds a body ahead, taken only from the peer of its view's leader, for
    /// this view or the next. One whose proposal is already here is handled.
    pub(super) async fn handle_body_ahead(&mut self, source: PeerId, mut data: Vec<u8>) {
        let oversized = data.len() > MAX_BYTES;
        data.truncate(data.len() - TRAILER.len());
        // The envelope's first two fields; the rest is read once it counts.
        let named = bincode::deserialize::<(B256, u64)>(&data);
        let current = self.engine.current_view();
        let refused = match named {
            _ if self.profile1.is_some() => "off",
            Err(_) => "malformed",
            _ if oversized => "size",
            Ok((hash, view)) if self.proposed_block == Some(hash) => {
                info!(target: "n42::cl::exec_bridge", %hash, view, named = true, "body ahead arrived");
                self.handle_block_data(data).await;
                return;
            }
            Ok((_, view)) if view != current && Some(view) != current.checked_add(1) => "view",
            Ok((_, view))
                if !self
                    .network
                    .all_validator_peers()
                    .contains(&(self.engine.leader_index_of_view(view), source)) =>
            {
                "not_leader"
            }
            Ok((hash, _)) if self.bodies_ahead.iter().any(|held| held.hash == hash) => "held",
            Ok(_) if self.bodies_ahead.len() >= MAX_HELD => "full",
            Ok((hash, view)) => {
                info!(target: "n42::cl::exec_bridge", %hash, view, named = false, "body ahead arrived");
                self.bodies_ahead.push(Held { view, hash, data });
                return;
            }
        };
        self.body_ahead_refused = named.ok().map(|(hash, _)| hash);
        metrics::counter!("n42_body_ahead_refused_total", "reason" => refused).increment(1);
        info!(target: "n42::cl::exec_bridge", %source, refused, "body ahead not taken");
    }

    /// Whether the proposed block `hash` is to be asked for. With the Gov5 copy
    /// off (`copy_off`) the leader's push is awaited instead, but a body that
    /// was refused here is not pushed again.
    pub(super) fn wants_proposed_block(&self, hash: B256, copy_off: bool) -> bool {
        !self.pending_block_data.contains_key(&hash)
            && !self.h2_v4_unbound_blocks.contains_key(&hash)
            && !self.bodies_ahead.iter().any(|held| held.hash == hash)
            && (!copy_off || self.body_ahead_refused == Some(hash))
    }

    /// Notes the block a proposal named and gives its body, if it is held. The
    /// others of its view go.
    pub(super) fn take_body_ahead(&mut self, hash: B256) -> Option<Vec<u8>> {
        self.proposed_block = Some(hash);
        let at = self.bodies_ahead.iter().position(|held| held.hash == hash);
        let named = at.map(|at| self.bodies_ahead.swap_remove(at).data);
        let current = self.engine.current_view();
        self.bodies_ahead.retain(|held| held.view > current);
        named
    }
}
