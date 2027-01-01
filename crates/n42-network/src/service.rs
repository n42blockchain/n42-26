use alloy_primitives::{B256, keccak256};
use futures::StreamExt;
use libp2p::gossipsub;
use libp2p::swarm::SwarmEvent;
use libp2p::{Multiaddr, PeerId, Swarm};
use n42_primitives::ConsensusMessage;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::time::interval;

use crate::block_direct::{
    BLOCK_DIRECT_PROTOCOL, BlockDirectFrame, BlockDirectManifest, BlockDirectRequest,
    BlockDirectResponse, MAX_BLOCK_DIRECT_CHUNK_SIZE, MAX_BLOCK_DIRECT_SIZE,
    MIN_BLOCK_DIRECT_CHUNK_SIZE, block_direct_chunk_size,
};
use crate::consensus_direct::{ConsensusDirectRequest, ConsensusDirectResponse};
use crate::error::NetworkError;
use crate::gossipsub::handlers::{
    decode_consensus_message, encode_consensus_message, validate_message_with_gov5_block_cap,
};
use crate::gossipsub::topics::{
    blob_sidecar_topic, block_announce_topic, consensus_topic, gov5_block_topic, gov5_h2_topic,
    gov5_tx_topic, h2_v4_topic, verification_receipts_topic,
};
use crate::gov5_block::{Gov5BlockError, attributable_hash, decode_wire_block_rlp};
use crate::gov5_rpc::{
    GOV5_BLOCK_BY_HASH_PROTOCOL, GOV5_BLOCK_PUSH_PROTOCOL, GOV5_HOTSTUFF_DIRECT_PROTOCOL,
    Gov5BlockByHashRequest, Gov5BlockByHashResponse, Gov5BlockPushRequest, Gov5BlockPushResponse,
    Gov5BodiesByRangeRequest, Gov5BodiesByRangeResponse, Gov5CanonicalBlockReader,
    Gov5HotstuffDirectRequest, Gov5HotstuffDirectResponse, Gov5Status,
};
use crate::h2_v4::{
    H2V4ChainIdentity, H2V4Envelope, decode_gossip as decode_h2_v4_gossip,
    encode_gossip as encode_h2_v4_gossip,
};
use crate::h2_wire::{H2Message, decode_gov5_gossip_message, encode_gov5_gossip_message};
use crate::gossipsub::stall::{StallTracker, StallVerdict};
use crate::reconnection::ReconnectionManager;
use crate::state_sync::{BlockSyncRequest, BlockSyncResponse, SYNC_PROTOCOL};
use crate::sync_v11::{
    CommitQcPayload, CommitQcRequest, CommitQcResponse, CommitQcSource,
    GOV5_BODIES_BY_RANGE_V2_PROTOCOL, RangeV2Request, RangeV2Response, RangeV2Verdict,
    check_range_v2_reply, range_v2_response, result_code,
};
use crate::view_cert::{ViewCertRequest, ViewCertResponse};
use crate::view_report::{ServeQueue, ViewReportRequest, ViewReportResponse};
use crate::transport::{
    N42Behaviour, N42BehaviourEvent, deterministic_validator_peer_id, quic_udp_port,
    requested_quic_udp_socket_buffer_bytes, tune_quic_udp_socket_buffers,
};
use crate::tx_forward::{TxForwardRequest, TxForwardResponse};

// Keep send-side eligibility aligned with the receive-side decompression cap.
// gov5's default `MaxGossipSize`; a profile-1 chain replaces it with its
// `maxBlockBytes` (B15, vector V9).
const MAX_GOV5_GOSSIP_BLOCK_BYTES: usize = 1 << 20;

mod arrivals;
mod block_topic;
mod checks;
mod lane_blocks;
mod unsent;

pub use lane_blocks::BlockBytes;

fn gov5_block_fits_gossip(bytes: usize) -> bool {
    bytes <= MAX_GOV5_GOSSIP_BLOCK_BYTES
}

#[cfg(test)]
mod gov5_gossip_size_tests {
    use super::{MAX_GOV5_GOSSIP_BLOCK_BYTES, gov5_block_fits_gossip};

    #[test]
    fn gossip_size_boundary_matches_receive_cap() {
        assert!(gov5_block_fits_gossip(MAX_GOV5_GOSSIP_BLOCK_BYTES - 1));
        assert!(gov5_block_fits_gossip(MAX_GOV5_GOSSIP_BLOCK_BYTES));
        assert!(!gov5_block_fits_gossip(MAX_GOV5_GOSSIP_BLOCK_BYTES + 1));
        assert!(!gov5_block_fits_gossip(usize::MAX));
    }
}

const MAX_PENDING_RELIABLE_EVENTS: usize = 2048;
const MAX_PENDING_DATA_EVENTS: usize = 8192;
/// Places of one peer in a full backlog for events that may carry a certificate:
/// what others send does not take them.
const BACKLOG_PLACES_PER_PEER: usize = 256;
/// How far a backlog may grow by those places.
const BACKLOG_KEPT_PLACES: usize = 2048;
/// The error of a fetch whose block came and was not handed up.
const NO_LANE_ROOM: &str = "no room in the lane to the engine";
// Bound work done before polling the swarm. Draining an always-ready priority
// lane to exhaustion can prevent libp2p from opening the substreams requested
// by the commands that were just accepted.
const MAX_PRIORITY_COMMANDS_PER_TICK: usize = 8;
const RECENT_BLOCK_ANNOUNCEMENT_IDS_LIMIT: usize = 4096;
const COMMAND_SEND_TIMEOUT: Duration = Duration::from_millis(50);
const SYNC_RATE_WINDOW: Duration = Duration::from_secs(1);
const MAX_SYNC_REQUESTS_UNTRUSTED: u32 = 4;
const MAX_SYNC_REQUESTS_VALIDATOR: u32 = 32;
const MAX_PENDING_GOV5_BLOCK_REQUESTS: usize = 256;
// A reverse ancestry is intrinsically serial: the next parent hash is learned
// from the current body. Sending every step to every validator leaves several
// redundant request streams alive after the first response and
// eventually starves useful requests. Hedge by rotating peers after a short
// deadline instead of eagerly duplicating every request.
const MAX_GOV5_BLOCK_FETCH_FANOUT: usize = 1;
const MAX_RECENT_GOV5_BLOCK_REQUESTS: usize = 4096;
const GOV5_BLOCK_FULFILLED_RETENTION: Duration = Duration::from_secs(30);
const GOV5_BLOCK_REQUEST_COOLDOWN: Duration = Duration::from_millis(750);
// Before the orchestrator's two-second retry. The first request goes on: the
// first good reply of any is taken.
const GOV5_BLOCK_REQUEST_STALE_AFTER: Duration = Duration::from_millis(1500);
/// A third and a fourth request go out when all open ones have been silent for
/// this long, a little less than the orchestrator's two-second retry.
const GOV5_BLOCK_REQUESTS_SILENT_AFTER: Duration = Duration::from_millis(1900);
/// Requests for one hash that may be open at a time.
const MAX_GOV5_BLOCK_COPIES: usize = 4;
/// A request without a reply or a failure is given up a little after the
/// transport's own deadline of 30 s.
const GOV5_BLOCK_REQUEST_LOST_AFTER: Duration = Duration::from_secs(31);
const MAX_SERVED_GOV5_BLOCKS: usize = 1024;
/// Bytes of block bodies the serve cache holds. A body is retained with only
/// its header read and may be 64 MiB, so the entry count alone lets peers pin
/// 64 GiB. The cache only bridges a proposal that arrives before its block:
/// a canonical block it no longer holds is answered from storage. This holds
/// four blocks of the largest size and about 1,000 of 1,200 transfers.
const MAX_SERVED_GOV5_BLOCK_BYTES: usize = 256 * 1024 * 1024;
/// The last blocks published here, whose bodies give way to later own ones only.
const OWN_SERVED_GOV5_BLOCKS: usize = 4;
const GOV5_RANGE_BLOCKS_PER_SECOND: f64 = 1024.0;
const GOV5_RANGE_BLOCKS_BURST: f64 = 4096.0;
const MAX_PENDING_GOV5_RANGES: usize = 8;
const MAX_PENDING_GOV5_RANGES_PER_PEER: usize = 2;
/// A peer that refused `bodies_by_range/2` in multistream negotiation is asked
/// over `/1` only for this long (sync standard section 5.0).
const GOV5_RANGE_V1_ONLY_FOR: Duration = Duration::from_secs(3600);
/// `commit_qc/1` requests answered per peer and second (section 6.3).
const GOV5_COMMIT_QC_PER_SECOND: u32 = 4;
/// `commit_qc/1` replies being written at once, over all peers.
const MAX_PENDING_GOV5_COMMIT_QCS: usize = 16;
/// The `retry_after_ms` of a RATE_LIMITED (0x04) refusal.
pub(crate) const GOV5_RETRY_AFTER_MS: &str = "1000";
const MAX_INBOUND_BLOCK_DIRECT_TRANSFERS: usize = 32;
const BLOCK_DIRECT_TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
const BLOCK_DIRECT_QUEUE_DEPTH: usize = 64;
const MAX_BLOCK_DIRECT_RETRIES: u8 = 2;

/// A Gov5 block body kept for block-by-hash requests.
#[derive(Debug, Default)]
struct ServedGov5Block {
    rlp: Arc<Vec<u8>>,
    /// Whether the body was decoded and checked against its header. Bodies
    /// observed on the hot path are checked only when a peer asks for them.
    verified: bool,
    /// The last different body that came while this one was unchecked.
    other: Option<Arc<Vec<u8>>>,
    /// One of the last [`OWN_SERVED_GOV5_BLOCKS`] published here.
    own: bool,
}

impl ServedGov5Block {
    fn bytes(&self) -> usize {
        self.rlp.len() + self.other.as_ref().map_or(0, |other| other.len())
    }
}

/// Checks a body as a fetch by hash does, then puts it into the serve cache.
#[cfg(test)]
fn cache_gov5_served_block(
    blocks: &mut HashMap<B256, ServedGov5Block>,
    order: &mut VecDeque<B256>,
    rlp: &[u8],
    expected_hash: Option<B256>,
) -> Result<B256, Gov5BlockError> {
    let hash = attributable_hash(rlp).ok_or(Gov5BlockError::InvalidRlp)?;
    crate::gov5_block::glance_at_block(rlp, expected_hash.unwrap_or(hash))?;
    let block = ServedGov5Block {
        rlp: block_topic::decode_fetched(rlp)?.into(),
        verified: true,
        ..Default::default()
    };
    insert_served_gov5_block(blocks, order, hash, block);
    Ok(hash)
}

/// Retains a block published here, in place of any other body under its hash.
/// This node executed it, so it needs no check.
fn cache_own_gov5_served_block(
    blocks: &mut HashMap<B256, ServedGov5Block>,
    order: &mut VecDeque<B256>,
    rlp: &[u8],
) -> Result<B256, Gov5BlockError> {
    let hash = attributable_hash(rlp).ok_or(Gov5BlockError::InvalidRlp)?;
    blocks.remove(&hash);
    order.retain(|retained| *retained != hash);
    let block = ServedGov5Block {
        rlp: rlp.to_vec().into(),
        verified: true,
        own: true,
        other: None,
    };
    let own = |hash: &&B256| blocks.get(*hash).is_some_and(|held| held.own);
    let mut own = order.iter().rev().filter(own);
    let last = own.nth(OWN_SERVED_GOV5_BLOCKS - 1).copied();
    if let Some(held) = last.and_then(|hash| blocks.get_mut(&hash)) {
        held.own = false;
    }
    insert_served_gov5_block(blocks, order, hash, block);
    Ok(hash)
}

/// Retain a block of a direct push, or of the topic outside Profile 1, without
/// decoding its transactions: the node imports it through its own path, and the
/// body is checked only if a peer requests it.
/// The first body retained for a hash is kept while it is the only one seen.
/// A different body for the same hash waits beside it until the held one is
/// decoded, and takes its place if that one is wrong. A checked body takes the
/// place of an unchecked one. Identical copies, the usual case, cost one
/// comparison.
fn cache_gov5_served_block_unverified(
    blocks: &mut HashMap<B256, ServedGov5Block>,
    order: &mut VecDeque<B256>,
    rlp: &[u8],
) -> Result<B256, Gov5BlockError> {
    let hash = attributable_hash(rlp).ok_or(Gov5BlockError::InvalidRlp)?;
    match blocks.get_mut(&hash) {
        None => insert_served_gov5_block(
            blocks,
            order,
            hash,
            ServedGov5Block {
                rlp: rlp.to_vec().into(),
                ..Default::default()
            },
        ),
        Some(held) if !held.verified && *held.rlp != rlp => {
            held.other = Some(rlp.to_vec().into());
            evict_served_gov5_blocks_over(blocks, order, MAX_SERVED_GOV5_BLOCK_BYTES);
        }
        Some(_) => {}
    }
    Ok(hash)
}

fn insert_served_gov5_block(
    blocks: &mut HashMap<B256, ServedGov5Block>,
    order: &mut VecDeque<B256>,
    hash: B256,
    block: ServedGov5Block,
) {
    match blocks.get(&hash) {
        // It is the block's own body, and nothing is better.
        Some(held) if held.verified => return,
        Some(_) => order.retain(|retained| *retained != hash),
        None => {}
    }
    order.push_back(hash);
    blocks.insert(hash, block);
    evict_served_gov5_blocks_over(blocks, order, MAX_SERVED_GOV5_BLOCK_BYTES);
}

/// Drops the oldest retained blocks until their number is within its bound and
/// the bodies held fit in `budget`, always leaving the newest. The last own ones
/// go for a newer own one only.
fn evict_served_gov5_blocks_over(
    blocks: &mut HashMap<B256, ServedGov5Block>,
    order: &mut VecDeque<B256>,
    budget: usize,
) {
    let mut held: usize = blocks.values().map(ServedGov5Block::bytes).sum();
    while held > budget || blocks.len() > MAX_SERVED_GOV5_BLOCKS {
        let own = |hash: &B256| blocks.get(hash).is_some_and(|held| held.own);
        let older = order.len().saturating_sub(1);
        let of_others = order.iter().take(older).position(|hash| !own(hash));
        let oldest_own = (older > 0 && order.back().is_some_and(own)).then_some(0);
        let Some(oldest) = of_others.or(oldest_own).and_then(|at| order.remove(at)) else {
            break;
        };
        if let Some(dropped) = blocks.remove(&oldest) {
            held -= dropped.bytes();
        }
    }
    crate::mem_stats::SERVED_GOV5_BLOCKS
        .store(blocks.len() as u64, std::sync::atomic::Ordering::Relaxed);
    crate::mem_stats::SERVED_GOV5_BLOCK_BYTES
        .store(held as u64, std::sync::atomic::Ordering::Relaxed);
}

/// Ends the check of `body`, held for `hash`, unless another one took its place.
/// A wrong one gives way to the other body that came meanwhile, if there is one.
fn settle_served_gov5_block(
    blocks: &mut HashMap<B256, ServedGov5Block>,
    order: &mut VecDeque<B256>,
    hash: &B256,
    body: &Arc<Vec<u8>>,
    good: bool,
) {
    let Some(held) = blocks.get_mut(hash) else {
        return;
    };
    if !Arc::ptr_eq(&held.rlp, body) {
        return;
    }
    let other = held.other.take();
    if good {
        held.verified = true;
    } else if let Some(other) = other {
        held.rlp = other;
    } else {
        blocks.remove(hash);
        order.retain(|retained| retained != hash);
    }
}

/// The body to answer a block-by-hash request with. An unchecked one is decoded
/// first; one that fails is dropped so it is never served.
fn servable_gov5_block(
    blocks: &mut HashMap<B256, ServedGov5Block>,
    order: &mut VecDeque<B256>,
    hash: &B256,
) -> Option<Arc<Vec<u8>>> {
    loop {
        let held = blocks.get(hash)?;
        let body = held.rlp.clone();
        if held.verified {
            return Some(body);
        }
        let good = decode_wire_block_rlp(&body).is_ok();
        settle_served_gov5_block(blocks, order, hash, &body, good);
    }
}

#[derive(Debug, Clone, Copy)]
enum PendingBlockDirectFrame {
    Complete,
    Transfer { transfer_id: [u8; 32] },
}

#[derive(Debug)]
struct PendingBlockDirectRequest {
    peer: PeerId,
    bytes: usize,
    started_at: Instant,
    frame: PendingBlockDirectFrame,
    data: Arc<Vec<u8>>,
    attempt: u8,
}

#[derive(Debug)]
struct QueuedBlockDirect {
    data: Arc<Vec<u8>>,
    /// Digest of `data`, computed once and shared across peer fanout/retries.
    transfer_id: Option<[u8; 32]>,
    attempt: u8,
}

#[derive(Debug, Default)]
struct BlockDirectDigestCache {
    last: Option<(Weak<Vec<u8>>, [u8; 32])>,
}

impl BlockDirectDigestCache {
    fn transfer_id(&mut self, data: &Arc<Vec<u8>>) -> [u8; 32] {
        if let Some((cached, transfer_id)) = &self.last
            && cached
                .upgrade()
                .is_some_and(|cached| Arc::ptr_eq(&cached, data))
        {
            metrics::counter!("n42_block_direct_digest_cache_hits_total").increment(1);
            metrics::counter!(
                "n42_block_direct_digest_rehash_avoided_bytes_total",
                "site" => "peer_fanout",
            )
            .increment(data.len() as u64);
            return *transfer_id;
        }

        let transfer_id = *blake3::hash(data.as_slice()).as_bytes();
        self.last = Some((Arc::downgrade(data), transfer_id));
        metrics::counter!("n42_block_direct_digest_computations_total").increment(1);
        metrics::counter!("n42_block_direct_digest_computed_bytes_total")
            .increment(data.len() as u64);
        transfer_id
    }
}

#[derive(Debug)]
struct OutboundBlockDirectTransfer {
    manifest: BlockDirectManifest,
    data: Arc<Vec<u8>>,
    started_at: Instant,
}

#[derive(Debug)]
struct InboundBlockDirectTransfer {
    manifest: BlockDirectManifest,
    next_chunk: u32,
    data: Vec<u8>,
    started_at: Instant,
}

fn gov5_direct_source_authorized(
    peer: PeerId,
    trusted: bool,
    routed_validators: &HashMap<PeerId, u32>,
    authenticated_validators: &HashMap<PeerId, u32>,
) -> bool {
    trusted || routed_validators.contains_key(&peer) || authenticated_validators.contains_key(&peer)
}

/// Peers that receive this node's direct H2-v4 fan-out (hotstuff_direct
/// messages or block pushes). With validator PeerId bindings these are the
/// routed validators; a Profile-1 node without bindings cannot tell which
/// transport identity belongs to which validator, so it sends to every
/// connected peer that advertised the protocol. Receivers verify the BLS
/// signature (or the leader seal), not the transport source.
fn h2_v4_direct_fanout_peers(
    unbound_signed_validators: bool,
    routed_validators: &HashMap<u32, PeerId>,
    my_validator_index: Option<u32>,
    protocol_peers: &HashSet<PeerId>,
) -> Vec<PeerId> {
    if unbound_signed_validators {
        let mut peers: Vec<PeerId> = protocol_peers.iter().copied().collect();
        peers.sort_unstable();
        return peers;
    }
    routed_validators
        .iter()
        .filter_map(|(index, peer)| (Some(*index) != my_validator_index).then_some(*peer))
        .collect()
}

fn range_stream_slot_free<'a>(
    pending: impl Iterator<Item = &'a PeerId> + Clone,
    peer: &PeerId,
    listed: impl Fn(&PeerId) -> bool,
) -> bool {
    let own = pending.clone().filter(|pending| *pending == peer).count();
    let unlisted = || pending.filter(|pending| !listed(pending)).count();
    own < MAX_PENDING_GOV5_RANGES_PER_PEER && (listed(peer) || unlisted() < MAX_PENDING_GOV5_RANGES)
}

/// The hash asked for, the peer and when.
type PendingGov5Block = (B256, PeerId, Instant);

/// Whether one more request for a hash may go out beside the `open` ones.
/// `newest` is the age of the last one, `None` when one of them has failed since.
fn one_more_gov5_block_fetch(open: usize, newest: Option<Duration>) -> bool {
    let after = match open {
        0 => return true,
        1 => GOV5_BLOCK_REQUEST_STALE_AFTER,
        _ => GOV5_BLOCK_REQUESTS_SILENT_AFTER,
    };
    open < MAX_GOV5_BLOCK_COPIES && newest.is_none_or(|age| age >= after)
}

fn gov5_block_fulfilled_recently(
    fulfilled: &mut HashMap<B256, Instant>,
    block_hash: B256,
    now: Instant,
) -> bool {
    if fulfilled.get(&block_hash).is_some_and(|fulfilled_at| {
        now.saturating_duration_since(*fulfilled_at) < GOV5_BLOCK_FULFILLED_RETENTION
    }) {
        return true;
    }
    fulfilled.remove(&block_hash);
    false
}

fn remember_gov5_block_fulfilled(
    fulfilled: &mut HashMap<B256, Instant>,
    block_hash: B256,
    now: Instant,
) {
    if fulfilled.len() >= MAX_RECENT_GOV5_BLOCK_REQUESTS {
        fulfilled.retain(|_, fulfilled_at| {
            now.saturating_duration_since(*fulfilled_at) < GOV5_BLOCK_FULFILLED_RETENTION
        });
    }
    if fulfilled.len() >= MAX_RECENT_GOV5_BLOCK_REQUESTS
        && let Some(oldest) = fulfilled
            .iter()
            .min_by_key(|(_, fulfilled_at)| *fulfilled_at)
            .map(|(hash, _)| *hash)
    {
        fulfilled.remove(&oldest);
    }
    fulfilled.insert(block_hash, now);
}

fn gov5_block_fetch_fanout(
    preferred: PeerId,
    last_peer: Option<PeerId>,
    advertised_connected: &[PeerId],
    connected: &[PeerId],
) -> Vec<PeerId> {
    let mut peers = Vec::with_capacity(MAX_GOV5_BLOCK_FETCH_FANOUT);
    let mut push = |peer: PeerId| {
        if peers.len() < MAX_GOV5_BLOCK_FETCH_FANOUT && !peers.contains(&peer) {
            peers.push(peer);
        }
    };

    // Preserve the authenticated message source as the first choice. The
    // orchestrator remembers attempted peers and rotates through the complete
    // connected set on short deadlines, so only one transport stream is needed
    // per attempt and the previous peer remains the final fallback.
    if connected.contains(&preferred) && Some(preferred) != last_peer {
        push(preferred);
    }
    for peer in advertised_connected
        .iter()
        .chain(connected)
        .copied()
        .filter(|peer| Some(*peer) != last_peer)
    {
        push(peer);
    }
    if let Some(last_peer) = last_peer
        && connected.contains(&last_peer)
    {
        push(last_peer);
    }
    peers
}

#[derive(Clone, Copy)]
struct SyncRequestWindow {
    started_at: Instant,
    accepted: u32,
}

impl SyncRequestWindow {
    fn new(now: Instant) -> Self {
        Self {
            started_at: now,
            accepted: 0,
        }
    }

    fn allow(&mut self, now: Instant, limit: u32) -> bool {
        if now.duration_since(self.started_at) >= SYNC_RATE_WINDOW {
            self.started_at = now;
            self.accepted = 0;
        }
        if self.accepted >= limit {
            return false;
        }
        self.accepted += 1;
        true
    }
}

#[derive(Clone, Copy)]
struct Gov5RangeQuota {
    tokens: f64,
    updated_at: Instant,
}

impl Gov5RangeQuota {
    fn new(now: Instant) -> Self {
        Self {
            tokens: GOV5_RANGE_BLOCKS_BURST,
            updated_at: now,
        }
    }

    fn allow(&mut self, now: Instant, blocks: u64) -> bool {
        let elapsed = now.saturating_duration_since(self.updated_at).as_secs_f64();
        self.tokens =
            (self.tokens + elapsed * GOV5_RANGE_BLOCKS_PER_SECOND).min(GOV5_RANGE_BLOCKS_BURST);
        self.updated_at = now;
        let cost = blocks as f64;
        if cost > self.tokens {
            return false;
        }
        self.tokens -= cost;
        true
    }

    fn give_back(&mut self, blocks: u64) {
        self.tokens = (self.tokens + blocks as f64).min(GOV5_RANGE_BLOCKS_BURST);
    }
}

/// What one range answer took from its peer's quota: all blocks asked for, from
/// the start. When the answer and its last read are gone, however they end, the
/// blocks that were not sent go back; one at least stays taken.
pub(crate) struct RangeCharge {
    quota: Arc<Mutex<Gov5RangeQuota>>,
    asked: u64,
    sent: AtomicU64,
}

impl RangeCharge {
    fn take(quota: &Arc<Mutex<Gov5RangeQuota>>, now: Instant, asked: u64) -> Option<Self> {
        let mut held = quota.lock().unwrap_or_else(PoisonError::into_inner);
        held.allow(now, asked).then(|| Self {
            quota: Arc::clone(quota),
            asked,
            sent: AtomicU64::new(0),
        })
    }

    /// The answer has `blocks` in all, written or ready to be.
    pub(crate) fn note_sent(&self, blocks: u64) {
        self.sent.fetch_max(blocks, Ordering::Relaxed);
    }
}

impl Drop for RangeCharge {
    fn drop(&mut self) {
        let rest = self.asked.saturating_sub((*self.sent.get_mut()).max(1));
        let mut quota = self.quota.lock().unwrap_or_else(PoisonError::into_inner);
        quota.give_back(rest);
    }
}

#[derive(Default)]
struct RecentBlockAnnouncementDedup {
    order: VecDeque<B256>,
    ids: HashSet<B256>,
}

impl RecentBlockAnnouncementDedup {
    fn observe(&mut self, data: &[u8]) -> bool {
        let id = keccak256(data);
        if self.ids.contains(&id) {
            return true;
        }

        self.ids.insert(id);
        self.order.push_back(id);
        if self.order.len() > RECENT_BLOCK_ANNOUNCEMENT_IDS_LIMIT
            && let Some(evicted) = self.order.pop_front()
        {
            self.ids.remove(&evicted);
        }
        false
    }

    fn forget(&mut self, id: &B256) {
        if self.ids.remove(id) {
            self.order.retain(|kept| kept != id);
        }
    }
}

/// Result of one outbound `/rpc/bodies_by_range/1` request.
///
/// Sync standard section 3.5: a refusal, a short or empty reply and a
/// transport failure are all legitimate peer behaviour; only the content of
/// `Blocks` can prove a fault.
#[derive(Debug)]
pub enum Gov5RangeOutcome {
    /// Block RLPs in served order: possibly a prefix, possibly empty.
    Blocks(Vec<Vec<u8>>),
    /// An error chunk before the first block (code 1 invalid/busy, 2 unavailable).
    Refused { code: u8, message: String },
    /// Timeout, connection loss, or the peer does not speak the protocol.
    Failed { error: String, unsupported: bool },
    /// A `/2` peer legitimately served nothing: zero blocks with END reason
    /// CANONICAL_END, NOT_AVAILABLE, RATE_LIMITED or SHUTTING_DOWN, or a
    /// RATE_LIMITED refusal. No score and no escalating back-off (sections
    /// 3.5, 6.3); `retry_after` is the server's request to wait.
    Unavailable {
        /// The peer's committed head lies below the requested start.
        canonical_end: bool,
        retry_after: Option<Duration>,
    },
    /// A `/2` reply that contradicts itself (an END inconsistent with the
    /// chunks, more chunks than requested, a declared length above the cap):
    /// a provable fault of the peer (sync standard section 3.5).
    Faulty { reason: &'static str },
}

/// Result of one outbound `/rpc/commit_qc/1` request. `Found` is untrusted:
/// the caller checks it with [`crate::sync_v11::check_commit_qc_reply`] and
/// verifies the QC against the set of its epoch.
#[derive(Debug)]
pub enum Gov5CommitQcOutcome {
    Found(CommitQcPayload),
    /// An error chunk: 0x03 when the peer holds nothing for the request.
    Refused {
        code: u8,
        message: String,
    },
    /// Timeout, connection loss, undecodable reply, or no protocol support.
    Failed {
        error: String,
        unsupported: bool,
    },
}

/// Commands sent to the network service from the node layer.
#[derive(Debug)]
pub enum NetworkCommand {
    BroadcastConsensus(ConsensusMessage),
    BroadcastH2V4(H2V4Envelope),
    BroadcastGov5Block(Vec<u8>),
    SendDirect {
        peer: PeerId,
        message: ConsensusMessage,
    },
    AnnounceBlock(Vec<u8>),
    /// Publish transactions (RLP network form, as the pool bridge emits them)
    /// on gov5's `transaction_v2` topic, batched to gov5's caps. Participant
    /// mode only; elsewhere the command is dropped.
    PublishGov5Transactions(Vec<Vec<u8>>),
    BroadcastBlobSidecar(Vec<u8>),
    /// Send block data directly to a specific peer (leader → validator).
    SendBlockDirect {
        peer: PeerId,
        data: Arc<Vec<u8>>,
    },
    /// Forward a batch of RLP-encoded transactions to the current leader.
    ForwardTxBatch {
        peer: PeerId,
        txs: Vec<Vec<u8>>,
    },
    Dial(Multiaddr),
    RequestSync {
        peer: PeerId,
        request: BlockSyncRequest,
    },
    /// Fetch one Gov5 block body from an already-connected peer.
    RequestGov5BlockByHash {
        peer: PeerId,
        block_hash: B256,
    },
    /// Request `count` contiguous blocks from `start` over
    /// `/rpc/bodies_by_range/1` (range catch-up client; step is always 1).
    RequestGov5Range {
        peer: PeerId,
        start: u64,
        count: u64,
    },
    /// Ask a peer for a CommitQC reaching `(number, hash)` over
    /// `/rpc/commit_qc/1` (`hash` zero: any block at `number`; `(0, 0)`: its
    /// highest). The answer arrives as `NetworkEvent::Gov5CommitQcResponse`.
    RequestGov5CommitQc {
        peer: PeerId,
        number: u64,
        hash: B256,
    },
    /// AM42 transport: send this node's own Timeout envelope to every
    /// connected peer over `/rpc/consensus_msg/1/ssz_snappy`, besides gossip.
    SendConsensusMsg {
        envelope: H2V4Envelope,
    },
    /// V14-1: ask a peer for a view report signed over `nonce`. The answer
    /// arrives as [`NetworkEvent::ViewReportResponse`].
    RequestViewReport {
        peer: PeerId,
        nonce: B256,
    },
    /// V14-1: answer the [`NetworkEvent::ViewReportRequest`] `request_id`
    /// with `body`; `None` sends no reply (the stream closes).
    RespondViewReport {
        request_id: u64,
        body: Option<Vec<u8>>,
    },
    /// V14-1: a reply failed check 1, 3 or 4: one gossip-Reject-weight
    /// penalty against `peer`.
    PenalizeViewReportPeer {
        peer: PeerId,
        reason: &'static str,
    },
    /// TC gap: ask a member for a certificate entering above `view`. The
    /// answer arrives as [`NetworkEvent::ViewCertResponse`].
    RequestViewCert {
        peer: PeerId,
        view: u64,
    },
    /// TC gap: answer the [`NetworkEvent::ViewCertRequest`] `request_id`.
    RespondViewCert {
        request_id: u64,
        response: ViewCertResponse,
    },
    /// TC gap: a reply's certificate failed decoding or verification: one
    /// gossip-Reject-weight penalty against `peer`.
    PenalizeViewCertPeer {
        peer: PeerId,
        reason: &'static str,
    },
    /// The node committed a block: `wire` is its CommitQC in the gov5 QC wire
    /// form, served by `commit_qc/1` as the persisted committed QC.
    NoteCommittedQc {
        wire: Vec<u8>,
    },
    /// A block below a commit anchor was imported (range catch-up): it is
    /// committed, so the served committed head may reach it.
    NoteCommittedBlock {
        hash: B256,
    },
    /// Retire an in-flight Gov5 hash fetch after the same block body arrived
    /// through gossip or the validator direct-push lane.
    CancelGov5BlockFetch {
        block_hash: B256,
    },
    /// The body behind a hash that was delivered is gone again: the next
    /// request for it goes out, however recent the delivery.
    RearmGov5BlockFetch {
        block_hash: B256,
    },
    SendSyncResponse {
        request_id: u64,
        response: BlockSyncResponse,
    },
    RegisterPeer {
        peer_id: PeerId,
        addrs: Vec<Multiaddr>,
        trusted: bool,
    },
    AuthenticateValidatorPeer {
        peer_id: PeerId,
        validator_index: u32,
    },
    ReplaceExpectedValidatorPeers {
        peers: HashMap<u32, PeerId>,
    },
    AddKademliaPeer {
        peer_id: PeerId,
        addrs: Vec<Multiaddr>,
    },
    /// Update validator context for Rotor relay forwarding.
    SetValidatorContext {
        my_index: u32,
        validator_count: u32,
    },
    /// The engine wants to know when everything that has arrived by now is
    /// handed up: [`NetworkEvent::ArrivalsHandedUp`] follows on both event
    /// channels. A ticket that is still open is not opened twice.
    MarkArrivals {
        ticket: u64,
    },
}

/// Events produced by the network service for the node layer.
#[derive(Debug)]
pub enum NetworkEvent {
    ConsensusMessage {
        source: PeerId,
        message: Box<ConsensusMessage>,
    },
    /// Strictly decoded canonical Gov5 H2 message. In H2-v4 participant mode
    /// this is promoted to the reliable consensus lane and converted by the
    /// orchestrator; otherwise it remains observer data.
    Gov5H2Message {
        source: PeerId,
        message: Box<H2Message>,
    },
    /// Snappy-decoded Gov5 ETH-style RLP block. It remains untrusted until the
    /// observer validates its header/body commitments and matches its hash to
    /// an authenticated H2-v4 Decide.
    Gov5Block {
        source: PeerId,
        rlp: BlockBytes,
    },
    /// Gov5 block returned by the hash-bound fetch-on-miss protocol.
    Gov5BlockFetched {
        source: PeerId,
        requested_hash: B256,
        rlp: BlockBytes,
    },
    Gov5BlockFetchFailed {
        source: PeerId,
        block_hash: B256,
        error: String,
        /// True when the failure is a verdict about content the requested hash
        /// commits to, so no peer can serve anything that decodes differently.
        /// Consumers must stop re-requesting the hash; see
        /// [`Gov5BlockError::is_permanent`].
        permanent: bool,
        /// `source` answered with bytes that are not the block asked for.
        wrong_body: bool,
    },
    H2V4Message {
        source: PeerId,
        envelope: Box<H2V4Envelope>,
    },
    /// Outcome of a [`NetworkCommand::RequestGov5Range`]. The blocks are
    /// untrusted: the range catch-up client screens and anchors them.
    Gov5RangeResponse {
        source: PeerId,
        start: u64,
        count: u64,
        outcome: Gov5RangeOutcome,
    },
    /// Outcome of a [`NetworkCommand::RequestGov5CommitQc`].
    Gov5CommitQcResponse {
        source: PeerId,
        request: CommitQcRequest,
        outcome: Gov5CommitQcOutcome,
    },
    /// AM42 transport: a Timeout that came over `/rpc/consensus_msg/1`,
    /// already through the rate limit, decode, AM36 and the sender's
    /// signature check (against `verified_key`, off the consensus loop). The
    /// node checks and fills its delivered set before the engine.
    ConsensusMsgTimeout {
        source: PeerId,
        envelope: Box<H2V4Envelope>,
        verified_key: [u8; 48],
    },
    /// V14-1: a peer asks for this node's view report over `nonce`. Answer
    /// with [`NetworkHandle::respond_view_report`]. Already rate limited.
    ViewReportRequest {
        peer: PeerId,
        request_id: u64,
        nonce: B256,
    },
    /// V14-1: the reply to a [`NetworkCommand::RequestViewReport`] for
    /// `nonce`: the body (untrusted, capped) or why there was none.
    ViewReportResponse {
        peer: PeerId,
        nonce: B256,
        outcome: Result<Vec<u8>, String>,
    },
    /// TC gap: a member asks for a certificate entering above `view`.
    /// Answer with [`NetworkHandle::respond_view_cert`]. Already limited to
    /// members and to one request per member and second.
    ViewCertRequest {
        peer: PeerId,
        request_id: u64,
        view: u64,
    },
    /// TC gap: the reply to a [`NetworkCommand::RequestViewCert`] for
    /// `view`: the response (untrusted, capped) or why there was none.
    ViewCertResponse {
        peer: PeerId,
        view: u64,
        outcome: Result<ViewCertResponse, String>,
    },
    /// A peer on this genesis reported its (unauthenticated) head height in a
    /// Gov5 status exchange. Used only to size catch-up fetches.
    Gov5PeerStatus {
        peer: PeerId,
        height: u64,
    },
    BlockAnnouncement {
        source: PeerId,
        data: BlockBytes,
    },
    VerificationReceipt {
        source: PeerId,
        data: Vec<u8>,
    },
    /// Transactions heard on gov5's `transaction_v2` topic, already converted
    /// to the RLP network form the pool bridge imports. Undecodable entries
    /// are dropped by the network service.
    Gov5TransactionsReceived {
        source: PeerId,
        txs: Vec<Vec<u8>>,
    },
    BlobSidecarReceived {
        source: PeerId,
        data: Vec<u8>,
    },
    PeerConnected(PeerId),
    PeerDisconnected(PeerId),
    /// Batch of transactions forwarded from a non-leader validator.
    TxForwardReceived {
        source: PeerId,
        txs: Vec<Vec<u8>>,
    },
    /// Leader granted (or revoked) TX forward credit to this follower.
    TxForwardCreditUpdate {
        remaining_credit: Option<u32>,
    },
    SyncRequest {
        peer: PeerId,
        request_id: u64,
        request: BlockSyncRequest,
    },
    SyncResponse {
        peer: PeerId,
        response: BlockSyncResponse,
    },
    SyncRequestFailed {
        peer: PeerId,
        error: String,
        /// True when the peer never advertised the N42 state-sync protocol, so
        /// no retry against it can succeed. Consumers should drop it from the
        /// sync rotation rather than come back every interval.
        unsupported_protocol: bool,
    },
    /// All that had arrived when `ticket` was asked for went up before this
    /// event. It comes once on the consensus channel and once on the data
    /// channel (`data`). `all_checked` is false when a message among it was
    /// lost before it could be checked: its check broke off, or an event found
    /// no room though its peer had places left ([`Backlogged::Lost`]).
    ArrivalsHandedUp {
        ticket: u64,
        data: bool,
        all_checked: bool,
        /// False when a message that may carry this node's own signature was lost before
        /// that signature could be checked.
        own_checked: bool,
    },
    /// A message with this node's own valid signature came in, of a view that its engine
    /// wants to know about ([`crate::message_checks::EngineMarks::own`]).
    OwnSignedView {
        /// The highest view of a message other than a NewView, 0 for none.
        view: u64,
        /// The highest view of a NewView, 0 for none.
        new_view: u64,
    },
    /// A message with this node's own valid signature for another block than the one that
    /// its engine signed for in that view, by the same kind.
    OwnOtherBlock(Box<n42_consensus::OwnSigned>),
}

/// Peers the AM42 receiver's backstop is sized for until the node sets the
/// swarm's own limit ([`NetworkService::set_consensus_msg_peer_limit`]): the
/// default transport's `max_established_total`, so connected peers alone
/// cannot fill it.
fn consensus_msg_backstop_peers() -> usize {
    usize::try_from(crate::transport::TransportConfig::default().max_established_total)
        .unwrap_or(usize::MAX)
}

/// One finished signature check of the AM42 receiver.
struct ConsensusMsgChecked {
    peer: PeerId,
    channel: libp2p::request_response::ResponseChannel<u8>,
    envelope: Box<H2V4Envelope>,
    verified_key: Option<[u8; 48]>,
    arrival: arrivals::Arrival,
}

const fn consensus_msg_result_label(code: u8) -> &'static str {
    match code {
        crate::consensus_msg::RESULT_TAKEN => "taken",
        crate::consensus_msg::RESULT_INVALID => "invalid",
        crate::consensus_msg::RESULT_RATE_LIMITED => "rate_limited",
        _ => "other",
    }
}

fn event_uses_consensus_lane(event: &NetworkEvent, h2_v4_participant: bool) -> bool {
    matches!(
        event,
        NetworkEvent::ConsensusMessage { .. }
            | NetworkEvent::BlockAnnouncement { .. }
            | NetworkEvent::OwnSignedView { .. }
            | NetworkEvent::OwnOtherBlock(_)
            | NetworkEvent::ArrivalsHandedUp { data: false, .. }
    ) || h2_v4_participant
        && matches!(
            event,
            NetworkEvent::Gov5H2Message { .. }
                | NetworkEvent::H2V4Message { .. }
                | NetworkEvent::ConsensusMsgTimeout { .. }
                | NetworkEvent::Gov5Block { .. }
                | NetworkEvent::Gov5BlockFetched { .. }
                | NetworkEvent::Gov5BlockFetchFailed { .. }
        )
}

/// Data-lane events kept in the bounded backlog when the event channel is
/// full instead of being dropped. V14-1 view-report requests and replies are
/// among them: a dropped reply delays the requester's vote floor by a round
/// and a dropped request leaves a peer unanswered until its queue entry
/// expires.
fn event_uses_data_backlog(event: &NetworkEvent) -> bool {
    matches!(
        event,
        NetworkEvent::Gov5H2Message { .. }
            | NetworkEvent::Gov5Block { .. }
            | NetworkEvent::Gov5BlockFetched { .. }
            | NetworkEvent::Gov5BlockFetchFailed { .. }
            | NetworkEvent::H2V4Message { .. }
            | NetworkEvent::ConsensusMsgTimeout { .. }
            | NetworkEvent::Gov5RangeResponse { .. }
            | NetworkEvent::Gov5CommitQcResponse { .. }
            | NetworkEvent::Gov5PeerStatus { .. }
            | NetworkEvent::VerificationReceipt { .. }
            | NetworkEvent::BlobSidecarReceived { .. }
            | NetworkEvent::PeerConnected(_)
            | NetworkEvent::PeerDisconnected(_)
            | NetworkEvent::TxForwardReceived { .. }
            | NetworkEvent::TxForwardCreditUpdate { .. }
            | NetworkEvent::SyncRequest { .. }
            | NetworkEvent::SyncResponse { .. }
            | NetworkEvent::SyncRequestFailed { .. }
            | NetworkEvent::ViewReportRequest { .. }
            | NetworkEvent::ViewReportResponse { .. }
            | NetworkEvent::ViewCertRequest { .. }
            | NetworkEvent::ViewCertResponse { .. }
    )
}

/// Whether an event may carry a certificate. A block may, in its header.
fn event_carries_certificates(event: &NetworkEvent) -> bool {
    certificate_event_source(event).is_some()
}

/// The peer that delivered an event that may carry a certificate.
fn certificate_event_source(event: &NetworkEvent) -> Option<PeerId> {
    match event {
        NetworkEvent::ConsensusMessage { source, .. }
        | NetworkEvent::Gov5H2Message { source, .. }
        | NetworkEvent::H2V4Message { source, .. }
        | NetworkEvent::ConsensusMsgTimeout { source, .. }
        | NetworkEvent::Gov5RangeResponse { source, .. }
        | NetworkEvent::Gov5CommitQcResponse { source, .. }
        | NetworkEvent::Gov5Block { source, .. }
        | NetworkEvent::Gov5BlockFetched { source, .. }
        | NetworkEvent::BlockAnnouncement { source, .. } => Some(*source),
        NetworkEvent::SyncResponse { peer, .. }
        | NetworkEvent::ViewReportResponse { peer, .. }
        | NetworkEvent::ViewCertResponse { peer, .. } => Some(*peer),
        _ => None,
    }
}

/// Handle for sending commands to the running `NetworkService`.
///
/// Cheaply cloneable. The main interface for the node layer to interact with
/// the network.
#[derive(Clone, Debug)]
pub struct NetworkHandle {
    command_tx: mpsc::Sender<NetworkCommand>,
    /// High-priority channel for block data and consensus commands.
    /// These bypass the potentially deep tx-broadcast backlog in `command_tx`.
    priority_tx: mpsc::Sender<NetworkCommand>,
    /// Best-known validator index → PeerId mapping. Identify populates this early,
    /// and successful consensus-message authentication can later overwrite it with
    /// a stronger binding for the same validator index.
    validator_peer_map: Arc<RwLock<HashMap<u32, PeerId>>>,
    /// TC gap R2: the validator count `n` of the set of the node's current
    /// view, set by the node layer; the view_cert server's global limit is
    /// `view_cert_global_limit(n)`. 0 until set.
    view_cert_committee: Arc<std::sync::atomic::AtomicUsize>,
    /// AM42 transport: what the receiver needs of the node layer.
    consensus_msg_config: ConsensusMsgShared,
}

/// AM42 transport settings the node layer keeps current: the rate-limit
/// window (`base_eff / 2` of the live timer, 0 until set) and the members'
/// keys the sender's signature is checked against. Until both are set a
/// member answers 2 ("not accepted now") and any other node gives no reply.
#[derive(Clone, Debug, Default)]
pub struct ConsensusMsgShared {
    window_ms: Arc<std::sync::atomic::AtomicU64>,
    keys: Arc<RwLock<Option<crate::consensus_msg::Committees>>>,
}

impl ConsensusMsgShared {
    fn window(&self) -> Option<Duration> {
        match self.window_ms.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }

    fn keys(&self) -> Option<crate::consensus_msg::Committees> {
        self.keys
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl NetworkHandle {
    pub fn new(
        command_tx: mpsc::Sender<NetworkCommand>,
        priority_tx: mpsc::Sender<NetworkCommand>,
    ) -> Self {
        Self {
            command_tx,
            priority_tx,
            validator_peer_map: Arc::new(RwLock::new(HashMap::new())),
            view_cert_committee: Arc::default(),
            consensus_msg_config: ConsensusMsgShared::default(),
        }
    }

    /// AM42 transport: the live effective base timeout; the receiver's rate
    /// limit window and delivered-set lifetime are half of it.
    pub fn set_consensus_msg_base_eff(&self, base_eff: Duration) {
        let window = crate::consensus_msg::rate_limit_window(base_eff);
        self.consensus_msg_config.window_ms.store(
            u64::try_from(window.as_millis()).unwrap_or(u64::MAX).max(1),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// AM42 transport: the members' BLS keys by validator index, against
    /// which a Timeout's sender signature is checked, for every view. The
    /// protocol is served on Profile 1 only, whose set is the genesis set
    /// in every epoch (AM5).
    pub fn set_consensus_msg_keys(&self, keys: Vec<n42_primitives::BlsPublicKey>) {
        self.set_consensus_msg_committees(crate::consensus_msg::Committees::Fixed(Arc::new(keys)));
    }

    /// AM42 transport: the members' keys by the view they govern.
    pub fn set_consensus_msg_committees(&self, committees: crate::consensus_msg::Committees) {
        *self
            .consensus_msg_config
            .keys
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(committees);
    }

    /// AM42 transport: send this node's own Timeout to every connected peer.
    pub fn send_consensus_msg(&self, envelope: H2V4Envelope) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::SendConsensusMsg { envelope })
    }

    /// TC gap R2: the validator count of the set of the current view, which
    /// sizes the view_cert server's global reply limit.
    pub fn set_view_cert_committee_size(&self, n: usize) {
        self.view_cert_committee
            .store(n, std::sync::atomic::Ordering::Relaxed);
    }

    /// Returns the PeerId for a given validator index, if known.
    pub fn validator_peer(&self, index: u32) -> Option<PeerId> {
        match self.validator_peer_map.read() {
            Ok(map) => map.get(&index).copied(),
            Err(e) => {
                tracing::error!("validator_peer_map lock poisoned: {}", e);
                None
            }
        }
    }

    pub fn send_direct(&self, peer: PeerId, msg: ConsensusMessage) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::SendDirect { peer, message: msg })
    }

    pub fn broadcast_consensus(&self, msg: ConsensusMessage) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::BroadcastConsensus(msg))
    }

    pub fn broadcast_h2_v4(&self, envelope: H2V4Envelope) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::BroadcastH2V4(envelope))
    }

    pub fn announce_block(&self, data: Vec<u8>) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::AnnounceBlock(data))
    }

    /// Publish locally admitted transactions (RLP network form) on gov5's
    /// transaction topic; see [`crate::gov5_tx_gossip`].
    pub fn publish_gov5_transactions(&self, txs: Vec<Vec<u8>>) -> Result<(), NetworkError> {
        self.send(NetworkCommand::PublishGov5Transactions(txs))
    }

    pub fn broadcast_blob_sidecar(&self, data: Vec<u8>) -> Result<(), NetworkError> {
        self.send(NetworkCommand::BroadcastBlobSidecar(data))
    }

    /// Sends block data directly to a specific validator peer.
    pub fn send_block_direct(&self, peer: PeerId, data: Vec<u8>) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::SendBlockDirect {
            peer,
            data: Arc::new(data),
        })
    }

    /// Forwards a batch of RLP-encoded transactions to the current leader.
    pub fn forward_tx_batch(&self, peer: PeerId, txs: Vec<Vec<u8>>) -> Result<(), NetworkError> {
        self.send(NetworkCommand::ForwardTxBatch { peer, txs })
    }

    /// Returns all known validator peers (index → PeerId).
    pub fn all_validator_peers(&self) -> Vec<(u32, PeerId)> {
        match self.validator_peer_map.read() {
            Ok(map) => map.iter().map(|(&idx, &pid)| (idx, pid)).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn dial(&self, addr: Multiaddr) -> Result<(), NetworkError> {
        self.send(NetworkCommand::Dial(addr))
    }

    pub fn request_sync(
        &self,
        peer: PeerId,
        request: BlockSyncRequest,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::RequestSync { peer, request })
    }

    pub async fn request_sync_reliable(
        &self,
        peer: PeerId,
        request: BlockSyncRequest,
    ) -> Result<(), NetworkError> {
        Self::send_with_backpressure(
            &self.command_tx,
            NetworkCommand::RequestSync { peer, request },
        )
        .await
    }

    pub async fn send_sync_response_reliable(
        &self,
        request_id: u64,
        response: BlockSyncResponse,
    ) -> Result<(), NetworkError> {
        Self::send_with_backpressure(
            &self.command_tx,
            NetworkCommand::SendSyncResponse {
                request_id,
                response,
            },
        )
        .await
    }

    /// Registers a peer for automatic reconnection.
    /// Trusted peers are retried indefinitely; discovered peers up to a limited count.
    pub fn register_peer(
        &self,
        peer_id: PeerId,
        addrs: Vec<Multiaddr>,
        trusted: bool,
    ) -> Result<(), NetworkError> {
        const MAX_ADDRS_PER_PEER: usize = 16;
        if addrs.len() > MAX_ADDRS_PER_PEER {
            return Err(NetworkError::Dial(format!(
                "too many addresses for peer ({}), max is {}",
                addrs.len(),
                MAX_ADDRS_PER_PEER
            )));
        }
        self.send(NetworkCommand::RegisterPeer {
            peer_id,
            addrs,
            trusted,
        })
    }

    /// Promotes a connected peer to an authenticated validator after the caller
    /// has verified a single-validator consensus message signed by that validator.
    pub fn authenticate_validator_peer(
        &self,
        peer_id: PeerId,
        validator_index: u32,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::AuthenticateValidatorPeer {
            peer_id,
            validator_index,
        })
    }

    pub async fn authenticate_validator_peer_reliable(
        &self,
        peer_id: PeerId,
        validator_index: u32,
    ) -> Result<(), NetworkError> {
        Self::send_with_backpressure(
            &self.command_tx,
            NetworkCommand::AuthenticateValidatorPeer {
                peer_id,
                validator_index,
            },
        )
        .await
    }

    pub fn replace_expected_validator_peers(
        &self,
        peers: HashMap<u32, PeerId>,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::ReplaceExpectedValidatorPeers { peers })
    }

    pub async fn replace_expected_validator_peers_reliable(
        &self,
        peers: HashMap<u32, PeerId>,
    ) -> Result<(), NetworkError> {
        Self::send_with_backpressure(
            &self.command_tx,
            NetworkCommand::ReplaceExpectedValidatorPeers { peers },
        )
        .await
    }

    pub fn add_kademlia_peer(
        &self,
        peer_id: PeerId,
        addrs: Vec<Multiaddr>,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::AddKademliaPeer { peer_id, addrs })
    }

    /// Updates the network layer's validator context for Rotor relay forwarding.
    ///
    /// Best-effort (returns `()`), but uses backpressure rather than a bare
    /// `try_send`: this is called once per epoch transition, so dropping it on a
    /// momentarily-full command channel would leave the relay layer forwarding
    /// against a stale `my_index`/`validator_count` with no trace. Backpressure +
    /// a warning give delivery a real chance and surface the rare failure.
    pub async fn set_validator_context(&self, my_index: u32, validator_count: u32) {
        if let Err(error) = Self::send_with_backpressure(
            &self.command_tx,
            NetworkCommand::SetValidatorContext {
                my_index,
                validator_count,
            },
        )
        .await
        {
            tracing::warn!(
                %error,
                my_index,
                validator_count,
                "failed to update network validator context for Rotor relay"
            );
            metrics::counter!("n42_network_set_validator_context_drops_total").increment(1);
        }
    }

    fn send(&self, cmd: NetworkCommand) -> Result<(), NetworkError> {
        self.command_tx.try_send(cmd).map_err(|error| match error {
            tokio::sync::mpsc::error::TrySendError::Full(_) => NetworkError::ChannelFull,
            tokio::sync::mpsc::error::TrySendError::Closed(_) => NetworkError::ChannelClosed,
        })
    }

    /// Send via the high-priority channel (block data, consensus, sync).
    fn send_priority(&self, cmd: NetworkCommand) -> Result<(), NetworkError> {
        self.priority_tx.try_send(cmd).map_err(|error| match error {
            tokio::sync::mpsc::error::TrySendError::Full(_) => NetworkError::ChannelFull,
            tokio::sync::mpsc::error::TrySendError::Closed(_) => NetworkError::ChannelClosed,
        })
    }

    /// Asks for [`NetworkEvent::ArrivalsHandedUp`] of `ticket`.
    pub fn mark_arrivals(&self, ticket: u64) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::MarkArrivals { ticket })
    }

    async fn send_with_backpressure(
        tx: &mpsc::Sender<NetworkCommand>,
        cmd: NetworkCommand,
    ) -> Result<(), NetworkError> {
        match tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(cmd)) => {
                match tokio::time::timeout(COMMAND_SEND_TIMEOUT, tx.send(cmd)).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(_)) => Err(NetworkError::ChannelClosed),
                    Err(_) => Err(NetworkError::ChannelFull),
                }
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err(NetworkError::ChannelClosed)
            }
        }
    }

    pub async fn broadcast_consensus_reliable(
        &self,
        msg: ConsensusMessage,
    ) -> Result<(), NetworkError> {
        Self::send_with_backpressure(&self.priority_tx, NetworkCommand::BroadcastConsensus(msg))
            .await
    }

    pub async fn broadcast_h2_v4_reliable(
        &self,
        envelope: H2V4Envelope,
    ) -> Result<(), NetworkError> {
        Self::send_with_backpressure(&self.priority_tx, NetworkCommand::BroadcastH2V4(envelope))
            .await
    }

    pub async fn broadcast_gov5_block_reliable(&self, rlp: Vec<u8>) -> Result<(), NetworkError> {
        Self::send_with_backpressure(&self.priority_tx, NetworkCommand::BroadcastGov5Block(rlp))
            .await
    }

    pub async fn announce_block_reliable(&self, data: Vec<u8>) -> Result<(), NetworkError> {
        Self::send_with_backpressure(&self.priority_tx, NetworkCommand::AnnounceBlock(data)).await
    }

    pub async fn send_block_direct_reliable(
        &self,
        peer: PeerId,
        data: Arc<Vec<u8>>,
    ) -> Result<(), NetworkError> {
        Self::send_with_backpressure(
            &self.priority_tx,
            NetworkCommand::SendBlockDirect { peer, data },
        )
        .await
    }

    pub fn request_gov5_block_by_hash(
        &self,
        peer: PeerId,
        block_hash: B256,
    ) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::RequestGov5BlockByHash { peer, block_hash })
    }

    /// Forgets that `block_hash` was delivered. On the lane of the requests,
    /// so one sent after it finds the note gone.
    pub fn rearm_gov5_block_fetch(&self, block_hash: B256) -> Result<(), NetworkError> {
        self.send_priority(NetworkCommand::RearmGov5BlockFetch { block_hash })
    }

    /// Request a contiguous block range (range catch-up). Sent on the normal
    /// command lane: catch-up must never delay consensus commands.
    pub fn request_gov5_range(
        &self,
        peer: PeerId,
        start: u64,
        count: u64,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::RequestGov5Range { peer, start, count })
    }

    /// Request a CommitQC anchoring `(number, hash)` (sync standard 5.2).
    pub fn request_gov5_commit_qc(
        &self,
        peer: PeerId,
        number: u64,
        hash: B256,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::RequestGov5CommitQc { peer, number, hash })
    }

    /// V14-1: ask `peer` for a view report signed over `nonce`.
    pub fn request_view_report(&self, peer: PeerId, nonce: B256) -> Result<(), NetworkError> {
        self.send(NetworkCommand::RequestViewReport { peer, nonce })
    }

    /// V14-1: answer a view-report request (`None`: no reply).
    pub fn respond_view_report(
        &self,
        request_id: u64,
        body: Option<Vec<u8>>,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::RespondViewReport { request_id, body })
    }

    /// V14-1: penalize a peer whose reply failed check 1, 3 or 4.
    pub fn penalize_view_report_peer(
        &self,
        peer: PeerId,
        reason: &'static str,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::PenalizeViewReportPeer { peer, reason })
    }

    /// TC gap: ask member `peer` for a certificate entering above `view`.
    pub fn request_view_cert(&self, peer: PeerId, view: u64) -> Result<(), NetworkError> {
        self.send(NetworkCommand::RequestViewCert { peer, view })
    }

    /// TC gap: answer a view-cert request.
    pub fn respond_view_cert(
        &self,
        request_id: u64,
        response: ViewCertResponse,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::RespondViewCert {
            request_id,
            response,
        })
    }

    /// TC gap: penalize a peer whose reply failed decoding or verification.
    pub fn penalize_view_cert_peer(
        &self,
        peer: PeerId,
        reason: &'static str,
    ) -> Result<(), NetworkError> {
        self.send(NetworkCommand::PenalizeViewCertPeer { peer, reason })
    }

    /// Record the CommitQC (gov5 QC wire) of the latest committed block, for
    /// `commit_qc/1` serving.
    pub fn note_committed_qc(&self, wire: Vec<u8>) -> Result<(), NetworkError> {
        self.send(NetworkCommand::NoteCommittedQc { wire })
    }

    /// Record a committed block imported without its own CommitQC (range
    /// catch-up below a commit anchor), for the served committed head.
    pub fn note_committed_block(&self, hash: B256) -> Result<(), NetworkError> {
        self.send(NetworkCommand::NoteCommittedBlock { hash })
    }

    pub async fn cancel_gov5_block_fetch_reliable(
        &self,
        block_hash: B256,
    ) -> Result<(), NetworkError> {
        Self::send_with_backpressure(
            &self.priority_tx,
            NetworkCommand::CancelGov5BlockFetch { block_hash },
        )
        .await
    }
}

/// The network service drives the libp2p swarm and bridges messages between
/// the P2P network and the node layer.
pub struct NetworkService {
    swarm: Swarm<N42Behaviour>,
    command_rx: mpsc::Receiver<NetworkCommand>,
    /// High-priority commands (block data, consensus) — drained before `command_rx`.
    priority_rx: mpsc::Receiver<NetworkCommand>,
    /// High-priority channel for consensus messages (Vote, Proposal, PrepareQC, etc.).
    consensus_event_tx: mpsc::Sender<NetworkEvent>,
    /// Lower-priority channel for data events (BlockData, TX, Sync, Peers).
    event_tx: mpsc::Sender<NetworkEvent>,
    /// Reliable consensus/block events that could not be delivered immediately.
    pending_reliable_events: VecDeque<NetworkEvent>,
    /// Reliable data-plane events that could not be delivered immediately.
    pending_data_events: VecDeque<NetworkEvent>,
    arrivals: arrivals::Arrivals,
    lane_blocks: lane_blocks::LaneBlocks,
    consensus_topic_hash: gossipsub::TopicHash,
    gov5_h2_topic_hash: Option<gossipsub::TopicHash>,
    gov5_block_topic_hash: Option<gossipsub::TopicHash>,
    /// Gov5's `transaction_v2` topic, joined in H2-v4 participant mode only.
    gov5_tx_topic: Option<gossipsub::IdentTopic>,
    gov5_tx_topic_hash: Option<gossipsub::TopicHash>,
    h2_v4_topic_hash: Option<gossipsub::TopicHash>,
    h2_v4_identity: Option<H2V4ChainIdentity>,
    h2_v4_participant: bool,
    /// On a standard-profile-1 chain: its `maxBlockBytes` (B15) and the G2
    /// topics, the only ones this node joins or publishes on (AM34 items
    /// 4-5).
    profile1: Option<Profile1Gossip>,
    /// The view of the newest CommitQC the node reported
    /// ([`NetworkCommand::NoteCommittedQc`]) or had stored at its start; H2
    /// gossip below it is stale on profile 1 (AM36 rule 3).
    profile1_committed_view: Option<u64>,
    /// Gossip validation reports on profile 1 (AM36).
    gossip_validation: Arc<GossipValidationStats>,
    gov5_status: Option<Gov5Status>,
    pending_gov5_status_peers: HashSet<PeerId>,
    /// Peers that completed a status exchange for this exact genesis. Range
    /// serving is fail-closed until the Noise-authenticated PeerId is both a
    /// configured/trusted validator and bound to this chain.
    gov5_chain_authenticated_peers: HashSet<PeerId>,
    /// Persistent canonical storage used by Gov5 range sync. Deliberately
    /// separate from the recent `gov5_served_blocks` recovery cache.
    gov5_canonical_blocks: Option<Gov5CanonicalBlockReader>,
    /// Per-peer block-cost token buckets matching Gov5's 1024 block/s and
    /// 4x burst defaults.
    gov5_range_quotas: HashMap<PeerId, Arc<Mutex<Gov5RangeQuota>>>,
    /// Accepted range streams still being written by request-response.
    pending_gov5_ranges: HashMap<libp2p::request_response::InboundRequestId, PeerId>,
    /// Outbound range requests of the catch-up client: peer, start, count.
    pending_gov5_range_requests:
        HashMap<libp2p::request_response::OutboundRequestId, (PeerId, u64, u64)>,
    /// Accepted `bodies_by_range/2` streams still being written.
    pending_gov5_range_v2s: HashMap<libp2p::request_response::InboundRequestId, PeerId>,
    /// Outbound `/2` requests of the catch-up client.
    pending_gov5_range_v2_requests:
        HashMap<libp2p::request_response::OutboundRequestId, (PeerId, RangeV2Request)>,
    /// Peers whose Identify protocol list contains `bodies_by_range/2`.
    gov5_range_v2_peers: HashSet<PeerId>,
    /// Peers whose Identify lists `/rpc/commit_qc/1`.
    gov5_commit_qc_peers: HashSet<PeerId>,
    /// Peers that refused `/2` in negotiation, asked over `/1` until then.
    gov5_range_v1_only: HashMap<PeerId, Instant>,
    /// The CommitQC (wire) of this node's latest commit, served by
    /// `commit_qc/1` next to the QCs in its committed headers.
    gov5_committed_qc: Option<Vec<u8>>,
    /// Per-peer one-second windows of answered `commit_qc/1` requests.
    gov5_commit_qc_windows: HashMap<PeerId, (Instant, u32)>,
    /// Accepted `commit_qc/1` replies still being written.
    pending_gov5_commit_qcs: HashMap<libp2p::request_response::InboundRequestId, PeerId>,
    /// Outbound `commit_qc/1` requests.
    pending_gov5_commit_qc_requests:
        HashMap<libp2p::request_response::OutboundRequestId, (PeerId, CommitQcRequest)>,
    /// V14-1: whether this node answers view reports (a Profile-1
    /// participant; the node layer signs each reply).
    view_report_serving: bool,
    /// V14-1: inbound requests handed to the node layer, by local id,
    /// behind the one-reply-per-peer-and-second limiter. Its pending bound
    /// applies to strangers only.
    view_report_queue: ServeQueue<libp2p::request_response::ResponseChannel<ViewReportResponse>>,
    /// V14-1: outbound requests and the nonce each carried.
    pending_view_report_requests:
        HashMap<libp2p::request_response::OutboundRequestId, (PeerId, B256)>,
    /// V14-1: penalties per peer (replies that failed check 1, 3 or 4).
    view_report_penalties: HashMap<PeerId, u64>,
    /// TC gap: inbound view-cert requests handed to the node layer, by
    /// local id. Members only (strangers are never queued), behind the
    /// one-reply-per-member-and-second limiter.
    /// TC gap R2: the per-peer and global reply limits (rule draft 6).
    view_cert_gate: crate::view_cert::ViewCertServeGate<
        libp2p::request_response::ResponseChannel<ViewCertResponse>,
    >,
    /// The validator count behind the global limit, shared with the handle.
    view_cert_committee: Arc<std::sync::atomic::AtomicUsize>,
    /// Last debug log per refusal reason, and the refusals since.
    view_cert_refusal_log: HashMap<&'static str, (Instant, u64)>,
    /// TC gap: outbound requests and the view each carried.
    pending_view_cert_requests: HashMap<libp2p::request_response::OutboundRequestId, (PeerId, u64)>,
    /// TC gap: penalties per peer (certificates that failed verification).
    view_cert_penalties: HashMap<PeerId, u64>,
    /// AM42 transport: served on the swarms that serve view reports.
    consensus_msg_serving: bool,
    /// This node holds a validator key and will run the consensus loop
    /// ([`NetworkService::set_consensus_msg_member`]): until its node layer
    /// sets the window and the keys it answers 2, not silence.
    consensus_msg_member: bool,
    consensus_msg_config: ConsensusMsgShared,
    consensus_msg_receiver: crate::consensus_msg::ConsensusMsgReceiver,
    consensus_msg_sender: crate::consensus_msg::ConsensusMsgSender,
    consensus_msg_slots: Arc<tokio::sync::Semaphore>,
    check_threads: checks::CheckThreads,
    /// Signature checks finished on those threads, back to this task.
    consensus_msg_checked_tx: mpsc::UnboundedSender<ConsensusMsgChecked>,
    consensus_msg_checked_rx: mpsc::UnboundedReceiver<ConsensusMsgChecked>,
    /// Checks before a consensus message is passed on or handed up.
    message_checks: Option<checks::MessageChecks>,
    /// What a block of the topic must show before its body is read (Profile 1),
    /// and those that wait for it.
    block_checks: Option<block_topic::BlockChecks>,
    /// When a refused block of the topic was last named in a line.
    block_refusal_logged: Option<Instant>,
    unsent: unsent::Unsent,
    /// Whether messages nobody took are offered again: with the checks on.
    keep_unsent: bool,
    /// Outbound requests and the peer each went to.
    pending_consensus_msg_sends: HashMap<libp2p::request_response::OutboundRequestId, PeerId>,
    block_announce_topic_hash: gossipsub::TopicHash,
    blob_sidecar_topic_hash: gossipsub::TopicHash,
    verification_receipts_topic_hash: gossipsub::TopicHash,
    /// Maps internal request ID → libp2p ResponseChannel for sending sync replies.
    pending_sync_channels:
        HashMap<u64, libp2p::request_response::ResponseChannel<BlockSyncResponse>>,
    /// Outbound block pushes retained until the remote validator ACKs or the
    /// request-response protocol reports a transport failure. Queue admission
    /// alone is not delivery, so this is also the source of direct-path
    /// latency and backlog diagnostics.
    pending_block_direct_requests:
        HashMap<libp2p::request_response::OutboundRequestId, PendingBlockDirectRequest>,
    /// One ACK-paced manifest/chunk transfer per peer. Every chunk references
    /// the original Arc envelope; the sender does not allocate chunk copies.
    outbound_block_direct_transfers: HashMap<PeerId, OutboundBlockDirectTransfer>,
    /// Authenticated receiver-side reassembly, bounded by count, total size,
    /// strict next index and a 30-second lifetime.
    inbound_block_direct_transfers: HashMap<(PeerId, [u8; 32]), InboundBlockDirectTransfer>,
    /// Ordered per-peer block queue behind the single in-flight QUIC data
    /// substream. It preserves every intermediate block instead of coalescing
    /// to the latest hash, and is bounded to the request-timeout horizon.
    queued_block_direct_by_peer: HashMap<PeerId, VecDeque<QueuedBlockDirect>>,
    /// One-entry identity cache: fanout commands for a block share the same Arc,
    /// so its transfer digest is calculated once rather than once per peer.
    block_direct_digest_cache: BlockDirectDigestCache,
    /// Hash-level de-duplication keeps a stream of QCs for the same missing
    /// ancestry from creating an unbounded request-response storm.
    pending_gov5_block_requests:
        HashMap<libp2p::request_response::OutboundRequestId, PendingGov5Block>,
    /// Last attempt and peer per hash, used for bounded retry and peer rotation.
    recent_gov5_block_requests: HashMap<B256, (Instant, PeerId)>,
    /// Short tombstones for bodies already delivered through any authenticated
    /// path. The observer and participant can enqueue request/cancel commands
    /// concurrently; retaining fulfillment closes the cancel-before-request
    /// ordering without making historical hashes permanent.
    recent_gov5_block_fulfilled: HashMap<B256, Instant>,
    /// Peers that advertised the native Gov5 block-by-hash protocol.
    gov5_block_by_hash_peers: HashSet<PeerId>,
    /// Peers that advertised N42's native state-sync protocol. Gov5 peers do
    /// not implement it and must never receive those requests.
    state_sync_peers: HashSet<PeerId>,
    /// Peers whose Identify protocol set contains the block-direct protocol.
    /// Dispatch remains compatible with pre-Identify startup, but every large
    /// request records this capability bit so unsupported negotiation is no
    /// longer indistinguishable from a congested QUIC stream.
    block_direct_peers: HashSet<PeerId>,
    /// QUIC listener ports whose kernel UDP buffers were successfully tuned.
    tuned_quic_udp_ports: HashSet<u16>,
    /// Flood ruling phase 1: the allowlist's ERROR conditions (Profile-1
    /// validators only; set before `run`).
    peer_allowlist_watch: Option<crate::peer_allowlist::AllowlistWatch>,
    /// Refused connections since the last WARN line: (direction, peer) -> count.
    peer_allowlist_refused: HashMap<(&'static str, Option<PeerId>), u64>,
    peer_allowlist_refused_warned_at: Option<std::time::Instant>,
    /// Refusals past [`crate::peer_allowlist::REFUSED_TRACKED_MAX`] peers.
    peer_allowlist_refused_others: u64,
    /// When something last arrived from each connected peer.
    heard: HashMap<PeerId, Instant>,
    /// When a peer's connection was last logged as over a limit.
    over_limit_logged: HashMap<PeerId, Instant>,
    /// When a peer's connection was last closed as dead.
    closed_dead: HashMap<PeerId, Instant>,
    /// Recently broadcast canonical Gov5 blocks, retained so followers that
    /// receive the proposal before the block can recover through Gov5's native
    /// block-by-hash RPC.
    gov5_served_blocks: HashMap<B256, ServedGov5Block>,
    /// Insertion order for `gov5_served_blocks` eviction. HashMap iteration
    /// order is arbitrary, and evicting an arbitrary entry preferentially
    /// drops exactly the fresh blocks followers are most likely to fetch.
    gov5_served_block_order: VecDeque<B256>,
    /// Fixed-window protection for inbound catch-up work. Validators receive a
    /// higher allowance, while unauthenticated peers cannot monopolize the
    /// bounded response-channel table or node-side database reads.
    sync_request_windows: HashMap<PeerId, SyncRequestWindow>,
    next_sync_id: u64,
    /// Configured validator index -> expected PeerId bindings.
    expected_validator_peer_ids: HashMap<u32, PeerId>,
    /// Best-known validator index → PeerId mapping used for outbound routing.
    validator_peer_map: Arc<RwLock<HashMap<u32, PeerId>>>,
    /// Reverse map for best-known validator routing information.
    peer_validator_map: HashMap<PeerId, u32>,
    /// Cryptographically authenticated validator index → PeerId mapping.
    authenticated_validator_peer_map: HashMap<u32, PeerId>,
    /// Reverse map used to authorize inbound block_direct / tx_forward traffic.
    authenticated_peer_validator_map: HashMap<PeerId, u32>,
    reconnection: ReconnectionManager,
    /// `N42_H2_IDENTIFY_PRIVATE`: dial only static peer addresses (see
    /// [`crate::transport::identify_addrs_private`]). Must match the swarm's
    /// `TransportConfig::identify_private`; both default to the env value.
    identify_private: bool,
    /// Peers whose gossipsub send queue has stayed full (14c): reset once
    /// stalled for `gossipsub::stall::STALL_RESET_AFTER`.
    gossip_stalls: StallTracker,
    /// Test hook (AM41): when to publish the oversized gossip frame.
    #[cfg(feature = "test-hooks")]
    gossip_oversize_at: Option<std::time::Instant>,
    /// Whether validators without explicit `p2p_peer_id` bindings may fall back
    /// to deterministic PeerIds derived from their public validator index.
    allow_deterministic_peer_ids: bool,
    /// Recent block-announcement payload hashes observed across both GossipSub
    /// and direct push. This suppresses cross-channel duplicates before they
    /// reach the consensus/orchestrator task.
    recent_block_announcements: RecentBlockAnnouncementDedup,
    /// Local validator index (None if not a validator or if observer mode)
    my_validator_index: Option<u32>,
    /// Current validator count for Rotor relay computation
    validator_count: u32,
    /// Profile 1 without validator PeerId bindings (a mixed-client genesis):
    /// the BLS signature on an H2-v4 message is the authentication, not the
    /// transport id. Direct H2-v4 traffic is accepted from any connected peer
    /// and this node's direct fan-out goes to every capable peer.
    unbound_signed_validators: bool,
    /// Connected peers that advertised Gov5 `hotstuff_direct` in Identify.
    gov5_hotstuff_direct_peers: HashSet<PeerId>,
    /// Connected peers that advertised Gov5 `block_push` in Identify.
    gov5_block_push_peers: HashSet<PeerId>,
}

fn claimed_validator_index(agent_version: &str) -> Option<u32> {
    agent_version
        .strip_prefix("n42/1.0.0/v")
        .and_then(|idx| idx.parse::<u32>().ok())
}

fn expected_peer_id_for_validator(
    expected_validator_peer_ids: &HashMap<u32, PeerId>,
    validator_index: u32,
    allow_deterministic_peer_ids: bool,
) -> eyre::Result<PeerId> {
    if let Some(peer_id) = expected_validator_peer_ids.get(&validator_index).copied() {
        return Ok(peer_id);
    }

    if allow_deterministic_peer_ids {
        deterministic_validator_peer_id(validator_index)
    } else {
        Err(eyre::eyre!(
            "no configured expected peer id for validator index {validator_index}"
        ))
    }
}

fn validator_index_for_expected_peer(
    expected_validator_peer_ids: &HashMap<u32, PeerId>,
    peer_id: PeerId,
) -> Option<u32> {
    expected_validator_peer_ids
        .iter()
        .find_map(|(&index, &expected)| (expected == peer_id).then_some(index))
}

/// What became of an event for which its channel had no room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backlogged {
    Kept,
    /// Dropped. It carries no certificate, or the peer that delivered it had
    /// used its own places up.
    Dropped,
    /// Dropped though it may carry a certificate and its peer had places left.
    Lost,
}

/// Keeps `event` in the backlog. In a full one a peer still has
/// [`BACKLOG_PLACES_PER_PEER`] for blocks, and as many for other events that may
/// carry a certificate. What is `needed` takes none of them.
fn push_event_backlog(
    queue: &mut VecDeque<NetworkEvent>,
    max_len: usize,
    event: NetworkEvent,
    needed: bool,
    label: &'static str,
) -> Backlogged {
    if queue.len() < max_len || !(needed || event_carries_certificates(&event)) {
        return match push_bounded_backlog(queue, max_len, event, label) {
            true => Backlogged::Kept,
            false => Backlogged::Dropped,
        };
    }
    let place = |event: &NetworkEvent| {
        let block = matches!(
            event,
            NetworkEvent::Gov5Block { .. }
                | NetworkEvent::Gov5BlockFetched { .. }
                | NetworkEvent::BlockAnnouncement { .. }
        );
        (certificate_event_source(event), block)
    };
    let own = place(&event);
    let places_used = !needed
        && queue
            .iter()
            .filter(|kept| place(kept) == own)
            .nth(BACKLOG_PLACES_PER_PEER - 1)
            .is_some();
    let limit = match places_used {
        true => max_len,
        false => max_len + BACKLOG_KEPT_PLACES,
    };
    match push_bounded_backlog(queue, limit, event, label) {
        true => Backlogged::Kept,
        false if places_used => Backlogged::Dropped,
        false => Backlogged::Lost,
    }
}

/// Returns whether there was room.
fn push_bounded_backlog<T>(
    queue: &mut VecDeque<T>,
    max_len: usize,
    item: T,
    label: &'static str,
) -> bool {
    if queue.len() >= max_len {
        metrics::counter!("n42_network_event_drops_total").increment(1);
        metrics::counter!("n42_network_backlog_overflow_total", "backlog" => label).increment(1);
        tracing::warn!(
            backlog = label,
            max_len,
            "reliable event backlog full, dropping newest event"
        );
        return false;
    }

    queue.push_back(item);
    true
}

/// Gossip messages a profile-1 service received and the validation result it
/// reported for each (AM36). With `validate_messages` the router keeps every
/// message until it is reported, so `received` must equal the sum of the
/// three verdicts whenever the handler is not running.
#[derive(Debug, Default)]
pub struct GossipValidationStats {
    received: std::sync::atomic::AtomicU64,
    accepted: std::sync::atomic::AtomicU64,
    rejected: std::sync::atomic::AtomicU64,
    ignored: std::sync::atomic::AtomicU64,
}

impl GossipValidationStats {
    fn record(&self, verdict: gossipsub::MessageAcceptance) {
        use std::sync::atomic::Ordering::Relaxed;
        self.received.fetch_add(1, Relaxed);
        match verdict {
            gossipsub::MessageAcceptance::Accept => self.accepted.fetch_add(1, Relaxed),
            gossipsub::MessageAcceptance::Reject => self.rejected.fetch_add(1, Relaxed),
            gossipsub::MessageAcceptance::Ignore => self.ignored.fetch_add(1, Relaxed),
        };
    }

    /// Messages received.
    pub fn received(&self) -> u64 {
        self.received.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Messages reported Accept (forwarded).
    pub fn accepted(&self) -> u64 {
        self.accepted.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Messages reported Reject.
    pub fn rejected(&self) -> u64 {
        self.rejected.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Messages reported Ignore.
    pub fn ignored(&self) -> u64 {
        self.ignored.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Messages received but not reported.
    pub fn unreported(&self) -> u64 {
        self.received() - (self.accepted() + self.rejected() + self.ignored())
    }
}

/// GossipSub on a standard-profile-1 chain (AM34 items 4-5, vector V9).
#[derive(Clone, Debug)]
struct Profile1Gossip {
    /// Decoded size cap of a gov5 block on gossip (`maxBlockBytes`, B15).
    max_block_bytes: usize,
    /// The G2 topics joined; nothing is published anywhere else.
    g2: HashSet<gossipsub::TopicHash>,
}

/// A connected peer of which nothing arrived for this long is asked for its status.
const ASK_AFTER: Duration = Duration::from_secs(5);
/// Its connection is dead when nothing arrived for this long and it dials again.
const DEAD_IF_DIALED_AFTER: Duration = Duration::from_secs(10);
/// Its connection is dead when nothing arrived for this long.
const DEAD_AFTER: Duration = Duration::from_secs(20);

/// The peer that sent what `event` tells of. One that doesn't know the status
/// request, or resets its stream, has answered as well.
fn sender_of(event: &N42BehaviourEvent) -> Option<PeerId> {
    use N42BehaviourEvent as B;
    use libp2p::request_response::Event::{Message, OutboundFailure};
    use libp2p::request_response::OutboundFailure as Failure;
    match event {
        B::Gossipsub(gossipsub::Event::Message {
            propagation_source: peer,
            ..
        })
        | B::Gossipsub(
            gossipsub::Event::Subscribed { peer_id: peer, .. }
            | gossipsub::Event::Unsubscribed { peer_id: peer, .. },
        )
        | B::Identify(libp2p::identify::Event::Received { peer_id: peer, .. })
        | B::Gov5Status(OutboundFailure {
            peer,
            error: Failure::UnsupportedProtocols | Failure::Io(_),
            ..
        })
        | B::StateSync(Message { peer, .. })
        | B::ConsensusDirect(Message { peer, .. })
        | B::BlockDirect(Message { peer, .. })
        | B::Gov5BlockPush(Message { peer, .. })
        | B::Gov5BlockByHash(Message { peer, .. })
        | B::Gov5BodiesByRange(Message { peer, .. })
        | B::Gov5BodiesByRangeV2(Message { peer, .. })
        | B::Gov5CommitQc(Message { peer, .. })
        | B::Gov5Status(Message { peer, .. })
        | B::ViewReport(Message { peer, .. })
        | B::ConsensusMsg(Message { peer, .. })
        | B::ViewCert(Message { peer, .. })
        | B::Gov5HotstuffDirect(Message { peer, .. })
        | B::TxForward(Message { peer, .. }) => Some(*peer),
        _ => None,
    }
}

impl NetworkService {
    /// Creates a new network service. Returns the service, a handle, a consensus event
    /// receiver (high-priority), and a data event receiver (lower-priority).
    ///
    /// Splitting the channels ensures that consensus messages (Vote, Proposal, CommitVote,
    /// PrepareQC, Decide, Timeout, NewView) are never queued behind high-volume data
    /// events (TxForward, BlockAnnouncement).
    pub fn new(
        swarm: Swarm<N42Behaviour>,
    ) -> Result<
        (
            Self,
            NetworkHandle,
            mpsc::Receiver<NetworkEvent>,
            mpsc::Receiver<NetworkEvent>,
        ),
        NetworkError,
    > {
        Self::new_with_options(swarm, HashMap::new(), true, None, None, None, false, None)
    }

    /// Creates a non-voting service which also subscribes to the gov5 H2 topic
    /// derived from this chain's genesis hash.
    pub fn new_gov5_h2_observer(
        swarm: Swarm<N42Behaviour>,
        chain_id: u64,
        genesis_hash: B256,
    ) -> Result<
        (
            Self,
            NetworkHandle,
            mpsc::Receiver<NetworkEvent>,
            mpsc::Receiver<NetworkEvent>,
        ),
        NetworkError,
    > {
        Self::new_with_options(
            swarm,
            HashMap::new(),
            true,
            Some(gov5_h2_topic(genesis_hash)),
            Some(gov5_block_topic(genesis_hash)),
            Some(H2V4ChainIdentity {
                chain_id,
                genesis_hash,
            }),
            false,
            None,
        )
    }

    /// [`Self::new_gov5_h2_observer`] on a standard-profile-1 chain whose
    /// blocks are at most `max_block_bytes` (B15): only the G2 topics are
    /// joined (AM34 items 4-5) and gov5 blocks up to that size are taken
    /// from gossip (V9). The swarm must be built with the same bound
    /// ([`crate::TransportConfig::profile1_max_block_bytes`]).
    pub fn new_profile1_observer(
        swarm: Swarm<N42Behaviour>,
        chain_id: u64,
        genesis_hash: B256,
        max_block_bytes: u64,
    ) -> Result<
        (
            Self,
            NetworkHandle,
            mpsc::Receiver<NetworkEvent>,
            mpsc::Receiver<NetworkEvent>,
        ),
        NetworkError,
    > {
        Self::new_with_options(
            swarm,
            HashMap::new(),
            true,
            Some(gov5_h2_topic(genesis_hash)),
            Some(gov5_block_topic(genesis_hash)),
            Some(H2V4ChainIdentity {
                chain_id,
                genesis_hash,
            }),
            false,
            Some(max_block_bytes),
        )
    }

    /// Creates a voting H2-v4 network endpoint. Unlike observer mode, inbound
    /// H2-v4 frames use the high-priority consensus channel and outbound H2-v4
    /// publication is enabled. The caller must still enable the matching
    /// consensus signing profile before processing messages.
    pub fn new_gov5_h2_participant(
        swarm: Swarm<N42Behaviour>,
        expected_validator_peer_ids: HashMap<u32, PeerId>,
        allow_deterministic_peer_ids: bool,
        chain_id: u64,
        genesis_hash: B256,
    ) -> Result<
        (
            Self,
            NetworkHandle,
            mpsc::Receiver<NetworkEvent>,
            mpsc::Receiver<NetworkEvent>,
        ),
        NetworkError,
    > {
        Self::new_with_options(
            swarm,
            expected_validator_peer_ids,
            allow_deterministic_peer_ids,
            Some(gov5_h2_topic(genesis_hash)),
            Some(gov5_block_topic(genesis_hash)),
            Some(H2V4ChainIdentity {
                chain_id,
                genesis_hash,
            }),
            true,
            None,
        )
    }

    /// [`Self::new_gov5_h2_participant`] on a standard-profile-1 chain whose
    /// blocks are at most `max_block_bytes` (B15): only the G2 topics are
    /// joined (AM34 items 4-5), nothing is published elsewhere, and gov5
    /// blocks up to that size travel on gossip (V9). The swarm must be built
    /// with the same bound ([`crate::TransportConfig::profile1_max_block_bytes`]).
    pub fn new_profile1_participant(
        swarm: Swarm<N42Behaviour>,
        expected_validator_peer_ids: HashMap<u32, PeerId>,
        allow_deterministic_peer_ids: bool,
        chain_id: u64,
        genesis_hash: B256,
        max_block_bytes: u64,
    ) -> Result<
        (
            Self,
            NetworkHandle,
            mpsc::Receiver<NetworkEvent>,
            mpsc::Receiver<NetworkEvent>,
        ),
        NetworkError,
    > {
        Self::new_with_options(
            swarm,
            expected_validator_peer_ids,
            allow_deterministic_peer_ids,
            Some(gov5_h2_topic(genesis_hash)),
            Some(gov5_block_topic(genesis_hash)),
            Some(H2V4ChainIdentity {
                chain_id,
                genesis_hash,
            }),
            true,
            Some(max_block_bytes),
        )
    }

    pub fn new_with_expected_validator_peer_ids(
        swarm: Swarm<N42Behaviour>,
        expected_validator_peer_ids: HashMap<u32, PeerId>,
        allow_deterministic_peer_ids: bool,
    ) -> Result<
        (
            Self,
            NetworkHandle,
            mpsc::Receiver<NetworkEvent>,
            mpsc::Receiver<NetworkEvent>,
        ),
        NetworkError,
    > {
        Self::new_with_options(
            swarm,
            expected_validator_peer_ids,
            allow_deterministic_peer_ids,
            None,
            None,
            None,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_options(
        mut swarm: Swarm<N42Behaviour>,
        expected_validator_peer_ids: HashMap<u32, PeerId>,
        allow_deterministic_peer_ids: bool,
        gov5_h2_observer_topic: Option<gossipsub::IdentTopic>,
        gov5_block_observer_topic: Option<gossipsub::IdentTopic>,
        h2_v4_identity: Option<H2V4ChainIdentity>,
        h2_v4_participant: bool,
        profile1_max_block_bytes: Option<u64>,
    ) -> Result<
        (
            Self,
            NetworkHandle,
            mpsc::Receiver<NetworkEvent>,
            mpsc::Receiver<NetworkEvent>,
        ),
        NetworkError,
    > {
        let (command_tx, command_rx) = mpsc::channel(8192);
        let (priority_tx, priority_rx) = mpsc::channel(2048);
        let (consensus_event_tx, consensus_event_rx) = mpsc::channel(2048);
        let (event_tx, event_rx) = mpsc::channel(8192);

        let topics = [
            consensus_topic(),
            block_announce_topic(),
            verification_receipts_topic(),
            blob_sidecar_topic(),
        ];
        // Profile 1 (AM34 items 4-5): the G2 topics only, joined below; none
        // of the native `/n42/*/1` topics.
        let profile1 = match (profile1_max_block_bytes, h2_v4_identity) {
            (None, _) => None,
            (Some(max_block_bytes), Some(identity)) => Some(Profile1Gossip {
                max_block_bytes: usize::try_from(max_block_bytes).unwrap_or(usize::MAX),
                g2: crate::gossipsub::profile1::g2_topics(identity.genesis_hash, h2_v4_participant)
                    .iter()
                    .map(|topic| topic.hash())
                    .collect(),
            }),
            (Some(_), None) => {
                return Err(NetworkError::Subscribe(
                    "a profile-1 service needs the chain's H2-v4 identity".to_owned(),
                ));
            }
        };
        for topic in &topics {
            if profile1.is_some() {
                break;
            }
            swarm
                .behaviour_mut()
                .gossipsub
                .subscribe(topic)
                .map_err(|e| NetworkError::Subscribe(e.to_string()))?;
        }
        if let Some(topic) = gov5_h2_observer_topic.as_ref() {
            swarm
                .behaviour_mut()
                .gossipsub
                .subscribe(topic)
                .map_err(|e| NetworkError::Subscribe(e.to_string()))?;
            tracing::info!(topic = %topic.hash(), "subscribed to legacy gov5 H2 observer topic");
        }
        if let Some(topic) = gov5_block_observer_topic.as_ref() {
            swarm
                .behaviour_mut()
                .gossipsub
                .subscribe(topic)
                .map_err(|e| NetworkError::Subscribe(e.to_string()))?;
            tracing::info!(topic = %topic.hash(), "subscribed to gov5 block observer topic");
        }
        // Transaction gossip is a participant's business: an observer seals
        // nothing and takes no submissions to pass on.
        let gov5_tx_topic = h2_v4_identity
            .filter(|_| h2_v4_participant)
            .map(|identity| gov5_tx_topic(identity.genesis_hash));
        if let Some(topic) = gov5_tx_topic.as_ref() {
            swarm
                .behaviour_mut()
                .gossipsub
                .subscribe(topic)
                .map_err(|e| NetworkError::Subscribe(e.to_string()))?;
            tracing::info!(topic = %topic.hash(), "subscribed to gov5 transaction topic");
        }
        let gov5_tx_topic_hash = gov5_tx_topic.as_ref().map(|topic| topic.hash());
        let h2_v4_observer_topic = h2_v4_identity.map(|_| h2_v4_topic());
        let gov5_status = h2_v4_identity.map(|identity| Gov5Status {
            genesis_hash: identity.genesis_hash,
            current_height: 0,
        });
        if let Some(topic) = h2_v4_observer_topic.as_ref() {
            swarm
                .behaviour_mut()
                .gossipsub
                .subscribe(topic)
                .map_err(|e| NetworkError::Subscribe(e.to_string()))?;
            tracing::info!(topic = %topic.hash(), "subscribed to H2-v4 observer topic");
        }

        let [
            consensus,
            block_announce,
            verification,
            blob_sidecar,
        ] = topics;
        let consensus_topic_hash = consensus.hash();
        let block_announce_topic_hash = block_announce.hash();
        let verification_receipts_topic_hash = verification.hash();
        let blob_sidecar_topic_hash = blob_sidecar.hash();
        let gov5_h2_topic_hash = gov5_h2_observer_topic.map(|topic| topic.hash());
        let gov5_block_topic_hash = gov5_block_observer_topic.map(|topic| topic.hash());
        let h2_v4_topic_hash = h2_v4_observer_topic.map(|topic| topic.hash());

        let validator_peer_map = Arc::new(RwLock::new(HashMap::new()));
        let view_cert_committee = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let consensus_msg_config = ConsensusMsgShared::default();
        let (consensus_msg_checked_tx, consensus_msg_checked_rx) = mpsc::unbounded_channel();
        let handle = NetworkHandle {
            command_tx,
            priority_tx,
            validator_peer_map: validator_peer_map.clone(),
            view_cert_committee: view_cert_committee.clone(),
            consensus_msg_config: consensus_msg_config.clone(),
        };

        let reconnection = ReconnectionManager::of(*swarm.local_peer_id());
        let service = Self {
            swarm,
            command_rx,
            priority_rx,
            consensus_event_tx,
            event_tx,
            pending_reliable_events: VecDeque::new(),
            pending_data_events: VecDeque::new(),
            arrivals: Default::default(),
            lane_blocks: Default::default(),
            consensus_topic_hash,
            gov5_h2_topic_hash,
            gov5_block_topic_hash,
            gov5_tx_topic,
            gov5_tx_topic_hash,
            h2_v4_topic_hash,
            h2_v4_identity,
            h2_v4_participant,
            profile1,
            profile1_committed_view: None,
            gossip_validation: Arc::default(),
            gov5_status,
            pending_gov5_status_peers: HashSet::new(),
            gov5_chain_authenticated_peers: HashSet::new(),
            gov5_canonical_blocks: None,
            gov5_range_quotas: HashMap::new(),
            pending_gov5_ranges: HashMap::new(),
            pending_gov5_range_requests: HashMap::new(),
            pending_gov5_range_v2s: HashMap::new(),
            pending_gov5_range_v2_requests: HashMap::new(),
            gov5_range_v2_peers: HashSet::new(),
            gov5_commit_qc_peers: HashSet::new(),
            gov5_range_v1_only: HashMap::new(),
            gov5_committed_qc: None,
            gov5_commit_qc_windows: HashMap::new(),
            pending_gov5_commit_qcs: HashMap::new(),
            pending_gov5_commit_qc_requests: HashMap::new(),
            view_report_serving: h2_v4_participant && profile1_max_block_bytes.is_some(),
            view_report_queue: ServeQueue::default(),
            pending_view_report_requests: HashMap::new(),
            view_report_penalties: HashMap::new(),
            view_cert_gate: crate::view_cert::ViewCertServeGate::default(),
            view_cert_committee,
            view_cert_refusal_log: HashMap::new(),
            pending_view_cert_requests: HashMap::new(),
            view_cert_penalties: HashMap::new(),
            consensus_msg_serving: h2_v4_participant && profile1_max_block_bytes.is_some(),
            consensus_msg_member: false,
            consensus_msg_config,
            consensus_msg_receiver: crate::consensus_msg::ConsensusMsgReceiver::with_peer_limit(
                consensus_msg_backstop_peers(),
            ),
            consensus_msg_sender: crate::consensus_msg::ConsensusMsgSender::default(),
            consensus_msg_slots: crate::consensus_msg::verify_slots(),
            check_threads: checks::CheckThreads::new(),
            consensus_msg_checked_tx,
            consensus_msg_checked_rx,
            message_checks: None,
            block_checks: None,
            block_refusal_logged: None,
            unsent: unsent::Unsent::default(),
            keep_unsent: false,
            pending_consensus_msg_sends: HashMap::new(),
            block_announce_topic_hash,
            blob_sidecar_topic_hash,
            verification_receipts_topic_hash,
            pending_sync_channels: HashMap::new(),
            pending_block_direct_requests: HashMap::new(),
            outbound_block_direct_transfers: HashMap::new(),
            inbound_block_direct_transfers: HashMap::new(),
            queued_block_direct_by_peer: HashMap::new(),
            block_direct_digest_cache: BlockDirectDigestCache::default(),
            pending_gov5_block_requests: HashMap::new(),
            recent_gov5_block_requests: HashMap::new(),
            recent_gov5_block_fulfilled: HashMap::new(),
            gov5_block_by_hash_peers: HashSet::new(),
            state_sync_peers: HashSet::new(),
            block_direct_peers: HashSet::new(),
            tuned_quic_udp_ports: HashSet::new(),
            peer_allowlist_watch: None,
            peer_allowlist_refused: HashMap::new(),
            peer_allowlist_refused_warned_at: None,
            peer_allowlist_refused_others: 0,
            heard: HashMap::new(),
            over_limit_logged: HashMap::new(),
            closed_dead: HashMap::new(),
            gov5_served_blocks: HashMap::new(),
            gov5_served_block_order: VecDeque::new(),
            sync_request_windows: HashMap::new(),
            next_sync_id: 0,
            expected_validator_peer_ids,
            validator_peer_map,
            peer_validator_map: HashMap::new(),
            authenticated_validator_peer_map: HashMap::new(),
            authenticated_peer_validator_map: HashMap::new(),
            reconnection,
            identify_private: crate::transport::identify_addrs_private(),
            gossip_stalls: StallTracker::default(),
            #[cfg(feature = "test-hooks")]
            gossip_oversize_at: None,
            allow_deterministic_peer_ids,
            recent_block_announcements: RecentBlockAnnouncementDedup::default(),
            my_validator_index: None,
            validator_count: 0,
            unbound_signed_validators: false,
            gov5_hotstuff_direct_peers: HashSet::new(),
            gov5_block_push_peers: HashSet::new(),
        };

        Ok((service, handle, consensus_event_rx, event_rx))
    }

    /// Overrides the `N42_H2_IDENTIFY_PRIVATE` address policy read from the
    /// environment. Pair it with the same `TransportConfig::identify_private`
    /// on the swarm this service was built from.
    pub fn set_identify_private(&mut self, on: bool) {
        self.identify_private = on;
    }

    /// Installs the persistent canonical-chain source used to answer Gov5
    /// `bodies_by_range` requests. Interop services advertise the protocol but
    /// reject requests until this source is present.
    pub fn set_gov5_canonical_block_reader(&mut self, reader: Gov5CanonicalBlockReader) {
        if let Some(qc) = self
            .gov5_committed_qc
            .as_deref()
            .and_then(|wire| crate::h2_wire::decode_h2_qc(wire).ok())
        {
            reader.note_committed(qc.block_hash);
        }
        self.gov5_canonical_blocks = Some(reader);
    }

    /// Profile 1 only: a validator (or follower) whose genesis carries no
    /// validator PeerId bindings trusts BLS-signed H2-v4 messages instead of
    /// transport identities. Direct `hotstuff_direct` and `block_push`
    /// requests are then accepted from any connected peer (the engine verifies
    /// the signature, the import gate the leader seal), and this node's own
    /// direct fan-out reaches every connected peer that supports the protocol.
    ///
    /// Refused when bindings exist (or deterministic ids are allowed), or
    /// outside H2-v4 participant mode, so other chains keep transport-level
    /// validator authentication.
    pub fn trust_signed_messages_without_peer_bindings(&mut self) -> eyre::Result<()> {
        if !self.h2_v4_participant {
            return Err(eyre::eyre!(
                "unbound signed-message trust requires the H2-v4 participant network"
            ));
        }
        if !self.expected_validator_peer_ids.is_empty() || self.allow_deterministic_peer_ids {
            return Err(eyre::eyre!(
                "unbound signed-message trust is only for a validator set without PeerId bindings"
            ));
        }
        self.unbound_signed_validators = true;
        Ok(())
    }

    /// Whether this service trusts BLS-signed messages from unbound peers.
    pub fn trusts_signed_messages_without_peer_bindings(&self) -> bool {
        self.unbound_signed_validators
    }

    fn gov5_direct_inbound_authorized(&self, peer: PeerId) -> bool {
        self.unbound_signed_validators
            || gov5_direct_source_authorized(
                peer,
                self.reconnection.is_trusted(&peer),
                &self.peer_validator_map,
                &self.authenticated_peer_validator_map,
            )
    }

    fn h2_v4_direct_peers(&self, protocol_peers: &HashSet<PeerId>) -> Vec<PeerId> {
        let routed = self.validator_peer_map.read().unwrap_or_else(|error| {
            tracing::warn!(%error, "validator_peer_map poisoned, recovering");
            error.into_inner()
        });
        h2_v4_direct_fanout_peers(
            self.unbound_signed_validators,
            &routed,
            self.my_validator_index,
            protocol_peers,
        )
    }

    fn current_gov5_status(&self) -> Option<Gov5Status> {
        let mut status = self.gov5_status?;
        if let Some(reader) = self.gov5_canonical_blocks.as_ref() {
            match reader.best_block_number() {
                Ok(height) => status.current_height = height,
                Err(error) => {
                    tracing::warn!(
                        target: "n42::interop::range",
                        %error,
                        "failed to read canonical head for Gov5 status; refusing stale status"
                    );
                    return None;
                }
            }
        }
        Some(status)
    }

    pub fn listen_on(&mut self, addr: Multiaddr) -> Result<(), NetworkError> {
        self.swarm
            .listen_on(addr)
            .map(|_| ())
            .map_err(|e| NetworkError::Listen(e.to_string()))
    }

    /// This node's PeerId.
    pub fn local_peer_id(&self) -> PeerId {
        *self.swarm.local_peer_id()
    }

    /// Drives the swarm until a listen address is ready (tests; before
    /// [`Self::run`]).
    #[doc(hidden)]
    pub async fn wait_for_listen_addr(&mut self, timeout: Duration) -> Option<Multiaddr> {
        tokio::time::timeout(timeout, async {
            loop {
                if let libp2p::swarm::SwarmEvent::NewListenAddr { address, .. } =
                    self.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .ok()
    }

    pub fn dial(&mut self, addr: Multiaddr) -> Result<(), NetworkError> {
        self.swarm
            .dial(addr)
            .map_err(|e| NetworkError::Dial(e.to_string()))
    }

    /// Runs the event loop. Should be spawned as a background task.
    pub async fn run(mut self) {
        tracing::info!("network service started");
        if self.profile1.is_some() && self.block_checks.is_none() {
            tracing::info!(target: "n42::interop::block",
                "this node has no member sets: it takes blocks of the topic for itself and does not pass them on");
        }

        let mut reconnect_interval = interval(Duration::from_secs(5));
        reconnect_interval.tick().await;
        // Finer than the first retry's random part, which it would round away.
        let mut redial_interval = interval(Duration::from_secs(1));
        redial_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The top of the loop has work of the clock.
        let mut wake_interval = interval(checks::WAKE_EVERY);
        wake_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut dht_refresh_interval = interval(Duration::from_secs(300));
        dht_refresh_interval.tick().await;

        if let Some(kad) = self.swarm.behaviour_mut().kademlia.as_mut()
            && let Err(e) = kad.bootstrap()
        {
            tracing::debug!(error = ?e, "kademlia bootstrap skipped (no known peers yet)");
        }

        loop {
            // Gov5 gives an inbound peer ten seconds to initiate Status. Flush
            // this immediately after ConnectionEstablished, ahead of catch-up
            // queues that can remain continuously non-empty.
            self.ask_for_status();

            // A full consumer channel must not suspend the only task polling
            // the swarm. Retain the front event and retry on the next tick.
            while let Some(event) = self.pending_reliable_events.pop_front() {
                match self.consensus_event_tx.try_send(event) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(event)) => {
                        self.pending_reliable_events.push_front(event);
                        break;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        metrics::counter!("n42_network_event_drops_total").increment(1);
                        tracing::warn!(
                            "consensus event channel closed while draining reliable backlog"
                        );
                        self.pending_reliable_events.clear();
                        break;
                    }
                }
            }

            while let Some(event) = self.pending_data_events.pop_front() {
                match self.event_tx.try_send(event) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(event)) => {
                        self.pending_data_events.push_front(event);
                        break;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        metrics::counter!("n42_network_event_drops_total").increment(1);
                        tracing::warn!("data event channel closed while draining reliable backlog");
                        self.pending_data_events.clear();
                        break;
                    }
                }
            }

            // Preserve a short priority burst, then force one swarm poll when
            // it is ready so command intake cannot starve connection progress.
            for _ in 0..MAX_PRIORITY_COMMANDS_PER_TICK {
                let Ok(cmd) = self.priority_rx.try_recv() else {
                    break;
                };
                self.handle_command(cmd);
            }

            self.keep_checks_going();
            self.answer_tickets();
            self.offer_unsent(Instant::now());

            tokio::select! {
                // Swarm first after the bounded command burst. If it is not
                // ready, priority commands still win over the normal lane.
                biased;

                event = self.swarm.select_next_some() => {
                    self.handle_swarm_event(event);
                }
                cmd = async {
                    if self.priority_rx.is_closed() && self.priority_rx.is_empty() {
                        std::future::pending::<Option<NetworkCommand>>().await
                    } else {
                        self.priority_rx.recv().await
                    }
                } => {
                    match cmd {
                        Some(command) => self.handle_command(command),
                        None => {
                            tracing::debug!("priority command channel closed");
                        }
                    }
                }
                cmd = self.command_rx.recv() => {
                    match cmd {
                        Some(command) => self.handle_command(command),
                        None => {
                            tracing::info!("command channel closed, shutting down");
                            break;
                        }
                    }
                }
                (work, found) = checks::finished(&mut self.message_checks) => {
                    self.finish_check(work, found);
                }
                done = block_topic::judged(&mut self.block_checks) => {
                    if let Some(done) = done {
                        self.finish_block(done);
                    }
                }
                _ = wake_interval.tick() => {}
                Some(checked) = self.consensus_msg_checked_rx.recv() => {
                    self.finish_consensus_msg(checked);
                }
                _ = reconnect_interval.tick() => {
                    #[cfg(feature = "test-hooks")]
                    self.maybe_publish_gossip_oversize();
                    self.check_peer_allowlist();
                    self.close_dead_links();
                }
                _ = redial_interval.tick() => self.reconnect_due_peers(),
                _ = dht_refresh_interval.tick() => {
                    if let Some(kad) = self.swarm.behaviour_mut().kademlia.as_mut() {
                        kad.get_closest_peers(PeerId::random());
                        tracing::debug!("kademlia DHT refresh");
                    }
                }
            }
        }
    }

    /// Dials every registered peer whose reconnect backoff has expired, at the
    /// address the reconnection manager holds for it.
    /// Flood ruling phase 1: watches the configured list (empty list, a
    /// member unconnected for more than a minute) on the 5 s tick.
    pub fn set_peer_allowlist_watch(&mut self, watch: crate::peer_allowlist::AllowlistWatch) {
        self.peer_allowlist_watch = Some(watch);
        self.check_peer_allowlist();
    }

    fn check_peer_allowlist(&mut self) {
        self.warn_allowlist_refusals();
        let Some(watch) = self.peer_allowlist_watch.as_mut() else {
            return;
        };
        let swarm = &self.swarm;
        let alarms = watch.tick(std::time::Instant::now(), |peer| swarm.is_connected(peer));
        let allowed = swarm
            .behaviour()
            .peer_allowlist
            .as_ref()
            .map_or(0, |list| list.allowed_peers().len());
        metrics::gauge!("n42_peer_allowlist_peers").set(allowed as f64);
        metrics::gauge!("n42_peer_allowlist_members_unconnected").set(watch.unconnected() as f64);
        for alarm in alarms {
            match alarm {
                crate::peer_allowlist::Alarm::NoList => tracing::error!(
                    target: "n42::net::allowlist",
                    members_env = crate::peer_allowlist::MEMBERS_ENV,
                    extra_env = crate::peer_allowlist::EXTRA_ENV,
                    "Profile-1 validator without a peer allowlist: any peer can connect (flood ruling phase 1)"
                ),
                crate::peer_allowlist::Alarm::MemberUnconnected {
                    peer,
                    index,
                    for_secs,
                } => {
                    tracing::error!(
                        target: "n42::net::allowlist",
                        validator_index = index.map_or_else(|| "-".to_string(), |i| i.to_string()),
                        %peer,
                        for_secs,
                        "configured member unconnected for over a minute (stale peer id in the allowlist?)"
                    )
                }
            }
        }
    }

    /// One WARN line per minute at most for the connections the allowlist
    /// refused (count and up to 8 peers), never one line per connection.
    fn warn_allowlist_refusals(&mut self) {
        if self.peer_allowlist_refused.is_empty() && self.peer_allowlist_refused_others == 0 {
            return;
        }
        let now = std::time::Instant::now();
        if self
            .peer_allowlist_refused_warned_at
            .is_some_and(|at| now.duration_since(at) < crate::peer_allowlist::EMPTY_ERROR_EVERY)
        {
            return;
        }
        self.peer_allowlist_refused_warned_at = Some(now);
        let refused = std::mem::take(&mut self.peer_allowlist_refused);
        let others = std::mem::take(&mut self.peer_allowlist_refused_others);
        let total: u64 = refused.values().sum::<u64>() + others;
        let mut top: Vec<_> = refused.into_iter().collect();
        top.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let peers = top
            .iter()
            .take(8)
            .map(|((direction, peer), count)| {
                format!(
                    "{direction}:{}x{count}",
                    peer.map_or_else(|| "?".to_string(), |p| p.to_string())
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        tracing::warn!(
            target: "n42::net::allowlist",
            total,
            distinct = top.len(),
            others,
            peers,
            "connections refused by the peer allowlist since the last report"
        );
    }

    /// Counts a connection the allowlist refused.
    fn count_allowlist_refusal(
        &mut self,
        direction: &'static str,
        peer: Option<PeerId>,
        cause: &libp2p::swarm::ConnectionDenied,
    ) {
        if cause
            .downcast_ref::<libp2p::allow_block_list::NotAllowed>()
            .is_some()
        {
            metrics::counter!("n42_peer_allowlist_refused_total", "direction" => direction)
                .increment(1);
            // Second review point 3: a fresh key per handshake adds an entry
            // per handshake; past the cap the rest is one "others" count.
            let key = (direction, peer);
            if self.peer_allowlist_refused.len() < crate::peer_allowlist::REFUSED_TRACKED_MAX
                || self.peer_allowlist_refused.contains_key(&key)
            {
                *self.peer_allowlist_refused.entry(key).or_default() += 1;
            } else {
                self.peer_allowlist_refused_others += 1;
            }
            tracing::debug!(target: "n42::net::allowlist", ?peer, direction, "connection refused: peer not on the allowlist");
        }
    }

    fn ask_for_status(&mut self) {
        if let Some(status) = self.current_gov5_status() {
            for peer_id in std::mem::take(&mut self.pending_gov5_status_peers) {
                if self.swarm.is_connected(&peer_id) {
                    let request_id = self
                        .swarm
                        .behaviour_mut()
                        .gov5_status
                        .send_request(&peer_id, status);
                    tracing::debug!(%peer_id, %request_id, "queued gov5 Status request");
                }
            }
        }
    }

    /// A dead connection stays until the kernel gives it up, and as one per peer
    /// is allowed, its peer is shut out for so long. So a peer of which nothing
    /// arrives is asked for its status, and closed when that brings nothing. A
    /// message counts when it is complete; the answer has its own stream, so it
    /// comes beside a large transfer.
    fn close_dead_links(&mut self) {
        if self.current_gov5_status().is_none() {
            return;
        }
        let mut dead = Vec::new();
        for (peer, at) in &self.heard {
            match at.elapsed() {
                silent if silent >= DEAD_AFTER => dead.push(*peer),
                silent if silent >= ASK_AFTER => drop(self.pending_gov5_status_peers.insert(*peer)),
                _ => {}
            }
        }
        for peer_id in dead {
            self.close_dead_link(peer_id);
        }
    }

    /// Closes the connection of a silent peer, once in [`DEAD_AFTER`] for each.
    fn close_dead_link(&mut self, peer_id: PeerId) {
        self.closed_dead.retain(|_, at| at.elapsed() < DEAD_AFTER);
        if let std::collections::hash_map::Entry::Vacant(closed) = self.closed_dead.entry(peer_id) {
            closed.insert(Instant::now());
            tracing::warn!(%peer_id, "nothing arrives from the peer; connection closed");
            let _ = self.swarm.disconnect_peer_id(peer_id);
        }
    }

    /// A connection refused for a limit. A peer that dials again has lost the one
    /// it had: if nothing arrives there, it is closed, and the next dial gets in.
    fn on_over_limit(&mut self, peer: Option<PeerId>, cause: &libp2p::swarm::ConnectionDenied) {
        let (Some(peer_id), Some(limit)) = (
            peer,
            cause.downcast_ref::<libp2p::connection_limits::Exceeded>(),
        ) else {
            return;
        };
        let silent = self.heard.get(&peer_id).map(|at| at.elapsed());
        self.over_limit_logged
            .retain(|_, at| at.elapsed() < Duration::from_secs(60));
        if self.over_limit_logged.len() < crate::peer_allowlist::REFUSED_TRACKED_MAX
            && !self.over_limit_logged.contains_key(&peer_id)
        {
            self.over_limit_logged.insert(peer_id, Instant::now());
            tracing::warn!(%peer_id, %limit, ?silent, "connection refused");
        }
        if silent.is_some_and(|silent| silent >= DEAD_IF_DIALED_AFTER) {
            self.close_dead_link(peer_id);
        }
    }

    fn reconnect_due_peers(&mut self) {
        let to_reconnect = self.reconnection.peers_to_reconnect();
        for (peer_id, addr) in to_reconnect {
            tracing::debug!(%peer_id, %addr, "attempting reconnection");
            metrics::counter!("n42_reconnection_attempts").increment(1);
            if self.identify_private {
                // A failed dial drops the address from the behaviours' caches;
                // restore it so request-response dials by peer id still have
                // the static address (and only that one).
                self.swarm.add_peer_address(peer_id, addr.clone());
            }
            if let Err(e) = self.swarm.dial(addr.clone()) {
                tracing::debug!(%peer_id, %addr, error = %e, "reconnect dial failed");
                self.reconnection.on_dial_failure(&peer_id);
            }
        }
    }

    /// A peer whose gossipsub send queue stays full is not draining at all
    /// (14c: its inbound stream was half-closed after a decode failure and
    /// this side's writes wait forever). Close its connections so the
    /// reconnection loop dials it again with a fresh queue and streams.
    /// Arms the oversized-frame test hook (AM41): `after` from now, publish
    /// one frame larger than every peer's size cap on the gov5 block topic.
    #[cfg(feature = "test-hooks")]
    pub fn arm_gossip_oversize(&mut self, after: Duration) {
        self.gossip_oversize_at = Some(std::time::Instant::now() + after);
    }

    #[cfg(feature = "test-hooks")]
    fn maybe_publish_gossip_oversize(&mut self) {
        let Some(at) = self.gossip_oversize_at else {
            return;
        };
        if std::time::Instant::now() < at {
            return;
        }
        self.gossip_oversize_at = None;
        let Some(topic) = self.gov5_block_topic_hash.clone() else {
            tracing::warn!(target: "n42::net::test_hooks", "oversized frame: no gov5 block topic");
            return;
        };
        let size = self.gov5_block_gossip_wire_cap() + 64 * 1024;
        let result = self.swarm.behaviour_mut().gossipsub.publish(topic, vec![0xA5; size]);
        tracing::warn!(target: "n42::net::test_hooks", size, ?result, "TEST HOOK: published an oversized gossip frame");
    }

    fn handle_gossipsub_slow_peer(&mut self, peer_id: PeerId, failed: gossipsub::FailedMessages) {
        metrics::counter!("n42_gossipsub_slow_peer_reports_total").increment(1);
        let dropped = failed.priority.saturating_add(failed.non_priority);
        match self.gossip_stalls.on_slow_peer(peer_id, dropped, Instant::now()) {
            StallVerdict::Wait => {
                tracing::debug!(%peer_id, priority = failed.priority, non_priority = failed.non_priority, "gossipsub send queue full for peer");
            }
            StallVerdict::Reset { stalled_for, dropped } => {
                tracing::warn!(
                    %peer_id,
                    stalled_ms = stalled_for.as_millis() as u64,
                    dropped,
                    "gossipsub send queue to peer stalled; closing its connections to reset the link"
                );
                metrics::counter!("n42_gossipsub_stalled_peer_resets_total").increment(1);
                if self.swarm.disconnect_peer_id(peer_id).is_err() {
                    tracing::debug!(%peer_id, "stalled gossipsub peer was already disconnected");
                }
            }
        }
    }

    fn handle_swarm_event(&mut self, event: SwarmEvent<N42BehaviourEvent>) {
        if let SwarmEvent::Behaviour(event) = &event
            && let Some(at) = sender_of(event).and_then(|peer| self.heard.get_mut(&peer))
        {
            *at = Instant::now();
        }
        match event {
            SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(gossipsub::Event::Message {
                propagation_source,
                message,
                message_id,
            })) => {
                self.handle_gossipsub_message(propagation_source, message_id, message);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(gossipsub::Event::Subscribed {
                peer_id,
                topic,
            })) => {
                tracing::debug!(%peer_id, %topic, "peer subscribed to topic");
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(gossipsub::Event::SlowPeer {
                peer_id,
                failed_messages,
            })) => {
                self.handle_gossipsub_slow_peer(peer_id, failed_messages);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::StateSync(event)) => {
                self.handle_state_sync_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusDirect(event)) => {
                self.handle_consensus_direct_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::BlockDirect(event)) => {
                self.handle_block_direct_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gov5BlockPush(event)) => {
                self.handle_gov5_block_push_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gov5BlockByHash(event)) => {
                self.handle_gov5_block_by_hash_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gov5BodiesByRange(event)) => {
                self.handle_gov5_bodies_by_range_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gov5BodiesByRangeV2(event)) => {
                self.handle_gov5_bodies_by_range_v2_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gov5CommitQc(event)) => {
                self.handle_gov5_commit_qc_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gov5Status(event)) => {
                self.handle_gov5_status_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::ViewReport(event)) => {
                self.handle_view_report_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusMsg(event)) => {
                self.handle_consensus_msg_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::ViewCert(event)) => {
                self.handle_view_cert_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Gov5HotstuffDirect(event)) => {
                self.handle_gov5_hotstuff_direct_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::TxForward(event)) => {
                self.handle_tx_forward_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Identify(
                libp2p::identify::Event::Received { peer_id, info, .. },
            )) => {
                self.handle_identify_event(peer_id, info);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::Kademlia(event)) => {
                self.handle_kademlia_event(event);
            }
            SwarmEvent::Behaviour(N42BehaviourEvent::ConnectionLimits(event)) => match event {},
            SwarmEvent::Behaviour(N42BehaviourEvent::PeerAllowlist(event)) => match event {},
            SwarmEvent::Behaviour(N42BehaviourEvent::Mdns(event)) => {
                self.handle_mdns_event(event);
            }
            SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                self.note_connected(peer_id);
                self.heard.insert(peer_id, Instant::now());
                tracing::info!(%peer_id, "peer connected");
                metrics::gauge!("n42_active_peer_connections").increment(1.0);
                self.reconnection.on_connected(&peer_id);
                // AM42: a reconnected peer's entries are a connected peer's
                // budget again (never evicted for another peer).
                self.consensus_msg_receiver.peer_connected(&peer_id);
                if let Some(validator_index) = self.route_expected_validator_peer(peer_id) {
                    tracing::info!(
                        %peer_id,
                        validator_index,
                        "routed connected peer using expected validator binding"
                    );
                }
                if self.gov5_status.is_some() {
                    self.pending_gov5_status_peers.insert(peer_id);
                }
                self.emit_event(NetworkEvent::PeerConnected(peer_id));
            }
            SwarmEvent::ConnectionClosed {
                peer_id,
                num_established,
                ..
            } => {
                tracing::info!(%peer_id, "peer disconnected");
                metrics::gauge!("n42_active_peer_connections").decrement(1.0);
                self.reconnection.on_disconnected(&peer_id);
                if num_established == 0 {
                    self.heard.remove(&peer_id);
                    self.gossip_stalls.on_disconnected(&peer_id);
                }
                self.pending_gov5_status_peers.remove(&peer_id);
                self.gov5_block_by_hash_peers.remove(&peer_id);
                if num_established == 0 {
                    self.consensus_msg_receiver
                        .forget_peer_at(&peer_id, Instant::now());
                    self.consensus_msg_sender.forget_peer(&peer_id);
                }
                // Identify runs once per connection: keep the direct fan-out
                // capability while another connection to the peer remains.
                if num_established == 0 {
                    self.gov5_hotstuff_direct_peers.remove(&peer_id);
                    self.gov5_block_push_peers.remove(&peer_id);
                }
                self.gov5_chain_authenticated_peers.remove(&peer_id);
                self.gov5_range_quotas.remove(&peer_id);
                self.pending_gov5_ranges
                    .retain(|_, pending_peer| *pending_peer != peer_id);
                self.pending_gov5_range_v2s
                    .retain(|_, pending_peer| *pending_peer != peer_id);
                self.pending_gov5_commit_qcs
                    .retain(|_, pending_peer| *pending_peer != peer_id);
                self.gov5_commit_qc_windows.remove(&peer_id);
                if num_established == 0 {
                    self.gov5_range_v2_peers.remove(&peer_id);
                    self.gov5_commit_qc_peers.remove(&peer_id);
                }
                self.state_sync_peers.remove(&peer_id);
                self.block_direct_peers.remove(&peer_id);
                self.outbound_block_direct_transfers.remove(&peer_id);
                self.inbound_block_direct_transfers
                    .retain(|(peer, _), _| *peer != peer_id);
                self.queued_block_direct_by_peer.remove(&peer_id);
                let queued_total = self
                    .queued_block_direct_by_peer
                    .values()
                    .map(VecDeque::len)
                    .sum::<usize>();
                metrics::gauge!("n42_block_direct_queued").set(queued_total as f64);
                self.sync_request_windows.remove(&peer_id);
                self.clear_validator_mapping_for_peer(&peer_id);
                self.clear_authenticated_validator_peer(&peer_id);
                self.emit_event(NetworkEvent::PeerDisconnected(peer_id));
            }
            SwarmEvent::OutgoingConnectionError {
                peer_id: Some(peer_id),
                error,
                ..
            } => {
                if let libp2p::swarm::DialError::Denied { cause } = &error {
                    self.count_allowlist_refusal("outbound", Some(peer_id), cause);
                    self.on_over_limit(Some(peer_id), cause);
                }
                tracing::debug!(%peer_id, "outgoing connection error");
                self.reconnection.on_dial_failure(&peer_id);
            }
            SwarmEvent::IncomingConnectionError {
                peer_id,
                error: libp2p::swarm::ListenError::Denied { cause },
                ..
            } => {
                self.count_allowlist_refusal("inbound", peer_id, &cause);
                self.on_over_limit(peer_id, &cause);
            }
            SwarmEvent::NewListenAddr { address, .. } => {
                let local_peer_id = *self.swarm.local_peer_id();
                tracing::info!(%local_peer_id, %address, "listening on address");
                self.tune_quic_listener_socket(&address);
            }
            _ => {}
        }
    }

    fn tune_quic_listener_socket(&mut self, address: &Multiaddr) {
        let Some(port) = quic_udp_port(address) else {
            return;
        };
        if self.tuned_quic_udp_ports.contains(&port) {
            return;
        }

        let requested_bytes = requested_quic_udp_socket_buffer_bytes();
        match tune_quic_udp_socket_buffers(port, requested_bytes) {
            Ok(Some(buffers)) => {
                self.tuned_quic_udp_ports.insert(port);
                metrics::gauge!("n42_quic_udp_receive_buffer_bytes")
                    .set(buffers.receive_bytes as f64);
                metrics::gauge!("n42_quic_udp_send_buffer_bytes").set(buffers.send_bytes as f64);
                if buffers.receive_bytes < requested_bytes || buffers.send_bytes < requested_bytes {
                    tracing::warn!(
                        port,
                        requested_bytes,
                        receive_bytes = buffers.receive_bytes,
                        send_bytes = buffers.send_bytes,
                        matched_sockets = buffers.matched_sockets,
                        "QUIC UDP socket buffer capped by host limits; raise net.core.rmem_max and net.core.wmem_max"
                    );
                } else {
                    tracing::info!(
                        port,
                        requested_bytes,
                        receive_bytes = buffers.receive_bytes,
                        send_bytes = buffers.send_bytes,
                        matched_sockets = buffers.matched_sockets,
                        "tuned QUIC UDP socket buffers"
                    );
                }
            }
            Ok(None) => {
                tracing::warn!(
                    port,
                    requested_bytes,
                    "QUIC listener socket not found while applying UDP buffer tuning"
                );
            }
            Err(error) => {
                tracing::warn!(
                    port,
                    requested_bytes,
                    %error,
                    "failed to tune QUIC UDP socket buffers"
                );
            }
        }
    }

    fn clear_validator_mapping_for_peer(&mut self, peer_id: &PeerId) {
        if let Some(idx) = self.peer_validator_map.remove(peer_id) {
            let mut map = self.validator_peer_map.write().unwrap_or_else(|e| {
                tracing::error!(
                    "validator_peer_map lock poisoned on disconnect cleanup: {}",
                    e
                );
                e.into_inner()
            });
            if map.get(&idx) == Some(peer_id) {
                map.remove(&idx);
            }
        }
    }

    fn clear_authenticated_validator_peer(&mut self, peer_id: &PeerId) {
        if let Some(idx) = self.authenticated_peer_validator_map.remove(peer_id) {
            tracing::info!(
                %peer_id,
                validator_index = idx,
                "removed authenticated validator mapping for disconnected peer"
            );
            if self.authenticated_validator_peer_map.get(&idx) == Some(peer_id) {
                self.authenticated_validator_peer_map.remove(&idx);
            }
            metrics::gauge!("n42_authenticated_validator_peers")
                .set(self.authenticated_peer_validator_map.len() as f64);
        }
    }

    /// Routes a live peer whose Noise-authenticated PeerId exactly matches the
    /// configured binding for a validator. This does not mark the peer as BLS
    /// authenticated; that stronger authorization remains gated on a verified
    /// single-validator consensus message.
    fn route_expected_validator_peer(&mut self, peer_id: PeerId) -> Option<u32> {
        let validator_index =
            validator_index_for_expected_peer(&self.expected_validator_peer_ids, peer_id)?;

        self.reconnection.register_peer(peer_id, Vec::new(), true);
        self.peer_validator_map
            .retain(|_, idx| *idx != validator_index);
        self.peer_validator_map.insert(peer_id, validator_index);
        let mut map = self.validator_peer_map.write().unwrap_or_else(|e| {
            tracing::error!(
                "validator_peer_map lock poisoned on expected peer route: {}",
                e
            );
            e.into_inner()
        });
        map.insert(validator_index, peer_id);
        Some(validator_index)
    }

    fn authenticate_validator_peer(&mut self, peer_id: PeerId, validator_index: u32) {
        // Consensus messages may arrive through GossipSub or Rotor relays, so
        // the transport source is not necessarily the signed message's author.
        // Never let a relay overwrite validator routing: promotion is valid only
        // when the source PeerId matches the configured/deterministic binding.
        match expected_peer_id_for_validator(
            &self.expected_validator_peer_ids,
            validator_index,
            self.allow_deterministic_peer_ids,
        ) {
            Ok(expected_peer_id) if expected_peer_id == peer_id => {}
            Ok(expected_peer_id) => {
                tracing::debug!(
                    %peer_id,
                    %expected_peer_id,
                    validator_index,
                    "ignoring relayed consensus signer for validator peer authentication"
                );
                return;
            }
            Err(error) => {
                // With no binding at all (an observer or a Profile-1
                // follower, which route no direct consensus traffic) this
                // fires for every verified message; it is expected there.
                if self.expected_validator_peer_ids.is_empty() && !self.allow_deterministic_peer_ids
                {
                    tracing::debug!(
                        %peer_id,
                        validator_index,
                        %error,
                        "no validator peer bindings; not authenticating validator peer"
                    );
                } else {
                    tracing::warn!(
                        %peer_id,
                        validator_index,
                        %error,
                        "refusing validator authentication without a trusted peer binding"
                    );
                }
                return;
            }
        }

        if !self.swarm.is_connected(&peer_id) {
            tracing::debug!(
                %peer_id,
                validator_index,
                "skipping validator authentication for disconnected peer"
            );
            return;
        }

        // A successfully authenticated validator is safety-critical and must
        // keep the indefinite reconnect policy even if it was first discovered
        // through mDNS/Identify as an ordinary peer.
        self.reconnection.register_peer(peer_id, Vec::new(), true);

        let already_authenticated = self.authenticated_validator_peer_map.get(&validator_index)
            == Some(&peer_id)
            && self.authenticated_peer_validator_map.get(&peer_id) == Some(&validator_index);

        if let Some(previous_peer) = self
            .authenticated_validator_peer_map
            .insert(validator_index, peer_id)
            && previous_peer != peer_id
        {
            self.authenticated_peer_validator_map.remove(&previous_peer);
        }

        if let Some(previous_idx) = self
            .authenticated_peer_validator_map
            .insert(peer_id, validator_index)
            && previous_idx != validator_index
            && self.authenticated_validator_peer_map.get(&previous_idx) == Some(&peer_id)
        {
            self.authenticated_validator_peer_map.remove(&previous_idx);
        }

        self.peer_validator_map
            .retain(|_, idx| *idx != validator_index);
        self.peer_validator_map.insert(peer_id, validator_index);
        let mut map = self.validator_peer_map.write().unwrap_or_else(|e| {
            tracing::error!("validator_peer_map lock poisoned on auth write: {}", e);
            e.into_inner()
        });
        map.insert(validator_index, peer_id);

        metrics::gauge!("n42_authenticated_validator_peers")
            .set(self.authenticated_peer_validator_map.len() as f64);
        if already_authenticated {
            tracing::debug!(
                %peer_id,
                validator_index,
                "refreshed authenticated validator mapping"
            );
        } else {
            metrics::counter!("n42_validator_peer_auth_promotions_total").increment(1);
            tracing::info!(
                %peer_id,
                validator_index,
                "peer promoted to authenticated validator"
            );
        }
    }

    fn replace_expected_validator_peers(&mut self, peers: HashMap<u32, PeerId>) {
        self.expected_validator_peer_ids = peers;

        self.authenticated_validator_peer_map
            .retain(|idx, peer_id| self.expected_validator_peer_ids.get(idx) == Some(peer_id));
        self.authenticated_peer_validator_map
            .retain(|peer_id, idx| self.expected_validator_peer_ids.get(idx) == Some(peer_id));
        self.peer_validator_map
            .retain(|peer_id, idx| self.expected_validator_peer_ids.get(idx) == Some(peer_id));

        let mut map = self.validator_peer_map.write().unwrap_or_else(|e| {
            tracing::error!(
                "validator_peer_map lock poisoned on expected peer replacement: {}",
                e
            );
            e.into_inner()
        });
        map.retain(|idx, peer_id| self.expected_validator_peer_ids.get(idx) == Some(peer_id));
        drop(map);

        let connected_expected: Vec<_> = self
            .expected_validator_peer_ids
            .values()
            .copied()
            .filter(|peer_id| self.swarm.is_connected(peer_id))
            .collect();
        for peer_id in connected_expected {
            self.route_expected_validator_peer(peer_id);
        }

        let routed = self
            .validator_peer_map
            .read()
            .map(|map| map.len())
            .unwrap_or_default();

        tracing::info!(
            validator_count = self.expected_validator_peer_ids.len(),
            authenticated = self.authenticated_validator_peer_map.len(),
            routed,
            "replaced expected validator peer bindings"
        );
    }

    fn handle_identify_event(&mut self, peer_id: PeerId, info: libp2p::identify::Info) {
        let supports_gov5_block_fetch = info
            .protocols
            .iter()
            .any(|protocol| protocol.as_ref() == GOV5_BLOCK_BY_HASH_PROTOCOL);
        let supports_state_sync = info
            .protocols
            .iter()
            .any(|protocol| protocol.as_ref() == SYNC_PROTOCOL);
        let supports_block_direct = info
            .protocols
            .iter()
            .any(|protocol| protocol.as_ref() == BLOCK_DIRECT_PROTOCOL);
        if info
            .protocols
            .iter()
            .any(|protocol| protocol.as_ref() == GOV5_HOTSTUFF_DIRECT_PROTOCOL)
        {
            self.gov5_hotstuff_direct_peers.insert(peer_id);
        } else {
            self.gov5_hotstuff_direct_peers.remove(&peer_id);
        }
        if info
            .protocols
            .iter()
            .any(|protocol| protocol.as_ref() == GOV5_BLOCK_PUSH_PROTOCOL)
        {
            self.gov5_block_push_peers.insert(peer_id);
        } else {
            self.gov5_block_push_peers.remove(&peer_id);
        }
        if info
            .protocols
            .iter()
            .any(|protocol| protocol.as_ref() == GOV5_BODIES_BY_RANGE_V2_PROTOCOL)
        {
            self.gov5_range_v2_peers.insert(peer_id);
        } else {
            self.gov5_range_v2_peers.remove(&peer_id);
        }
        if info
            .protocols
            .iter()
            .any(|protocol| protocol.as_ref() == crate::sync_v11::GOV5_COMMIT_QC_PROTOCOL)
        {
            self.gov5_commit_qc_peers.insert(peer_id);
        } else {
            self.gov5_commit_qc_peers.remove(&peer_id);
        }
        let newly_ready_for_block_fetch =
            supports_gov5_block_fetch && self.gov5_block_by_hash_peers.insert(peer_id);
        let newly_ready_for_state_sync =
            supports_state_sync && self.state_sync_peers.insert(peer_id);
        let newly_ready_for_block_direct =
            supports_block_direct && self.block_direct_peers.insert(peer_id);
        if !supports_block_direct {
            self.block_direct_peers.remove(&peer_id);
        }
        if newly_ready_for_block_fetch || newly_ready_for_state_sync || newly_ready_for_block_direct
        {
            tracing::info!(
                %peer_id,
                protocol = ?info.protocol_version,
                supports_gov5_block_fetch,
                supports_state_sync,
                supports_block_direct,
                "identified peer capabilities"
            );
        } else {
            tracing::debug!(
                %peer_id,
                protocol = ?info.protocol_version,
                supports_gov5_block_fetch,
                supports_state_sync,
                supports_block_direct,
                "refreshed peer capabilities"
            );
        }

        if let Some(idx) = claimed_validator_index(&info.agent_version) {
            let expected_peer_id = expected_peer_id_for_validator(
                &self.expected_validator_peer_ids,
                idx,
                self.allow_deterministic_peer_ids,
            );

            match expected_peer_id {
                Ok(expected_peer_id) if expected_peer_id == peer_id => {
                    tracing::info!(
                        %peer_id,
                        validator_index = idx,
                        "mapped peer to validator from identify metadata"
                    );
                    // Private mode: keep the static address; an empty list
                    // only upgrades the peer to trusted.
                    let announced = if self.identify_private {
                        Vec::new()
                    } else {
                        info.listen_addrs.clone()
                    };
                    self.reconnection.register_peer(peer_id, announced, true);
                    // Update reverse map: remove any old peer that claimed this index
                    self.peer_validator_map.retain(|_, v| *v != idx);
                    self.peer_validator_map.insert(peer_id, idx);
                    let mut map = self.validator_peer_map.write().unwrap_or_else(|e| {
                        tracing::error!("validator_peer_map lock poisoned on write: {}", e);
                        e.into_inner()
                    });
                    map.insert(idx, peer_id);
                }
                Ok(expected_peer_id) => {
                    tracing::warn!(
                        %peer_id,
                        %expected_peer_id,
                        validator_index = idx,
                        "ignoring validator identify mapping with unexpected peer id"
                    );
                    self.clear_validator_mapping_for_peer(&peer_id);
                }
                Err(error) if self.unbound_signed_validators => {
                    // No bindings by design: an Identify claim is not
                    // authentication, and nothing is routed by it.
                    tracing::debug!(
                        %peer_id,
                        validator_index = idx,
                        error = %error,
                        "ignoring identify validator claim without peer bindings"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        %peer_id,
                        validator_index = idx,
                        error = %error,
                        "failed to derive expected validator peer id"
                    );
                }
            }
        }

        if !self.identify_private
            && let Some(kad) = self.swarm.behaviour_mut().kademlia.as_mut()
        {
            for addr in &info.listen_addrs {
                kad.add_address(&peer_id, addr.clone());
            }
        }

        // ConnectionEstablished precedes Identify. Re-emitting this idempotent
        // event makes startup recovery retry persisted certificate anchors as
        // soon as a native block source is actually usable.
        if newly_ready_for_block_fetch {
            self.emit_event(NetworkEvent::PeerConnected(peer_id));
        }
    }

    #[cfg(test)]
    fn retain_gov5_served_block(
        &mut self,
        rlp: &[u8],
        expected_hash: Option<B256>,
    ) -> Result<B256, Gov5BlockError> {
        cache_gov5_served_block(
            &mut self.gov5_served_blocks,
            &mut self.gov5_served_block_order,
            rlp,
            expected_hash,
        )
    }

    /// Retains a block whose header, roots and entries were checked here.
    fn retain_checked_gov5_served_block(&mut self, rlp: &[u8]) -> Result<B256, Gov5BlockError> {
        let hash = attributable_hash(rlp).ok_or(Gov5BlockError::InvalidRlp)?;
        insert_served_gov5_block(
            &mut self.gov5_served_blocks,
            &mut self.gov5_served_block_order,
            hash,
            ServedGov5Block {
                rlp: rlp.to_vec().into(),
                verified: true,
                ..Default::default()
            },
        );
        Ok(hash)
    }

    fn retain_gov5_served_block_unverified(&mut self, rlp: &[u8]) -> Result<B256, Gov5BlockError> {
        let hash = cache_gov5_served_block_unverified(
            &mut self.gov5_served_blocks,
            &mut self.gov5_served_block_order,
            rlp,
        )?;
        let held = self.gov5_served_blocks.get(&hash);
        if held.is_some_and(|held| held.other.is_some()) {
            self.settle_two_bodies(hash);
        }
        Ok(hash)
    }

    fn handle_gossipsub_message(
        &mut self,
        source: PeerId,
        message_id: gossipsub::MessageId,
        message: gossipsub::Message,
    ) {
        metrics::counter!("n42_gossipsub_messages_received").increment(1);
        tracing::info!(target: "n42::net", %source, topic = %message.topic, bytes = message.data.len(), "gossipsub message received");
        // The topic hash string is bounded by the subscribed set (G2 only on
        // Profile 1), so it is safe as a metric label.
        let topic = message.topic.to_string();
        // A block gets its report when it is judged.
        let Some(message) = self.queue_block_check(source, &message_id, message) else {
            return;
        };
        let (verdict, event) = self.classify_gossipsub_message(source, message);
        if self.profile1.is_none() {
            // Other lines: the router forwarded the message already
            // (Permissive, no validate_messages); the event goes up as before.
            if let Some(event) = event {
                self.emit_event(event);
            }
            return;
        }
        // A consensus message gets its report when its checks are done.
        let (verdict, event) = match (verdict, event) {
            (gossipsub::MessageAcceptance::Reject, event) => {
                (gossipsub::MessageAcceptance::Reject, event)
            }
            (verdict, Some(event)) => {
                let stale = verdict == gossipsub::MessageAcceptance::Ignore;
                match self.queue_gossip_check(source, &message_id, stale, event) {
                    Some(event) => (verdict, Some(event)),
                    None => return,
                }
            }
            nothing => nothing,
        };
        self.report_gossip(source, &message_id, topic, verdict, event);
    }

    /// Profile 1 (AM36): the router holds a message until this report. Every
    /// message gets exactly one, here or when its checks are done; only Accept
    /// forwards it and hands it to the node.
    fn report_gossip(
        &mut self,
        source: PeerId,
        message_id: &gossipsub::MessageId,
        topic: String,
        verdict: gossipsub::MessageAcceptance,
        event: Option<NetworkEvent>,
    ) -> bool {
        self.gossip_validation.record(verdict);
        let label = match verdict {
            gossipsub::MessageAcceptance::Accept => "accept",
            gossipsub::MessageAcceptance::Reject => "reject",
            gossipsub::MessageAcceptance::Ignore => "ignore",
        };
        metrics::counter!(
            "n42_profile1_gossip_validation_total",
            "verdict" => label,
            "topic" => topic.clone()
        )
        .increment(1);
        if verdict != gossipsub::MessageAcceptance::Accept {
            // Rejects penalise the source peer's gossipsub score; both are
            // logged so a round can count them per topic and per peer.
            tracing::info!(target: "n42::net", %source, %topic, verdict = label, "AM36 gossip verdict");
        }
        let in_time = self
            .swarm
            .behaviour_mut()
            .gossipsub
            .report_message_validation_result(message_id, &source, verdict);
        if verdict == gossipsub::MessageAcceptance::Accept && !in_time {
            // Out of gossip's cache: this node uses it, but does not pass it on.
            metrics::counter!("n42_message_checks_late_verdict_total").increment(1);
        }
        // Accept goes up; so does Ignore when it carries an event (a stale H2
        // message, kept for late-message handling, AM36 rule 3). Reject never.
        verdict != gossipsub::MessageAcceptance::Reject
            && event.is_some_and(|event| self.hand_up_event(event))
    }

    /// Decodes and checks one gossip message: the AM36 verdict and, if the
    /// message decoded, the event for the node. On profile 1 the event goes up
    /// unless the verdict is Reject; elsewhere whenever there is one (the
    /// router forwarded already).
    fn classify_gossipsub_message(
        &mut self,
        source: PeerId,
        message: gossipsub::Message,
    ) -> (gossipsub::MessageAcceptance, Option<NetworkEvent>) {
        use gossipsub::MessageAcceptance::{Accept, Ignore, Reject};
        let profile1 = self.profile1.is_some();

        let acceptance = validate_message_with_gov5_block_cap(
            &message.topic,
            &message.data,
            &self.consensus_topic_hash,
            &self.block_announce_topic_hash,
            &self.blob_sidecar_topic_hash,
            self.gov5_block_topic_hash.as_ref(),
            self.gov5_block_gossip_wire_cap(),
        );

        if !matches!(acceptance, Accept) {
            tracing::warn!(%source, "rejected invalid gossipsub message");
            return (acceptance, None);
        }

        let topic = &message.topic;
        let event = match () {
            _ if self
                .gov5_block_topic_hash
                .as_ref()
                .is_some_and(|hash| topic == hash) =>
            {
                if profile1 {
                    return self.judge_block_here(source, &message.data);
                }
                let decoded_len = match snap::raw::decompress_len(&message.data) {
                    Ok(len) if self.gov5_block_fits_gossip(len) => len,
                    Ok(len) => {
                        metrics::counter!("n42_gov5_blocks_rejected_total", "reason" => "oversized")
                            .increment(1);
                        tracing::warn!(target: "n42::interop::block", %source, decoded_len = len, "rejected oversized gov5 block gossip");
                        return (Reject, None);
                    }
                    Err(error) => {
                        metrics::counter!("n42_gov5_blocks_rejected_total", "reason" => "snappy")
                            .increment(1);
                        tracing::warn!(target: "n42::interop::block", %source, %error, "rejected invalid gov5 block snappy frame");
                        return (Reject, None);
                    }
                };
                match crate::snappy_pool::raw_decompress(&message.data) {
                    Ok(rlp) if rlp.len() == decoded_len => {
                        metrics::counter!("n42_gov5_blocks_observed_total").increment(1);
                        if let Err(error) = self.retain_gov5_served_block_unverified(&rlp) {
                            tracing::warn!(
                                target: "n42::interop::block",
                                %source,
                                %error,
                                "refusing to retain malformed gov5 block gossip"
                            );
                        }
                        NetworkEvent::Gov5Block {
                            source,
                            rlp: rlp.into(),
                        }
                    }
                    Ok(_) => {
                        metrics::counter!("n42_gov5_blocks_rejected_total", "reason" => "length")
                            .increment(1);
                        tracing::warn!(target: "n42::interop::block", %source, "rejected inconsistent gov5 block snappy frame");
                        return (Reject, None);
                    }
                    Err(error) => {
                        metrics::counter!("n42_gov5_blocks_rejected_total", "reason" => "snappy")
                            .increment(1);
                        tracing::warn!(target: "n42::interop::block", %source, %error, "rejected invalid gov5 block snappy frame");
                        return (Reject, None);
                    }
                }
            }
            _ if self
                .h2_v4_topic_hash
                .as_ref()
                .is_some_and(|hash| topic == hash) =>
            {
                let Some(identity) = self.h2_v4_identity else {
                    return (Ignore, None);
                };
                match decode_h2_v4_gossip(&message.data, identity) {
                    Ok(envelope) if profile1 => {
                        let verdict = self.profile1_h2_verdict(source, &envelope.message);
                        if verdict == Reject {
                            return (Reject, None);
                        }
                        let kind = envelope.message.kind().as_str();
                        metrics::counter!("n42_h2_v4_messages_observed_total", "kind" => kind)
                            .increment(1);
                        // Ignore (stale) still reaches the handler (AM36 rule 3).
                        return (
                            verdict,
                            Some(NetworkEvent::H2V4Message {
                                source,
                                envelope: Box::new(envelope),
                            }),
                        );
                    }
                    Ok(envelope) => {
                        let kind = envelope.message.kind().as_str();
                        metrics::counter!("n42_h2_v4_messages_observed_total", "kind" => kind)
                            .increment(1);
                        NetworkEvent::H2V4Message {
                            source,
                            envelope: Box::new(envelope),
                        }
                    }
                    Err(error) => {
                        metrics::counter!("n42_h2_v4_messages_rejected_total").increment(1);
                        tracing::warn!(target: "n42::interop::h2v4", %source, %error, "rejected invalid H2-v4 message");
                        return (Reject, None);
                    }
                }
            }
            _ if self
                .gov5_h2_topic_hash
                .as_ref()
                .is_some_and(|hash| topic == hash) =>
            {
                match decode_gov5_gossip_message(&message.data) {
                    Ok(msg) => {
                        let verdict = if profile1 {
                            self.profile1_h2_verdict(source, &msg)
                        } else {
                            Accept
                        };
                        if verdict == Reject {
                            return (Reject, None);
                        }
                        let kind = msg.kind().as_str();
                        metrics::counter!("n42_gov5_h2_messages_observed_total", "kind" => kind)
                            .increment(1);
                        tracing::debug!(target: "n42::interop::h2", %source, kind, "observed gov5 H2 message");
                        // Ignore (stale) still reaches the handler (AM36 rule 3).
                        return (
                            verdict,
                            Some(NetworkEvent::Gov5H2Message {
                                source,
                                message: Box::new(msg),
                            }),
                        );
                    }
                    Err(error) => {
                        metrics::counter!("n42_gov5_h2_messages_rejected_total").increment(1);
                        tracing::warn!(target: "n42::interop::h2", %source, %error, "rejected invalid gov5 H2 message");
                        return (Reject, None);
                    }
                }
            }
            _ if *topic == self.consensus_topic_hash => {
                match decode_consensus_message(&message.data) {
                    Ok(msg) => {
                        tracing::trace!(%source, "received consensus message");
                        NetworkEvent::ConsensusMessage {
                            source,
                            message: Box::new(msg),
                        }
                    }
                    Err(e) => {
                        tracing::warn!(%source, error = %e, "failed to decode consensus message");
                        return (Reject, None);
                    }
                }
            }
            _ if *topic == self.block_announce_topic_hash => {
                if self.observe_block_announcement(&message.data, "gossipsub") {
                    tracing::info!(
                        %source,
                        dedup_source = "gossipsub",
                        bytes = message.data.len(),
                        "N42_DUP_BLOCK_ANNOUNCEMENT_RAW: dropped duplicate block announcement"
                    );
                    return (Ignore, None);
                }
                NetworkEvent::BlockAnnouncement {
                    source,
                    data: message.data.into(),
                }
            }
            _ if self
                .gov5_tx_topic_hash
                .as_ref()
                .is_some_and(|hash| topic == hash) =>
            {
                // AM36 items 5 and 8 on profile 1: bytes that do not decode as
                // a transaction reject the batch; a batch that decodes but
                // names a type outside the profile-1 set is ignored (neither
                // forwarded nor delivered, no penalty).
                if profile1 {
                    match crate::gov5_tx_gossip::decode_gossip_message(&message.data)
                        .map(|raws| crate::gossipsub::profile1::tx_batch_verdict(&raws))
                    {
                        Ok(Accept) => {}
                        Ok(verdict) => {
                            metrics::counter!("n42_gov5_tx_gossip_rejected_total").increment(1);
                            tracing::debug!(target: "n42::interop::tx", %source, ?verdict, "gov5 transaction batch outside profile 1");
                            return (verdict, None);
                        }
                        Err(error) => {
                            metrics::counter!("n42_gov5_tx_gossip_rejected_total").increment(1);
                            tracing::debug!(target: "n42::interop::tx", %source, %error, "rejected a gov5 transaction message");
                            return (Reject, None);
                        }
                    }
                }
                match crate::gov5_tx_gossip::decode_gossip_to_network_rlp(&message.data) {
                    Ok((txs, dropped)) => {
                        metrics::counter!("n42_gov5_tx_gossip_received_total")
                            .increment(txs.len() as u64);
                        if dropped > 0 {
                            metrics::counter!("n42_gov5_tx_gossip_undecodable_total")
                                .increment(dropped as u64);
                        }
                        tracing::debug!(target: "n42::interop::tx", %source, count = txs.len(), dropped, "gov5 transaction gossip received");
                        if txs.is_empty() {
                            return (Ignore, None);
                        }
                        NetworkEvent::Gov5TransactionsReceived { source, txs }
                    }
                    Err(error) => {
                        metrics::counter!("n42_gov5_tx_gossip_rejected_total").increment(1);
                        tracing::debug!(target: "n42::interop::tx", %source, %error, "dropped a gov5 transaction message");
                        return (Reject, None);
                    }
                }
            }
            _ if *topic == self.blob_sidecar_topic_hash => NetworkEvent::BlobSidecarReceived {
                source,
                data: message.data,
            },
            _ if *topic == self.verification_receipts_topic_hash => {
                NetworkEvent::VerificationReceipt {
                    source,
                    data: message.data,
                }
            }
            _ => {
                tracing::warn!(%source, %topic, "received message on unknown topic");
                return (Ignore, None);
            }
        };

        (Accept, Some(event))
    }

    /// AM36 rules 1 and 3 for a decoded H2 message on profile 1: `Reject` if
    /// a field is out of range, `Ignore` if it is for a view this member has
    /// left (strictly below the latest commit QC's view, item 6; it is still
    /// handed to the handler), `Accept` otherwise, future views included.
    fn profile1_h2_verdict(
        &self,
        source: PeerId,
        message: &H2Message,
    ) -> gossipsub::MessageAcceptance {
        use crate::gossipsub::profile1::{
            h2_fields_in_range, h2_message_is_stale, h2_message_view,
        };
        if let Err(reason) = h2_fields_in_range(message) {
            metrics::counter!("n42_profile1_h2_out_of_range_total").increment(1);
            tracing::warn!(target: "n42::interop::h2", %source, reason, "rejected H2 message with a field out of range");
            return gossipsub::MessageAcceptance::Reject;
        }
        let view = h2_message_view(message);
        if h2_message_is_stale(view, self.profile1_committed_view) {
            metrics::counter!("n42_profile1_h2_stale_total").increment(1);
            tracing::debug!(target: "n42::interop::h2", %source, view, committed_view = ?self.profile1_committed_view, "ignored H2 message for a view already left");
            return gossipsub::MessageAcceptance::Ignore;
        }
        gossipsub::MessageAcceptance::Accept
    }

    fn handle_state_sync_event(
        &mut self,
        event: libp2p::request_response::Event<BlockSyncRequest, BlockSyncResponse>,
    ) {
        match event {
            libp2p::request_response::Event::Message { peer, message, .. } => match message {
                libp2p::request_response::Message::Request {
                    request, channel, ..
                } => {
                    if !self.allow_inbound_sync_request(peer) {
                        let validator = self.reconnection.is_trusted(&peer)
                            || self.authenticated_peer_validator_map.contains_key(&peer);
                        metrics::counter!(
                            "n42_state_sync_requests_throttled_total",
                            "peer_class" => if validator { "validator" } else { "untrusted" }
                        )
                        .increment(1);
                        tracing::warn!(
                            %peer,
                            validator,
                            "dropping rate-limited inbound state-sync request"
                        );
                        drop(channel);
                        return;
                    }
                    metrics::counter!("n42_state_sync_requests").increment(1);
                    let id = self.next_sync_id;
                    self.next_sync_id = self.next_sync_id.wrapping_add(1);

                    // Evict oldest stale channels to bound memory growth.
                    const MAX_PENDING: usize = 64;
                    if self.pending_sync_channels.len() >= MAX_PENDING {
                        let stale_count = self.pending_sync_channels.len() - MAX_PENDING + 1;
                        let mut ids: Vec<u64> =
                            self.pending_sync_channels.keys().copied().collect();
                        ids.sort_unstable();
                        for stale_id in ids.into_iter().take(stale_count) {
                            tracing::warn!(request_id = stale_id, "evicting stale sync channel");
                            self.pending_sync_channels.remove(&stale_id);
                        }
                    }

                    self.pending_sync_channels.insert(id, channel);
                    tracing::debug!(%peer, request_id = id, "received sync request");
                    self.emit_event(NetworkEvent::SyncRequest {
                        peer,
                        request_id: id,
                        request,
                    });
                }
                libp2p::request_response::Message::Response { response, .. } => {
                    tracing::debug!(%peer, blocks = response.blocks.len(), "received sync response");
                    self.emit_event(NetworkEvent::SyncResponse { peer, response });
                }
            },
            libp2p::request_response::Event::OutboundFailure { peer, error, .. } => {
                tracing::warn!(%peer, %error, "sync request failed");
                self.emit_event(NetworkEvent::SyncRequestFailed {
                    peer,
                    error: error.to_string(),
                    // A transport failure says nothing about the peer's
                    // protocol set.
                    unsupported_protocol: false,
                });
            }
            libp2p::request_response::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, %error, "sync inbound failure");
            }
            libp2p::request_response::Event::ResponseSent { peer, .. } => {
                tracing::debug!(%peer, "sync response sent");
            }
        }
    }

    fn allow_inbound_sync_request(&mut self, peer: PeerId) -> bool {
        let validator = self.reconnection.is_trusted(&peer)
            || self.authenticated_peer_validator_map.contains_key(&peer);
        let limit = if validator {
            MAX_SYNC_REQUESTS_VALIDATOR
        } else {
            MAX_SYNC_REQUESTS_UNTRUSTED
        };
        self.sync_request_windows
            .entry(peer)
            .or_insert_with(|| SyncRequestWindow::new(Instant::now()))
            .allow(Instant::now(), limit)
    }

    fn handle_consensus_direct_event(
        &mut self,
        event: libp2p::request_response::Event<ConsensusDirectRequest, ConsensusDirectResponse>,
    ) {
        match event {
            libp2p::request_response::Event::Message { peer, message, .. } => match message {
                libp2p::request_response::Message::Request {
                    request, channel, ..
                } => {
                    metrics::counter!("n42_direct_messages_received").increment(1);
                    if self.profile1.is_some() {
                        // The native stream carries no message of a Profile-1
                        // chain, and nothing on it would be checked.
                        let _ = self
                            .swarm
                            .behaviour_mut()
                            .consensus_direct
                            .send_response(channel, ConsensusDirectResponse { accepted: false });
                        return;
                    }
                    match decode_consensus_message(&request.message_bytes) {
                        Ok(msg) => {
                            // Check if we should relay this proposal to our assigned targets
                            if let n42_primitives::consensus::ConsensusMessage::Proposal(
                                ref proposal,
                            ) = msg
                            {
                                self.maybe_relay_proposal(proposal, &request.message_bytes, peer);
                            }
                            self.emit_event(NetworkEvent::ConsensusMessage {
                                source: peer,
                                message: Box::new(msg),
                            });
                            if self
                                .swarm
                                .behaviour_mut()
                                .consensus_direct
                                .send_response(channel, ConsensusDirectResponse { accepted: true })
                                .is_err()
                            {
                                tracing::warn!(%peer, "failed to send consensus direct ACK");
                            }
                        }
                        Err(e) => {
                            tracing::warn!(%peer, error = %e, "invalid consensus direct message");
                            if self
                                .swarm
                                .behaviour_mut()
                                .consensus_direct
                                .send_response(channel, ConsensusDirectResponse { accepted: false })
                                .is_err()
                            {
                                tracing::warn!(%peer, "failed to send consensus direct rejection");
                            }
                        }
                    }
                }
                libp2p::request_response::Message::Response { .. } => {
                    // ACK received — fire-and-forget semantics, no action needed.
                }
            },
            libp2p::request_response::Event::OutboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, ?error, "consensus direct send failed");
                metrics::counter!("n42_direct_send_failures").increment(1);
            }
            libp2p::request_response::Event::InboundFailure { .. } => {}
            libp2p::request_response::Event::ResponseSent { .. } => {}
        }
    }

    /// If this node is a Rotor relay for the current view, forward the raw
    /// proposal bytes to its assigned target validators via consensus_direct.
    fn maybe_relay_proposal(
        &mut self,
        proposal: &n42_primitives::consensus::Proposal,
        raw_bytes: &[u8],
        source: libp2p::PeerId,
    ) {
        let Some(my_index) = self.my_validator_index else {
            return;
        };
        if self.validator_count < 2 {
            return;
        }

        // Only relay messages that came directly from the leader
        let leader_peer = {
            let map = self.validator_peer_map.read().unwrap_or_else(|e| {
                tracing::warn!("validator_peer_map poisoned, recovering");
                e.into_inner()
            });
            map.get(&proposal.proposer).copied()
        };
        if leader_peer != Some(source) {
            return; // Not from leader — don't relay (prevents forwarding loops)
        }

        use n42_consensus::rotor::cached_relay_assignment;
        let assignment = cached_relay_assignment(
            proposal.view,
            self.validator_count,
            proposal.proposer,
            3,
        );

        // Find my targets if I'm a relay for this view
        let my_targets = assignment
            .relays
            .iter()
            .find(|(relay, _)| *relay == my_index)
            .map(|(_, targets)| targets.clone());

        let Some(targets) = my_targets else { return };

        // Collect target peer IDs while holding the lock, then release before sending.
        let target_peers: Vec<libp2p::PeerId> = {
            let map = self.validator_peer_map.read().unwrap_or_else(|e| {
                tracing::warn!("validator_peer_map poisoned, recovering");
                e.into_inner()
            });
            targets
                .iter()
                .filter(|&&idx| idx != my_index)
                .filter_map(|idx| map.get(idx).copied())
                .collect()
        };

        let mut forwarded = 0u32;
        for peer_id in &target_peers {
            let req = crate::consensus_direct::ConsensusDirectRequest {
                message_bytes: raw_bytes.to_vec(),
            };
            self.swarm
                .behaviour_mut()
                .consensus_direct
                .send_request(peer_id, req);
            forwarded += 1;
        }
        if forwarded > 0 {
            metrics::counter!("n42_rotor_relayed_msgs").increment(forwarded as u64);
            tracing::debug!(
                target: "n42::network::rotor",
                view = proposal.view,
                my_index,
                targets = targets.len(),
                forwarded,
                "relayed proposal to targets"
            );
        }
    }

    fn dispatch_block_direct_frame(
        &mut self,
        peer: PeerId,
        frame: BlockDirectFrame,
        pending_frame: PendingBlockDirectFrame,
        queued: QueuedBlockDirect,
    ) {
        let bytes = frame.payload_len();
        let request_id = self
            .swarm
            .behaviour_mut()
            .block_direct
            .send_request(&peer, BlockDirectRequest { frame });
        self.pending_block_direct_requests.insert(
            request_id,
            PendingBlockDirectRequest {
                peer,
                bytes,
                started_at: Instant::now(),
                frame: pending_frame,
                data: queued.data,
                attempt: queued.attempt,
            },
        );
        metrics::counter!("n42_block_direct_frames_sent_total").increment(1);
        metrics::gauge!("n42_block_direct_pending")
            .set(self.pending_block_direct_requests.len() as f64);
    }

    fn dispatch_block_direct_request(&mut self, peer: PeerId, queued: QueuedBlockDirect) {
        metrics::counter!("n42_block_direct_sent").increment(1);
        let data = Arc::clone(&queued.data);
        let bytes = data.len();
        if bytes > MAX_BLOCK_DIRECT_SIZE {
            tracing::error!(%peer, bytes, max = MAX_BLOCK_DIRECT_SIZE, "block direct envelope exceeds reconstructed transfer limit");
            metrics::counter!("n42_block_direct_oversized_total").increment(1);
            return;
        }
        let chunk_size = block_direct_chunk_size();
        if bytes <= chunk_size {
            self.dispatch_block_direct_frame(
                peer,
                BlockDirectFrame::Complete { data },
                PendingBlockDirectFrame::Complete,
                queued,
            );
            return;
        }

        let transfer_id = queued
            .transfer_id
            .expect("large direct block digest is prepared before queueing");
        let chunk_count = bytes.div_ceil(chunk_size) as u32;
        let manifest = BlockDirectManifest {
            transfer_id,
            total_len: bytes as u64,
            chunk_size: chunk_size as u32,
            chunk_count,
        };
        self.outbound_block_direct_transfers.insert(
            peer,
            OutboundBlockDirectTransfer {
                manifest,
                data: Arc::clone(&data),
                started_at: Instant::now(),
            },
        );
        metrics::counter!("n42_block_direct_chunked_transfers_total").increment(1);
        tracing::info!(
            %peer,
            bytes,
            chunk_size,
            chunk_count,
            transfer_id = %hex::encode(transfer_id),
            "N42_BLOCK_DIRECT_MANIFEST: starting one-substream chunk transfer"
        );
        self.dispatch_block_direct_frame(
            peer,
            BlockDirectFrame::Transfer { manifest, data },
            PendingBlockDirectFrame::Transfer { transfer_id },
            queued,
        );
    }

    fn enqueue_or_dispatch_block_direct(&mut self, peer: PeerId, data: Arc<Vec<u8>>) {
        let transfer_id = (data.len() > block_direct_chunk_size()
            && data.len() <= MAX_BLOCK_DIRECT_SIZE)
            .then(|| self.block_direct_digest_cache.transfer_id(&data));
        let in_flight = self
            .pending_block_direct_requests
            .values()
            .any(|request| request.peer == peer)
            || self.outbound_block_direct_transfers.contains_key(&peer);
        if !in_flight {
            self.dispatch_block_direct_request(
                peer,
                QueuedBlockDirect {
                    data,
                    transfer_id,
                    attempt: 0,
                },
            );
            return;
        }

        let bytes = data.len();
        let queue = self.queued_block_direct_by_peer.entry(peer).or_default();
        if queue.len() >= BLOCK_DIRECT_QUEUE_DEPTH {
            metrics::counter!("n42_block_direct_queue_overflow_total").increment(1);
            tracing::error!(
                %peer,
                bytes,
                queue_depth = queue.len(),
                max_queue_depth = BLOCK_DIRECT_QUEUE_DEPTH,
                "N42_BLOCK_DIRECT_QUEUE_OVERFLOW: refusing to lose an older committed block"
            );
            return;
        }
        queue.push_back(QueuedBlockDirect {
            data,
            transfer_id,
            attempt: 0,
        });
        let peer_queue_depth = queue.len();
        metrics::counter!("n42_block_direct_queued_total").increment(1);
        let queued_total = self
            .queued_block_direct_by_peer
            .values()
            .map(VecDeque::len)
            .sum::<usize>();
        metrics::gauge!("n42_block_direct_queued").set(queued_total as f64);
        if bytes >= 1024 * 1024 {
            tracing::info!(
                %peer,
                bytes,
                pending = self.pending_block_direct_requests.len(),
                peer_queue_depth,
                queued_total,
                "N42_BLOCK_DIRECT_QUEUE: retained ordered block behind in-flight request"
            );
        }
    }

    fn dispatch_queued_block_direct(&mut self, peer: PeerId) {
        if self
            .pending_block_direct_requests
            .values()
            .any(|request| request.peer == peer)
            || self.outbound_block_direct_transfers.contains_key(&peer)
        {
            return;
        }
        let Some(queued) = self
            .queued_block_direct_by_peer
            .get_mut(&peer)
            .and_then(VecDeque::pop_front)
        else {
            return;
        };
        if self
            .queued_block_direct_by_peer
            .get(&peer)
            .is_some_and(VecDeque::is_empty)
        {
            self.queued_block_direct_by_peer.remove(&peer);
        }
        metrics::counter!("n42_block_direct_queued_dispatch_total").increment(1);
        let queued_total = self
            .queued_block_direct_by_peer
            .values()
            .map(VecDeque::len)
            .sum::<usize>();
        metrics::gauge!("n42_block_direct_queued").set(queued_total as f64);
        self.dispatch_block_direct_request(peer, queued);
    }

    fn accept_inbound_block_direct_frame(
        &mut self,
        peer: PeerId,
        frame: BlockDirectFrame,
    ) -> (bool, Option<Vec<u8>>) {
        let now = Instant::now();
        self.inbound_block_direct_transfers.retain(|_, transfer| {
            now.saturating_duration_since(transfer.started_at) < BLOCK_DIRECT_TRANSFER_TIMEOUT
        });
        match frame {
            BlockDirectFrame::Complete { data } => {
                if data.len() > block_direct_chunk_size() {
                    return (false, None);
                }
                (
                    true,
                    Some(Arc::try_unwrap(data).unwrap_or_else(|shared| (*shared).clone())),
                )
            }
            // The codec has already bounded every allocation, verified every
            // chunk length and checked the digest over this immutable Arc.
            BlockDirectFrame::Transfer { manifest, data } => {
                let total_len = usize::try_from(manifest.total_len).unwrap_or(usize::MAX);
                let chunk_size = manifest.chunk_size as usize;
                let valid = total_len == data.len()
                    && total_len > chunk_size
                    && total_len <= MAX_BLOCK_DIRECT_SIZE
                    && (MIN_BLOCK_DIRECT_CHUNK_SIZE..=MAX_BLOCK_DIRECT_CHUNK_SIZE)
                        .contains(&chunk_size)
                    && manifest.chunk_count as usize == total_len.div_ceil(chunk_size);
                if !valid {
                    metrics::counter!("n42_block_direct_manifest_rejected_total").increment(1);
                    return (false, None);
                }
                metrics::counter!(
                    "n42_block_direct_digest_rehash_avoided_bytes_total",
                    "site" => "inbound_dispatch",
                )
                .increment(data.len() as u64);
                metrics::counter!("n42_block_direct_stream_transfers_received_total").increment(1);
                (
                    true,
                    Some(Arc::try_unwrap(data).unwrap_or_else(|shared| (*shared).clone())),
                )
            }
            BlockDirectFrame::Manifest(manifest) => {
                let Ok(total_len) = usize::try_from(manifest.total_len) else {
                    return (false, None);
                };
                let chunk_size = manifest.chunk_size as usize;
                let expected_count = total_len.div_ceil(chunk_size.max(1));
                if total_len <= chunk_size
                    || total_len > MAX_BLOCK_DIRECT_SIZE
                    || !(MIN_BLOCK_DIRECT_CHUNK_SIZE..=MAX_BLOCK_DIRECT_CHUNK_SIZE)
                        .contains(&chunk_size)
                    || manifest.chunk_count == 0
                    || manifest.chunk_count as usize != expected_count
                {
                    metrics::counter!("n42_block_direct_manifest_rejected_total").increment(1);
                    return (false, None);
                }
                if self.inbound_block_direct_transfers.len() >= MAX_INBOUND_BLOCK_DIRECT_TRANSFERS
                    && let Some(oldest) = self
                        .inbound_block_direct_transfers
                        .iter()
                        .min_by_key(|(_, transfer)| transfer.started_at)
                        .map(|(key, _)| *key)
                {
                    self.inbound_block_direct_transfers.remove(&oldest);
                    metrics::counter!("n42_block_direct_reassembly_evictions_total").increment(1);
                }
                // A peer has one ordered data channel. A fresh manifest retires
                // any abandoned transfer from that peer before reserving bytes.
                self.inbound_block_direct_transfers
                    .retain(|(source, _), _| *source != peer);
                let mut data = Vec::new();
                if data.try_reserve_exact(total_len).is_err() {
                    metrics::counter!("n42_block_direct_reassembly_alloc_failures_total")
                        .increment(1);
                    return (false, None);
                }
                self.inbound_block_direct_transfers.insert(
                    (peer, manifest.transfer_id),
                    InboundBlockDirectTransfer {
                        manifest,
                        next_chunk: 0,
                        data,
                        started_at: now,
                    },
                );
                metrics::gauge!("n42_block_direct_reassemblies")
                    .set(self.inbound_block_direct_transfers.len() as f64);
                (true, None)
            }
            BlockDirectFrame::Chunk {
                transfer_id,
                index,
                data,
                offset,
                len,
            } => {
                let key = (peer, transfer_id);
                let Some(transfer) = self.inbound_block_direct_transfers.get_mut(&key) else {
                    metrics::counter!("n42_block_direct_orphan_chunks_total").increment(1);
                    return (false, None);
                };
                let chunk_size = transfer.manifest.chunk_size as usize;
                let Some(chunk_offset) = (index as usize).checked_mul(chunk_size) else {
                    self.inbound_block_direct_transfers.remove(&key);
                    return (false, None);
                };
                let Some(remaining) =
                    (transfer.manifest.total_len as usize).checked_sub(chunk_offset)
                else {
                    self.inbound_block_direct_transfers.remove(&key);
                    return (false, None);
                };
                let expected_len = remaining.min(chunk_size);
                let valid_range = offset.checked_add(len).is_some_and(|end| end <= data.len());
                if index != transfer.next_chunk || len != expected_len || !valid_range {
                    metrics::counter!("n42_block_direct_out_of_order_chunks_total").increment(1);
                    self.inbound_block_direct_transfers.remove(&key);
                    return (false, None);
                }
                transfer.data.extend_from_slice(&data[offset..offset + len]);
                transfer.next_chunk += 1;
                metrics::counter!("n42_block_direct_chunk_bytes_received_total")
                    .increment(len as u64);
                if transfer.next_chunk < transfer.manifest.chunk_count {
                    return (true, None);
                }

                let transfer = self
                    .inbound_block_direct_transfers
                    .remove(&key)
                    .expect("reassembly exists until final chunk");
                metrics::gauge!("n42_block_direct_reassemblies")
                    .set(self.inbound_block_direct_transfers.len() as f64);
                if transfer.data.len() != transfer.manifest.total_len as usize
                    || blake3::hash(&transfer.data).as_bytes() != &transfer_id
                {
                    metrics::counter!("n42_block_direct_digest_mismatch_total").increment(1);
                    return (false, None);
                }
                metrics::histogram!("n42_block_direct_transfer_ms")
                    .record(transfer.started_at.elapsed().as_secs_f64() * 1_000.0);
                metrics::counter!("n42_block_direct_reassembled_total").increment(1);
                (true, Some(transfer.data))
            }
        }
    }

    fn handle_block_direct_event(
        &mut self,
        event: libp2p::request_response::Event<BlockDirectRequest, BlockDirectResponse>,
    ) {
        match event {
            libp2p::request_response::Event::Message { peer, message, .. } => match message {
                libp2p::request_response::Message::Request {
                    request, channel, ..
                } => {
                    metrics::counter!("n42_block_direct_received").increment(1);
                    let bytes = request.frame.payload_len();
                    // Accept direct push only from peers that have already proved
                    // control of a current validator key via a signed consensus message.
                    if let Some(&validator_idx) = self.authenticated_peer_validator_map.get(&peer) {
                        let (accepted, completed) =
                            self.accept_inbound_block_direct_frame(peer, request.frame);
                        if let Some(data) = completed {
                            let total_bytes = data.len();
                            metrics::counter!("n42_block_direct_bytes_received_total")
                                .increment(total_bytes as u64);
                            let is_duplicate =
                                self.observe_block_announcement(&data, "block_direct_v3");
                            if is_duplicate {
                                tracing::info!(
                                    %peer,
                                    validator_index = validator_idx,
                                    dedup_source = "block_direct_v3",
                                    bytes = total_bytes,
                                    "N42_DUP_BLOCK_ANNOUNCEMENT_RAW: dropped duplicate block announcement"
                                );
                            } else {
                                tracing::info!(
                                    %peer,
                                    validator_index = validator_idx,
                                    bytes = total_bytes,
                                    "N42_BLOCK_DIRECT_RECV: authenticated envelope complete"
                                );
                                self.emit_event(NetworkEvent::BlockAnnouncement {
                                    source: peer,
                                    data: data.into(),
                                });
                            }
                        }
                        if self
                            .swarm
                            .behaviour_mut()
                            .block_direct
                            .send_response(channel, BlockDirectResponse { accepted })
                            .is_err()
                        {
                            tracing::warn!(%peer, "failed to send block direct ACK");
                        }
                    } else {
                        tracing::warn!(
                            %peer,
                            bytes,
                            "rejected block direct push from unauthenticated peer"
                        );
                        metrics::counter!("n42_block_direct_rejected_non_validator").increment(1);
                        metrics::counter!("n42_block_direct_rejected_non_validator_bytes_total")
                            .increment(bytes as u64);
                        metrics::histogram!("n42_block_direct_rejected_non_validator_bytes")
                            .record(bytes as f64);
                        if bytes > 1024 * 1024 {
                            metrics::counter!("n42_block_direct_rejected_non_validator_gt_1mb")
                                .increment(1);
                        }
                        if bytes > 3 * 1024 * 1024 {
                            metrics::counter!("n42_block_direct_rejected_non_validator_gt_3mb")
                                .increment(1);
                        }
                        if self
                            .swarm
                            .behaviour_mut()
                            .block_direct
                            .send_response(channel, BlockDirectResponse { accepted: false })
                            .is_err()
                        {
                            tracing::warn!(%peer, "failed to send block direct rejection");
                        }
                    }
                }
                libp2p::request_response::Message::Response {
                    request_id,
                    response,
                } => {
                    if let Some(pending) = self.pending_block_direct_requests.remove(&request_id) {
                        let completed_peer = pending.peer;
                        let elapsed_ms = pending.started_at.elapsed().as_millis() as u64;
                        metrics::histogram!("n42_block_direct_ack_latency_ms")
                            .record(elapsed_ms as f64);
                        metrics::gauge!("n42_block_direct_pending")
                            .set(self.pending_block_direct_requests.len() as f64);
                        if pending.bytes >= 1024 * 1024 {
                            tracing::debug!(
                                %peer,
                                expected_peer = %pending.peer,
                                ?request_id,
                                accepted = response.accepted,
                                bytes = pending.bytes,
                                elapsed_ms,
                                pending = self.pending_block_direct_requests.len(),
                                "N42_BLOCK_DIRECT_ACK: remote validator completed block push"
                            );
                        }
                        if !response.accepted {
                            self.outbound_block_direct_transfers.remove(&completed_peer);
                            metrics::counter!("n42_block_direct_remote_rejections_total")
                                .increment(1);
                            self.dispatch_queued_block_direct(completed_peer);
                            return;
                        }
                        metrics::counter!("n42_block_direct_bytes_sent_total")
                            .increment(pending.bytes as u64);
                        match pending.frame {
                            PendingBlockDirectFrame::Complete => {
                                self.dispatch_queued_block_direct(completed_peer);
                            }
                            PendingBlockDirectFrame::Transfer { transfer_id } => {
                                if let Some(transfer) = self
                                    .outbound_block_direct_transfers
                                    .remove(&completed_peer)
                                    .filter(|transfer| transfer.manifest.transfer_id == transfer_id)
                                {
                                    metrics::histogram!("n42_block_direct_transfer_send_ms")
                                        .record(
                                            transfer.started_at.elapsed().as_secs_f64() * 1_000.0,
                                        );
                                    metrics::counter!("n42_block_direct_chunk_bytes_sent_total")
                                        .increment(transfer.data.len() as u64);
                                }
                                self.dispatch_queued_block_direct(completed_peer);
                            }
                        }
                    } else {
                        tracing::debug!(%peer, ?request_id, "received block direct ACK for unknown request");
                    }
                }
            },
            libp2p::request_response::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                let pending = self.pending_block_direct_requests.remove(&request_id);
                let failed_peer = pending.as_ref().map(|request| request.peer).unwrap_or(peer);
                let (bytes, elapsed_ms) = pending
                    .as_ref()
                    .map(|request| {
                        (
                            request.bytes,
                            request.started_at.elapsed().as_millis() as u64,
                        )
                    })
                    .unwrap_or_default();
                tracing::warn!(
                    %peer,
                    ?request_id,
                    ?error,
                    bytes,
                    elapsed_ms,
                    pending = self.pending_block_direct_requests.len(),
                    "N42_BLOCK_DIRECT_FAILURE: block direct send failed"
                );
                metrics::counter!("n42_block_direct_send_failures").increment(1);
                metrics::gauge!("n42_block_direct_pending")
                    .set(self.pending_block_direct_requests.len() as f64);
                self.outbound_block_direct_transfers.remove(&failed_peer);
                if let Some(pending) = pending
                    && pending.attempt < MAX_BLOCK_DIRECT_RETRIES
                {
                    let next_attempt = pending.attempt + 1;
                    let queue = self
                        .queued_block_direct_by_peer
                        .entry(failed_peer)
                        .or_default();
                    if queue.len() >= BLOCK_DIRECT_QUEUE_DEPTH {
                        // Preserve the failed older block and the contiguous
                        // prefix; a later suffix is the only safe eviction.
                        queue.pop_back();
                        metrics::counter!("n42_block_direct_retry_suffix_evictions_total")
                            .increment(1);
                    }
                    queue.push_front(QueuedBlockDirect {
                        data: pending.data,
                        transfer_id: match pending.frame {
                            PendingBlockDirectFrame::Complete => None,
                            PendingBlockDirectFrame::Transfer { transfer_id } => Some(transfer_id),
                        },
                        attempt: next_attempt,
                    });
                    metrics::counter!("n42_block_direct_retries_total").increment(1);
                    tracing::warn!(
                        %failed_peer,
                        next_attempt,
                        max_attempts = MAX_BLOCK_DIRECT_RETRIES + 1,
                        "N42_BLOCK_DIRECT_RETRY: requeued failed block at the ordered queue head"
                    );
                }
                let queued_total = self
                    .queued_block_direct_by_peer
                    .values()
                    .map(VecDeque::len)
                    .sum::<usize>();
                metrics::gauge!("n42_block_direct_queued").set(queued_total as f64);
                self.dispatch_queued_block_direct(failed_peer);
            }
            libp2p::request_response::Event::InboundFailure { .. } => {}
            libp2p::request_response::Event::ResponseSent { .. } => {}
        }
    }

    fn handle_gov5_block_push_event(
        &mut self,
        event: libp2p::request_response::Event<Gov5BlockPushRequest, Gov5BlockPushResponse>,
    ) {
        match event {
            libp2p::request_response::Event::Message {
                peer,
                message:
                    libp2p::request_response::Message::Request {
                        request, channel, ..
                    },
                ..
            } => {
                if !self.gov5_direct_inbound_authorized(peer) {
                    metrics::counter!(
                        "n42_gov5_block_push_rejected_total",
                        "reason" => "unauthorized"
                    )
                    .increment(1);
                    tracing::warn!(
                        target: "n42::interop::block",
                        %peer,
                        bytes = request.rlp.len(),
                        "rejected Gov5 direct block push from an unbound peer"
                    );
                    let _ = self
                        .swarm
                        .behaviour_mut()
                        .gov5_block_push
                        .send_response(channel, Gov5BlockPushResponse);
                    return;
                }
                metrics::counter!("n42_gov5_block_push_received_total").increment(1);
                if let Err(error) = self.retain_gov5_served_block_unverified(&request.rlp) {
                    tracing::warn!(
                        target: "n42::interop::block",
                        %peer,
                        %error,
                        "refusing to retain malformed gov5 block push"
                    );
                }
                self.emit_event(NetworkEvent::Gov5Block {
                    source: peer,
                    rlp: request.rlp.into(),
                });
                let _ = self
                    .swarm
                    .behaviour_mut()
                    .gov5_block_push
                    .send_response(channel, Gov5BlockPushResponse);
            }
            libp2p::request_response::Event::Message {
                peer,
                message: libp2p::request_response::Message::Response { .. },
                ..
            } => {
                tracing::debug!(%peer, "gov5 block push completed");
                metrics::counter!("n42_gov5_block_push_completed_total").increment(1);
            }
            libp2p::request_response::Event::OutboundFailure { peer, error, .. } => {
                tracing::warn!(%peer, ?error, "gov5 block direct push failed");
                metrics::counter!("n42_gov5_block_push_send_failures_total").increment(1);
            }
            libp2p::request_response::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, ?error, "inbound gov5 block push failed");
            }
            libp2p::request_response::Event::ResponseSent { .. } => {}
        }
    }

    fn handle_gov5_hotstuff_direct_event(
        &mut self,
        event: libp2p::request_response::Event<
            Gov5HotstuffDirectRequest,
            Gov5HotstuffDirectResponse,
        >,
    ) {
        match event {
            libp2p::request_response::Event::Message {
                peer,
                message:
                    libp2p::request_response::Message::Request {
                        request, channel, ..
                    },
                ..
            } => {
                // Direct request-response streams have no GossipSub peer
                // scoring or mesh admission. Admit only operator-trusted peers
                // or PeerIds already bound to the current validator set. A
                // routed (but not yet BLS-promoted) validator is allowed so its
                // first valid signed message can establish full authentication.
                if !self.gov5_direct_inbound_authorized(peer) {
                    metrics::counter!("n42_gov5_h2_direct_rejected_total", "reason" => "unauthorized")
                        .increment(1);
                    tracing::warn!(
                        target: "n42::interop::h2v4",
                        %peer,
                        bytes = request.data.len(),
                        "rejected Gov5 direct consensus message from an unbound peer"
                    );
                    let _ = self
                        .swarm
                        .behaviour_mut()
                        .gov5_hotstuff_direct
                        .send_response(channel, Gov5HotstuffDirectResponse);
                    return;
                }
                match decode_gov5_gossip_message(&request.data) {
                    // A connection that ends reads as the end of its streams:
                    // nothing came, and the sender counts nothing as delivered.
                    Err(_) if request.data.is_empty() => {
                        tracing::debug!(%peer, "Gov5 direct consensus stream ended empty");
                    }
                    // AM36 rule 1 / item 5 on Profile 1, as on the gossip
                    // topics: a message with a field out of range (a
                    // proposal whose justify QC is not for an earlier view
                    // among them) is not handed to the node. Like any other
                    // malformed direct message it is dropped and logged; the
                    // direct stream has no peer score to lower.
                    Ok(message)
                        if self.profile1.is_some()
                            && crate::gossipsub::profile1::h2_fields_in_range(&message)
                                .is_err() =>
                    {
                        metrics::counter!("n42_profile1_h2_out_of_range_total").increment(1);
                        metrics::counter!("n42_gov5_h2_direct_rejected_total", "reason" => "out_of_range")
                            .increment(1);
                        tracing::warn!(
                            target: "n42::interop::h2v4",
                            %peer,
                            kind = message.kind().as_str(),
                            "rejected Gov5 direct consensus message with a field out of range"
                        );
                    }
                    Ok(message) => {
                        metrics::counter!(
                            "n42_gov5_h2_direct_received_total",
                            "kind" => message.kind().as_str()
                        )
                        .increment(1);
                        if let Some(message) = self.queue_direct_check(peer, message) {
                            self.emit_event(NetworkEvent::Gov5H2Message {
                                source: peer,
                                message: Box::new(message),
                            });
                        }
                    }
                    Err(error) => {
                        metrics::counter!("n42_gov5_h2_direct_rejected_total").increment(1);
                        tracing::warn!(
                            target: "n42::interop::h2v4",
                            %peer,
                            %error,
                            "rejected malformed Gov5 direct consensus message"
                        );
                    }
                }
                let _ = self
                    .swarm
                    .behaviour_mut()
                    .gov5_hotstuff_direct
                    .send_response(channel, Gov5HotstuffDirectResponse);
            }
            libp2p::request_response::Event::Message {
                peer,
                message: libp2p::request_response::Message::Response { .. },
                ..
            } => {
                tracing::debug!(%peer, "Gov5 direct consensus delivery completed");
            }
            libp2p::request_response::Event::OutboundFailure { peer, error, .. } => {
                // Gov5 intentionally closes this one-way stream without an
                // acknowledgement. Gossip remains the independent fallback.
                tracing::debug!(%peer, ?error, "Gov5 direct consensus stream completed without ACK");
            }
            libp2p::request_response::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, ?error, "Gov5 direct consensus receive failed");
            }
            libp2p::request_response::Event::ResponseSent { .. } => {}
        }
    }

    fn handle_gov5_block_by_hash_event(
        &mut self,
        event: libp2p::request_response::Event<Gov5BlockByHashRequest, Gov5BlockByHashResponse>,
    ) {
        match event {
            libp2p::request_response::Event::Message {
                peer,
                message:
                    libp2p::request_response::Message::Request {
                        request, channel, ..
                    },
                ..
            } => {
                self.serve_gov5_block(peer, request.block_hash, channel);
            }
            libp2p::request_response::Event::Message {
                peer,
                message:
                    libp2p::request_response::Message::Response {
                        request_id,
                        response,
                    },
                ..
            } => {
                let rlp = Arc::unwrap_or_clone(response.rlp);
                self.take_fetched_block(peer, request_id, rlp);
            }
            libp2p::request_response::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                if let Some((block_hash, ..)) = self.pending_gov5_block_requests.remove(&request_id)
                {
                    let error_text = error.to_string();
                    if error_text.contains("supports none")
                        || error_text.contains("UnsupportedProtocols")
                    {
                        self.gov5_block_by_hash_peers.remove(&peer);
                    }
                    metrics::counter!("n42_gov5_block_fetch_failed_total").increment(1);
                    self.recent_gov5_block_requests.remove(&block_hash);
                    self.emit_event(NetworkEvent::Gov5BlockFetchFailed {
                        source: peer,
                        block_hash,
                        error: format!("the request failed: {error_text}"),
                        // Transport-level: the content was never seen.
                        permanent: false,
                        wrong_body: false,
                    });
                }
            }
            libp2p::request_response::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, %error, "gov5 block-by-hash inbound failure");
            }
            libp2p::request_response::Event::ResponseSent { .. } => {}
        }
    }

    /// Whether a range request to `peer` goes over `/2`: it advertised the
    /// protocol in Identify and has not refused it in the last hour.
    fn peer_speaks_range_v2(&mut self, peer: &PeerId) -> bool {
        if let Some(until) = self.gov5_range_v1_only.get(peer) {
            if Instant::now() < *until {
                return false;
            }
            self.gov5_range_v1_only.remove(peer);
        }
        self.gov5_range_v2_peers.contains(peer)
    }

    /// Sends a range request over `/rpc/bodies_by_range/1` (step 1).
    fn send_gov5_range_v1(&mut self, peer: PeerId, start: u64, count: u64) {
        let request = Gov5BodiesByRangeRequest {
            start,
            count,
            step: 1,
        };
        if request.validate().is_err() || self.gov5_status.is_none() {
            self.emit_event(NetworkEvent::Gov5RangeResponse {
                source: peer,
                start,
                count,
                outcome: Gov5RangeOutcome::Failed {
                    error: "range request not sendable".to_owned(),
                    unsupported: self.gov5_status.is_none(),
                },
            });
            return;
        }
        let request_id = self
            .swarm
            .behaviour_mut()
            .gov5_bodies_by_range
            .send_request(&peer, request);
        self.pending_gov5_range_requests
            .insert(request_id, (peer, start, count));
        metrics::counter!("n42_gov5_range_client_requests_total").increment(1);
        tracing::info!(
            target: "n42::interop::range",
            %peer,
            protocol = "/1",
            start,
            count,
            "range request sent"
        );
    }

    fn gov5_range_peer_is_authorized(&self, peer: &PeerId) -> bool {
        (self.reconnection.is_trusted(peer)
            || self.authenticated_peer_validator_map.contains_key(peer))
            && self.gov5_chain_authenticated_peers.contains(peer)
    }

    fn reject_gov5_range(
        &mut self,
        channel: libp2p::request_response::ResponseChannel<Gov5BodiesByRangeResponse>,
        code: u8,
        message: String,
    ) {
        let _ = self
            .swarm
            .behaviour_mut()
            .gov5_bodies_by_range
            .send_response(channel, Gov5BodiesByRangeResponse::Error { code, message });
    }

    fn handle_gov5_bodies_by_range_event(
        &mut self,
        event: libp2p::request_response::Event<Gov5BodiesByRangeRequest, Gov5BodiesByRangeResponse>,
    ) {
        match event {
            libp2p::request_response::Event::Message {
                peer,
                message:
                    libp2p::request_response::Message::Request {
                        request_id,
                        request,
                        channel,
                    },
                ..
            } => {
                if let Err(error) = request.validate() {
                    metrics::counter!(
                        "n42_gov5_range_requests_rejected_total",
                        "reason" => "invalid"
                    )
                    .increment(1);
                    self.reject_gov5_range(channel, 1, error.to_string());
                    return;
                }
                if !self.gov5_range_peer_is_authorized(&peer) {
                    metrics::counter!(
                        "n42_gov5_range_requests_rejected_total",
                        "reason" => "unauthorized"
                    )
                    .increment(1);
                    tracing::warn!(
                        target: "n42::interop::range",
                        %peer,
                        "refusing Gov5 range request before trusted chain authentication"
                    );
                    self.reject_gov5_range(
                        channel,
                        1,
                        "peer is not authorized for canonical range sync".to_owned(),
                    );
                    return;
                }
                let Some(reader) = self.gov5_canonical_blocks.clone() else {
                    metrics::counter!(
                        "n42_gov5_range_requests_rejected_total",
                        "reason" => "unavailable"
                    )
                    .increment(1);
                    self.reject_gov5_range(
                        channel,
                        2,
                        "canonical block provider is unavailable".to_owned(),
                    );
                    return;
                };
                let best = match reader.committed_head() {
                    Ok(best) => best,
                    Err(error) => {
                        metrics::counter!(
                            "n42_gov5_range_requests_rejected_total",
                            "reason" => "provider"
                        )
                        .increment(1);
                        self.reject_gov5_range(
                            channel,
                            2,
                            format!("canonical head lookup failed: {error}"),
                        );
                        return;
                    }
                };
                if request.start > best.saturating_add(2 * 1024) {
                    metrics::counter!(
                        "n42_gov5_range_requests_rejected_total",
                        "reason" => "future"
                    )
                    .increment(1);
                    self.reject_gov5_range(
                        channel,
                        1,
                        "range starts too far beyond the canonical head".to_owned(),
                    );
                    return;
                }
                if !self.gov5_range_stream_slot_free(&peer) {
                    metrics::counter!(
                        "n42_gov5_range_requests_rejected_total",
                        "reason" => "concurrency"
                    )
                    .increment(1);
                    self.reject_gov5_range(
                        channel,
                        1,
                        "too many range responses are already in flight".to_owned(),
                    );
                    return;
                }
                let Some(charge) = self.charge_gov5_range(peer, request.count) else {
                    metrics::counter!(
                        "n42_gov5_range_requests_rejected_total",
                        "reason" => "rate_limit"
                    )
                    .increment(1);
                    self.reject_gov5_range(
                        channel,
                        1,
                        "range block-rate limit exceeded".to_owned(),
                    );
                    return;
                };

                let fork_digest = self
                    .gov5_status
                    .expect("authorized Gov5 range peer requires interop status")
                    .genesis_hash
                    .as_slice()[..4]
                    .try_into()
                    .expect("four-byte genesis prefix");
                let response = Gov5BodiesByRangeResponse::Stream {
                    request,
                    fork_digest,
                    reader: reader
                        .answering(self.listed_for_answers(peer))
                        .charged(charge),
                };
                if self
                    .swarm
                    .behaviour_mut()
                    .gov5_bodies_by_range
                    .send_response(channel, response)
                    .is_err()
                {
                    metrics::counter!(
                        "n42_gov5_range_requests_rejected_total",
                        "reason" => "closed"
                    )
                    .increment(1);
                    tracing::debug!(%peer, ?request_id, "Gov5 range response channel closed");
                } else {
                    self.pending_gov5_ranges.insert(request_id, peer);
                    metrics::counter!("n42_gov5_range_requests_accepted_total").increment(1);
                    metrics::counter!("n42_gov5_range_blocks_requested_total")
                        .increment(request.count);
                    tracing::info!(
                        target: "n42::interop::range",
                        %peer,
                        ?request_id,
                        start = request.start,
                        count = request.count,
                        "serving Gov5 canonical block range"
                    );
                }
            }
            libp2p::request_response::Event::Message {
                peer,
                message:
                    libp2p::request_response::Message::Response {
                        request_id,
                        response,
                    },
                ..
            } => {
                let Some((_, start, count)) = self.pending_gov5_range_requests.remove(&request_id)
                else {
                    tracing::debug!(%peer, "unsolicited Gov5 range response");
                    return;
                };
                let outcome = match response {
                    Gov5BodiesByRangeResponse::Blocks(chunks) => {
                        let digest = self.gov5_status.map(|status| {
                            <[u8; 4]>::try_from(&status.genesis_hash.as_slice()[..4])
                                .expect("four genesis bytes")
                        });
                        let served = chunks.len();
                        // A chunk for another fork digest ends the usable reply.
                        let blocks: Vec<Vec<u8>> = chunks
                            .into_iter()
                            .take_while(|chunk| digest.is_none_or(|d| d == chunk.fork_digest))
                            .map(|chunk| chunk.rlp)
                            .collect();
                        if blocks.len() < served {
                            tracing::warn!(
                                target: "n42::interop::range",
                                %peer,
                                served,
                                kept = blocks.len(),
                                "Gov5 range reply carries a foreign fork digest; truncated"
                            );
                        }
                        metrics::counter!("n42_gov5_range_client_blocks_total")
                            .increment(blocks.len() as u64);
                        Gov5RangeOutcome::Blocks(blocks)
                    }
                    Gov5BodiesByRangeResponse::Error { code, message } => {
                        Gov5RangeOutcome::Refused { code, message }
                    }
                    Gov5BodiesByRangeResponse::Stream { .. } => {
                        Gov5RangeOutcome::Blocks(Vec::new())
                    }
                };
                log_range_outcome(&peer, "/1", start, count, None, &outcome);
                self.emit_event(NetworkEvent::Gov5RangeResponse {
                    source: peer,
                    start,
                    count,
                    outcome,
                });
            }
            libp2p::request_response::Event::InboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                self.pending_gov5_ranges.remove(&request_id);
                metrics::counter!("n42_gov5_range_response_failures_total").increment(1);
                tracing::debug!(%peer, ?request_id, %error, "Gov5 range response failed");
            }
            libp2p::request_response::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                let Some((_, start, count)) = self.pending_gov5_range_requests.remove(&request_id)
                else {
                    return;
                };
                let error = error.to_string();
                let unsupported =
                    error.contains("supports none") || error.contains("UnsupportedProtocols");
                metrics::counter!("n42_gov5_range_client_failures_total").increment(1);
                tracing::info!(target: "n42::interop::range", %peer, protocol = "/1", start, count, %error, unsupported, "range request failed");
                self.emit_event(NetworkEvent::Gov5RangeResponse {
                    source: peer,
                    start,
                    count,
                    outcome: Gov5RangeOutcome::Failed { error, unsupported },
                });
            }
            libp2p::request_response::Event::ResponseSent {
                peer, request_id, ..
            } => {
                self.pending_gov5_ranges.remove(&request_id);
                metrics::counter!("n42_gov5_range_responses_completed_total").increment(1);
                tracing::debug!(%peer, ?request_id, "Gov5 range response completed");
            }
        }
    }

    /// The peer whose share its range answers count in, as for a block by hash:
    /// itself when listed or without a list, `None` for all others together.
    fn listed_for_answers(&self, peer: PeerId) -> Option<PeerId> {
        let checks = self.message_checks.as_ref();
        checks
            .is_none_or(|checks| checks.is_member(&peer))
            .then_some(peer)
    }

    /// Takes `blocks` from the range quota of `peer`, `None` when it has not as
    /// many left.
    fn charge_gov5_range(&mut self, peer: PeerId, blocks: u64) -> Option<RangeCharge> {
        let now = Instant::now();
        let quota = self
            .gov5_range_quotas
            .entry(peer)
            .or_insert_with(|| Arc::new(Mutex::new(Gov5RangeQuota::new(now))));
        RangeCharge::take(quota, now, blocks)
    }

    /// Range streams (v1 and v2 together) stay within 2 per peer, and within 8
    /// for all peers that are not listed as members.
    fn gov5_range_stream_slot_free(&self, peer: &PeerId) -> bool {
        let pending = self
            .pending_gov5_ranges
            .values()
            .chain(self.pending_gov5_range_v2s.values());
        let checks = self.message_checks.as_ref();
        range_stream_slot_free(pending, peer, |peer| {
            checks.is_some_and(|checks| checks.is_listed(peer))
        })
    }

    fn gov5_fork_digest(&self) -> Option<[u8; 4]> {
        self.gov5_status.map(|status| {
            <[u8; 4]>::try_from(&status.genesis_hash.as_slice()[..4]).expect("four genesis bytes")
        })
    }

    fn reject_gov5_range_v2(
        &mut self,
        channel: libp2p::request_response::ResponseChannel<RangeV2Response>,
        reason: &'static str,
        code: u8,
        message: String,
    ) {
        metrics::counter!("n42_gov5_range_v2_requests_rejected_total", "reason" => reason)
            .increment(1);
        let _ = self
            .swarm
            .behaviour_mut()
            .gov5_bodies_by_range_v2
            .send_response(channel, RangeV2Response::Error { code, message });
    }

    /// `bodies_by_range/2` (sync standard section 5.1). Access, concurrency
    /// and the block-rate quota are those of `/1`; over quota is RATE_LIMITED.
    fn handle_gov5_bodies_by_range_v2_event(
        &mut self,
        event: libp2p::request_response::Event<RangeV2Request, RangeV2Response>,
    ) {
        use libp2p::request_response::{Event, Message, OutboundFailure};
        match event {
            Event::Message {
                peer,
                message:
                    Message::Request {
                        request_id,
                        request,
                        channel,
                    },
                ..
            } => {
                if let Err(message) = request.validate() {
                    self.reject_gov5_range_v2(
                        channel,
                        "invalid",
                        result_code::INVALID_REQUEST,
                        message,
                    );
                    return;
                }
                // Section 6.3: `/2` is served to any peer that completed a
                // matching Status, trusted or not, under the quotas below.
                if !self.gov5_chain_authenticated_peers.contains(&peer) {
                    self.reject_gov5_range_v2(
                        channel,
                        "unauthorized",
                        result_code::INVALID_REQUEST,
                        "peer has not completed a matching status exchange".to_owned(),
                    );
                    return;
                }
                let (Some(reader), Some(fork_digest)) =
                    (self.gov5_canonical_blocks.clone(), self.gov5_fork_digest())
                else {
                    self.reject_gov5_range_v2(
                        channel,
                        "unavailable",
                        result_code::SERVER_ERROR,
                        "canonical block provider is unavailable".to_owned(),
                    );
                    return;
                };
                if !self.gov5_range_stream_slot_free(&peer) {
                    self.reject_gov5_range_v2(
                        channel,
                        "concurrency",
                        result_code::RATE_LIMITED,
                        GOV5_RETRY_AFTER_MS.to_owned(),
                    );
                    return;
                }
                let Some(charge) = self.charge_gov5_range(peer, request.count) else {
                    self.reject_gov5_range_v2(
                        channel,
                        "rate_limit",
                        result_code::RATE_LIMITED,
                        GOV5_RETRY_AFTER_MS.to_owned(),
                    );
                    return;
                };
                let reader = reader
                    .answering(self.listed_for_answers(peer))
                    .charged(charge);
                let response = range_v2_response(request, fork_digest, reader);
                if self
                    .swarm
                    .behaviour_mut()
                    .gov5_bodies_by_range_v2
                    .send_response(channel, response)
                    .is_err()
                {
                    tracing::debug!(%peer, ?request_id, "Gov5 range v2 response channel closed");
                } else {
                    self.pending_gov5_range_v2s.insert(request_id, peer);
                    metrics::counter!("n42_gov5_range_v2_requests_accepted_total").increment(1);
                    tracing::info!(
                        target: "n42::interop::range",
                        %peer,
                        ?request_id,
                        start = request.start,
                        count = request.count,
                        headers_only = request.headers_only(),
                        "serving bodies_by_range/2"
                    );
                }
            }
            Event::Message {
                peer,
                message:
                    Message::Response {
                        request_id,
                        response,
                    },
                ..
            } => {
                let Some((_, request)) = self.pending_gov5_range_v2_requests.remove(&request_id)
                else {
                    tracing::debug!(%peer, "unsolicited Gov5 range v2 response");
                    return;
                };
                let mut end = None;
                let outcome = match response {
                    RangeV2Response::Reply(reply) => {
                        end = reply.end;
                        let digest = self.gov5_fork_digest().unwrap_or_default();
                        match check_range_v2_reply(&request, reply, digest) {
                            RangeV2Verdict::Payloads(blocks) => {
                                metrics::counter!("n42_gov5_range_client_blocks_total")
                                    .increment(blocks.len() as u64);
                                Gov5RangeOutcome::Blocks(blocks)
                            }
                            RangeV2Verdict::Refused { code, message } => {
                                Gov5RangeOutcome::Refused { code, message }
                            }
                            RangeV2Verdict::Soft(reason) => Gov5RangeOutcome::Failed {
                                error: reason.to_owned(),
                                unsupported: false,
                            },
                            RangeV2Verdict::Unavailable {
                                reason,
                                retry_after,
                            } => Gov5RangeOutcome::Unavailable {
                                canonical_end: reason == crate::sync_v11::end_reason::CANONICAL_END,
                                retry_after,
                            },
                            RangeV2Verdict::Fault(reason) => {
                                metrics::counter!(
                                    "n42_gov5_range_v2_client_faults_total",
                                    "reason" => reason
                                )
                                .increment(1);
                                Gov5RangeOutcome::Faulty { reason }
                            }
                        }
                    }
                    RangeV2Response::Error { code, message } => {
                        Gov5RangeOutcome::Refused { code, message }
                    }
                    RangeV2Response::Stream { .. } => Gov5RangeOutcome::Blocks(Vec::new()),
                };
                log_range_outcome(&peer, "/2", request.start, request.count, end, &outcome);
                self.emit_event(NetworkEvent::Gov5RangeResponse {
                    source: peer,
                    start: request.start,
                    count: request.count,
                    outcome,
                });
            }
            Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                let Some((_, request)) = self.pending_gov5_range_v2_requests.remove(&request_id)
                else {
                    return;
                };
                if matches!(error, OutboundFailure::UnsupportedProtocols) {
                    // Section 5.0: fall back to `/1` and keep asking it there
                    // for an hour; the request is not lost.
                    tracing::info!(
                        target: "n42::interop::range",
                        %peer,
                        "peer refused bodies_by_range/2; using /1 for an hour"
                    );
                    self.gov5_range_v1_only
                        .insert(peer, Instant::now() + GOV5_RANGE_V1_ONLY_FOR);
                    self.send_gov5_range_v1(peer, request.start, request.count);
                    return;
                }
                metrics::counter!("n42_gov5_range_client_failures_total").increment(1);
                tracing::info!(
                    target: "n42::interop::range",
                    %peer,
                    protocol = "/2",
                    start = request.start,
                    count = request.count,
                    %error,
                    "range request failed"
                );
                self.emit_event(NetworkEvent::Gov5RangeResponse {
                    source: peer,
                    start: request.start,
                    count: request.count,
                    outcome: Gov5RangeOutcome::Failed {
                        error: error.to_string(),
                        unsupported: false,
                    },
                });
            }
            Event::InboundFailure { request_id, .. } | Event::ResponseSent { request_id, .. } => {
                self.pending_gov5_range_v2s.remove(&request_id);
            }
        }
    }

    fn reject_gov5_commit_qc(
        &mut self,
        channel: libp2p::request_response::ResponseChannel<CommitQcResponse>,
        (peer, request): (PeerId, &CommitQcRequest),
        reason: &'static str,
        code: u8,
        message: String,
    ) {
        metrics::counter!("n42_gov5_commit_qc_requests_rejected_total", "reason" => reason)
            .increment(1);
        tracing::info!(
            target: "n42::interop::range",
            %peer,
            number = request.number,
            hash = %request.hash,
            code,
            reason,
            "commit_qc/1 refused"
        );
        let _ = self
            .swarm
            .behaviour_mut()
            .gov5_commit_qc
            .send_response(channel, CommitQcResponse::Error { code, message });
    }

    /// `commit_qc/1` (sync standard section 5.2): served to any peer that
    /// completed a matching Status, at most 4 per second each.
    fn handle_gov5_commit_qc_event(
        &mut self,
        event: libp2p::request_response::Event<CommitQcRequest, CommitQcResponse>,
    ) {
        use libp2p::request_response::{Event, Message, OutboundFailure};
        match event {
            Event::Message {
                peer,
                message:
                    Message::Request {
                        request_id,
                        request,
                        channel,
                    },
                ..
            } => {
                if !self.gov5_chain_authenticated_peers.contains(&peer) {
                    self.reject_gov5_commit_qc(
                        channel,
                        (peer, &request),
                        "unauthorized",
                        result_code::INVALID_REQUEST,
                        "peer has not completed a matching status exchange".to_owned(),
                    );
                    return;
                }
                let now = Instant::now();
                let window = self.gov5_commit_qc_windows.entry(peer).or_insert((now, 0));
                if now.saturating_duration_since(window.0) >= Duration::from_secs(1) {
                    *window = (now, 0);
                }
                if window.1 >= GOV5_COMMIT_QC_PER_SECOND
                    || self.pending_gov5_commit_qcs.len() >= MAX_PENDING_GOV5_COMMIT_QCS
                {
                    self.reject_gov5_commit_qc(
                        channel,
                        (peer, &request),
                        "rate_limit",
                        result_code::RATE_LIMITED,
                        GOV5_RETRY_AFTER_MS.to_owned(),
                    );
                    return;
                }
                window.1 += 1;
                let Some(reader) = self.gov5_canonical_blocks.clone() else {
                    self.reject_gov5_commit_qc(
                        channel,
                        (peer, &request),
                        "unavailable",
                        result_code::SERVER_ERROR,
                        "canonical block provider is unavailable".to_owned(),
                    );
                    return;
                };
                let response = CommitQcResponse::Lookup {
                    request,
                    source: Box::new(CommitQcSource {
                        reader,
                        persisted_qc: self.gov5_committed_qc.clone(),
                        requester: Some(peer),
                    }),
                };
                if self
                    .swarm
                    .behaviour_mut()
                    .gov5_commit_qc
                    .send_response(channel, response)
                    .is_ok()
                {
                    self.pending_gov5_commit_qcs.insert(request_id, peer);
                    metrics::counter!("n42_gov5_commit_qc_requests_accepted_total").increment(1);
                }
            }
            Event::Message {
                peer,
                message:
                    Message::Response {
                        request_id,
                        response,
                    },
                ..
            } => {
                let Some((_, request)) = self.pending_gov5_commit_qc_requests.remove(&request_id)
                else {
                    return;
                };
                let outcome = match response {
                    CommitQcResponse::Found(payload) => Gov5CommitQcOutcome::Found(payload),
                    CommitQcResponse::Error { code, message } => {
                        Gov5CommitQcOutcome::Refused { code, message }
                    }
                    CommitQcResponse::Lookup { .. } => Gov5CommitQcOutcome::Failed {
                        error: "unexpected local lookup".to_owned(),
                        unsupported: false,
                    },
                };
                match &outcome {
                    Gov5CommitQcOutcome::Found(payload) => tracing::info!(
                        target: "n42::interop::range",
                        %peer,
                        number = request.number,
                        hash = %request.hash,
                        qc_bytes = payload.qc_wire.len(),
                        headers = payload.headers.len(),
                        "commit_qc reply"
                    ),
                    Gov5CommitQcOutcome::Refused { code, message } => tracing::info!(
                        target: "n42::interop::range",
                        %peer,
                        number = request.number,
                        code,
                        %message,
                        "commit_qc refused"
                    ),
                    Gov5CommitQcOutcome::Failed { .. } => {}
                }
                self.emit_event(NetworkEvent::Gov5CommitQcResponse {
                    source: peer,
                    request,
                    outcome,
                });
            }
            Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                let Some((_, request)) = self.pending_gov5_commit_qc_requests.remove(&request_id)
                else {
                    return;
                };
                let unsupported = matches!(error, OutboundFailure::UnsupportedProtocols);
                tracing::info!(
                    target: "n42::interop::range",
                    %peer,
                    number = request.number,
                    %error,
                    unsupported,
                    "commit_qc request failed"
                );
                self.emit_event(NetworkEvent::Gov5CommitQcResponse {
                    source: peer,
                    request,
                    outcome: Gov5CommitQcOutcome::Failed {
                        error: error.to_string(),
                        unsupported,
                    },
                });
            }
            Event::InboundFailure { request_id, .. } | Event::ResponseSent { request_id, .. } => {
                self.pending_gov5_commit_qcs.remove(&request_id);
            }
        }
    }

    /// Whether `peer` is known to be a member: a configured validator
    /// binding, or a peer authenticated as a validator.
    /// TC gap R2: logs a refused view_cert request at debug, at most once
    /// per second per reason (with the count suppressed since), and counts
    /// it in `n42_view_cert_requests_dropped_total{reason}`.
    fn note_view_cert_refusal(&mut self, peer: PeerId, reason: &'static str) {
        metrics::counter!("n42_view_cert_requests_dropped_total", "reason" => reason).increment(1);
        let now = Instant::now();
        let entry = self
            .view_cert_refusal_log
            .entry(reason)
            .or_insert((now - Duration::from_secs(2), 0));
        if now.saturating_duration_since(entry.0) >= Duration::from_secs(1) {
            tracing::debug!(target: "n42::net", %peer, reason, suppressed = entry.1, "view cert request refused");
            *entry = (now, 0);
        } else {
            entry.1 += 1;
        }
    }

    fn is_known_validator_peer(&self, peer: &PeerId) -> bool {
        self.authenticated_peer_validator_map.contains_key(peer)
            || self
                .expected_validator_peer_ids
                .values()
                .any(|expected| expected == peer)
    }

    /// AM42 transport `/rpc/consensus_msg/1/ssz_snappy`. Inbound: the ruled
    /// order up to the signature check here, the check on the blocking
    /// pool, the answer and the event in [`Self::finish_consensus_msg`].
    /// Outbound: the result byte or the failure goes to the sender's peer
    /// bookkeeping.
    fn handle_consensus_msg_event(
        &mut self,
        event: libp2p::request_response::Event<crate::consensus_msg::ConsensusMsgRequest, u8>,
    ) {
        use crate::consensus_msg::{ReceiveContext, Received};
        use libp2p::request_response::{Event, Message, OutboundFailure};
        match event {
            Event::Message {
                peer,
                message:
                    Message::Request {
                        request, channel, ..
                    },
                ..
            } => {
                let settings = self
                    .consensus_msg_config
                    .window()
                    .zip(self.consensus_msg_config.keys());
                let state = crate::consensus_msg::serving_state(
                    self.h2_v4_identity.is_some() && self.consensus_msg_serving,
                    self.consensus_msg_member,
                    settings.is_some(),
                );
                let (identity, window, committees) = match (state, self.h2_v4_identity, settings) {
                    (
                        crate::consensus_msg::Serving::Ready,
                        Some(identity),
                        Some((window, committees)),
                    ) => (identity, window, committees),
                    (crate::consensus_msg::Serving::NotReady, ..) => {
                        // A member whose consensus loop has not set the
                        // window and the keys yet: "not accepted now" (2),
                        // before the envelope decode and any signature
                        // check (the codec has read and decompressed the
                        // frame, as for every request) and without a
                        // rate-limit entry. The sender keeps the peer and
                        // tries again with its next Timeout.
                        self.answer_consensus_msg(
                            peer,
                            channel,
                            crate::consensus_msg::RESULT_RATE_LIMITED,
                            "not_ready",
                        );
                        return;
                    }
                    _ => {
                        // Not a node that takes these (no Profile-1
                        // participant service, or a follower, whose node
                        // layer never sets the keys): no reply, the channel
                        // drops, and the sender never counts this node as
                        // supporting the protocol.
                        metrics::counter!(
                            "n42_consensus_msg_requests_total",
                            "result" => "unsupported",
                            "stage" => "not_served"
                        )
                        .increment(1);
                        return;
                    }
                };
                let ctx = ReceiveContext { identity, window };
                if self.message_checks.is_some() {
                    let admitted = self.consensus_msg_receiver.admit_timeout(
                        peer,
                        &request.0,
                        Instant::now(),
                        ctx,
                        &committees,
                    );
                    let refused = match admitted {
                        Err(code) => Some((channel, code)),
                        Ok((envelope, keys)) => {
                            let signer = crate::message_checks::claimed_signer(&envelope.message)
                                .and_then(|signer| keys.get(usize::try_from(signer).ok()?));
                            match signer {
                                Some(key) => self
                                    .queue_request_check(peer, *envelope, key.to_bytes(), channel)
                                    .err()
                                    .map(|channel| (channel, self.consensus_msg_receiver.busy())),
                                None => Some((channel, crate::consensus_msg::RESULT_INVALID)),
                            }
                        }
                    };
                    if let Some((channel, code)) = refused {
                        self.answer_consensus_msg(peer, channel, code, "admit");
                    }
                    return;
                }
                // The receiver picks the keys by the Timeout's view: on
                // Profile 1 (every serving node) one set for every view.
                match self.consensus_msg_receiver.receive(
                    peer,
                    &request.0,
                    Instant::now(),
                    ctx,
                    &committees,
                    &self.consensus_msg_slots,
                ) {
                    Received::Answer(code) => {
                        self.answer_consensus_msg(peer, channel, code, "admit");
                    }
                    Received::Verify(envelope, keys, permit) => {
                        let done = self.consensus_msg_checked_tx.clone();
                        let arrival = self.arrivals.arrival();
                        self.check_threads.run(move || {
                            let arrival = arrival;
                            let verified_key = crate::consensus_msg::verify_timeout_signature(
                                identity, &keys, &envelope,
                            );
                            drop(permit);
                            let _ = done.send(ConsensusMsgChecked {
                                peer,
                                channel,
                                envelope,
                                verified_key,
                                arrival,
                            });
                        });
                    }
                }
            }
            Event::Message {
                peer,
                message:
                    Message::Response {
                        request_id,
                        response,
                    },
                ..
            } => {
                if self
                    .pending_consensus_msg_sends
                    .remove(&request_id)
                    .is_some()
                {
                    metrics::counter!(
                        "n42_consensus_msg_send_results_total",
                        "result" => consensus_msg_result_label(response)
                    )
                    .increment(1);
                    let retry = self.consensus_msg_retry_after();
                    self.consensus_msg_sender.on_sent(
                        peer,
                        Some(response),
                        false,
                        Instant::now(),
                        retry,
                    );
                }
            }
            Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                if self
                    .pending_consensus_msg_sends
                    .remove(&request_id)
                    .is_some()
                {
                    let unsupported = matches!(error, OutboundFailure::UnsupportedProtocols);
                    metrics::counter!(
                        "n42_consensus_msg_send_results_total",
                        "result" => if unsupported { "unsupported" } else { "no_reply" }
                    )
                    .increment(1);
                    tracing::debug!(target: "n42::net", %peer, %error, "consensus_msg: no reply");
                    let retry = self.consensus_msg_retry_after();
                    self.consensus_msg_sender.on_sent(
                        peer,
                        None,
                        unsupported,
                        Instant::now(),
                        retry,
                    );
                }
            }
            Event::InboundFailure { .. } | Event::ResponseSent { .. } => {}
        }
        metrics::gauge!("n42_consensus_msg_supported_peers")
            .set(self.consensus_msg_sender.supported_peers() as f64);
    }

    /// A signature check finished: answer the request, and hand a valid
    /// Timeout to the node. Nothing is republished on gossip.
    fn finish_consensus_msg(&mut self, checked: ConsensusMsgChecked) {
        let ConsensusMsgChecked {
            peer,
            channel,
            envelope,
            verified_key,
            arrival,
        } = checked;
        let code = self.consensus_msg_receiver.finish(verified_key.is_some());
        self.answer_consensus_msg(peer, channel, code, "checked");
        if let Some(verified_key) = verified_key
            && Backlogged::Lost
                == self.try_emit(
                    NetworkEvent::ConsensusMsgTimeout {
                        source: peer,
                        envelope,
                        verified_key,
                    },
                    false,
                )
        {
            // Without message checks nobody looked at who signed it.
            arrival.own_not_checked();
        }
    }

    fn answer_consensus_msg(
        &mut self,
        peer: PeerId,
        channel: libp2p::request_response::ResponseChannel<u8>,
        code: u8,
        stage: &'static str,
    ) {
        metrics::counter!(
            "n42_consensus_msg_requests_total",
            "result" => consensus_msg_result_label(code),
            "stage" => stage
        )
        .increment(1);
        tracing::debug!(target: "n42::net", %peer, code, stage, "consensus_msg answered");
        let _ = self
            .swarm
            .behaviour_mut()
            .consensus_msg
            .send_response(channel, code);
    }

    /// A peer that left three sends unanswered is tried again after four
    /// base timeouts (eight windows).
    fn consensus_msg_retry_after(&self) -> Duration {
        self.consensus_msg_config
            .window()
            .map_or(Duration::from_secs(48), |window| window * 8)
    }

    /// AM42: whether this node is a member that will run the consensus loop
    /// (it holds a validator key; not a follower or observer). Such a node
    /// answers 2 ("not accepted now") to `/rpc/consensus_msg/1` until its
    /// node layer has set the window and the keys; any other node gives no
    /// reply. Call before running the service.
    pub fn set_consensus_msg_member(&mut self, member: bool) {
        self.consensus_msg_member = member;
    }

    /// AM42: sizes the receiver's backstop after the swarm's
    /// `max_established_total`, twice [`crate::consensus_msg::PER_PEER_KEYS`]
    /// per connection the swarm can hold. Call before running the service;
    /// held entries are dropped.
    pub fn set_consensus_msg_peer_limit(&mut self, max_established_total: u32) {
        self.consensus_msg_receiver = crate::consensus_msg::ConsensusMsgReceiver::with_peer_limit(
            usize::try_from(max_established_total).unwrap_or(usize::MAX),
        );
    }

    /// The sender: this node's own Timeout to every connected peer not known
    /// to refuse the protocol or backed off for not replying.
    fn send_consensus_msg(&mut self, envelope: H2V4Envelope, except: Option<PeerId>) {
        if !self.consensus_msg_serving {
            return;
        }
        let bytes = match crate::h2_v4::encode_envelope(&envelope) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(target: "n42::net", %error, "consensus_msg: envelope does not encode");
                return;
            }
        };
        // Every connected peer. In unbound Profile-1 mode (no
        // `p2p_peer_id` bindings, the normal mode for mixed gov5/rs
        // geneses) no peer is known as a validator, so a validator filter
        // would send nothing. A follower gives no reply and the sender's
        // back-off skips it after three sends.
        let mut connected: Vec<PeerId> = self.swarm.connected_peers().copied().collect();
        connected.retain(|peer| Some(*peer) != except);
        let targets = self.consensus_msg_sender.targets(connected, Instant::now());
        for peer in &targets {
            let request_id = self.swarm.behaviour_mut().consensus_msg.send_request(
                peer,
                crate::consensus_msg::ConsensusMsgRequest(bytes.clone()),
            );
            self.pending_consensus_msg_sends.insert(request_id, *peer);
        }
        self.consensus_msg_sender.sent += targets.len() as u64;
        metrics::counter!("n42_consensus_msg_sent_total").increment(targets.len() as u64);
    }

    /// V14-1 `/rpc/view_report/1/ssz_snappy`: inbound requests go to the
    /// node layer (it signs), at most one per peer and second; replies go
    /// back with the nonce of the request they answer.
    fn handle_view_report_event(
        &mut self,
        event: libp2p::request_response::Event<ViewReportRequest, ViewReportResponse>,
    ) {
        use libp2p::request_response::{Event, Message};
        match event {
            Event::Message {
                peer,
                message: Message::Request {
                    request, channel, ..
                },
                ..
            } => {
                if !self.view_report_serving {
                    // No reply: the channel drops and the stream closes.
                    metrics::counter!("n42_view_report_requests_dropped_total").increment(1);
                    return;
                }
                // Any peer is answered (n42-90, 2026-12-03). Known members
                // (configured bindings from `ValidatorInfo.p2p_peer_id`, or
                // peers authenticated as a validator) never count against the
                // stranger pending bound and are never dropped by it; the
                // limiter is charged only when the request is queued.
                let known_member = self.is_known_validator_peer(&peer);
                let request_id = match self.view_report_queue.offer(
                    peer,
                    known_member,
                    channel,
                    Instant::now(),
                ) {
                    Ok(request_id) => request_id,
                    Err((refusal, _channel)) => {
                        // No reply: the channel drops and the stream closes.
                        tracing::trace!(target: "n42::net", %peer, ?refusal, "view report request dropped");
                        metrics::counter!("n42_view_report_requests_dropped_total").increment(1);
                        return;
                    }
                };
                self.emit_event(NetworkEvent::ViewReportRequest {
                    peer,
                    request_id,
                    nonce: request.0,
                });
            }
            Event::Message {
                peer,
                message: Message::Response {
                    request_id,
                    response,
                },
                ..
            } => {
                let Some((_, nonce)) = self.pending_view_report_requests.remove(&request_id)
                else {
                    return;
                };
                self.emit_event(NetworkEvent::ViewReportResponse {
                    peer,
                    nonce,
                    outcome: Ok(response.0),
                });
            }
            Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                let Some((_, nonce)) = self.pending_view_report_requests.remove(&request_id)
                else {
                    return;
                };
                tracing::debug!(target: "n42::net", %peer, %error, "view report: no reply");
                self.emit_event(NetworkEvent::ViewReportResponse {
                    peer,
                    nonce,
                    outcome: Err(error.to_string()),
                });
            }
            Event::InboundFailure { .. } | Event::ResponseSent { .. } => {}
        }
    }

    /// TC gap `/rpc/view_cert/1/ssz_snappy` (R2): inbound requests from
    /// members go to the node layer (it holds the certificates), at most one
    /// per member and second; a stranger gets no reply. Replies go back with
    /// the view of the request they answer.
    fn handle_view_cert_event(
        &mut self,
        event: libp2p::request_response::Event<ViewCertRequest, ViewCertResponse>,
    ) {
        use libp2p::request_response::{Event, Message};
        match event {
            Event::Message {
                peer,
                message:
                    Message::Request {
                        request, channel, ..
                    },
                ..
            } => {
                // Served on the swarms that serve view reports (Profile-1
                // participants) to ANY connected peer (rule draft 6): never
                // refused only because the peer is not mapped to a member
                // yet. Two limits: one reply per peer and second (bounded
                // map, oldest evicted), and the global limit G, which counts
                // and applies to unmapped peers only. A refusal closes the
                // stream without a reply.
                if !self.view_report_serving {
                    self.note_view_cert_refusal(peer, "not_serving");
                    return;
                }
                let committee = self
                    .view_cert_committee
                    .load(std::sync::atomic::Ordering::Relaxed);
                // Draft 6: a peer mapped to a member at this moment skips
                // the global limit (the per-peer limit still applies).
                let mapped = self.is_known_validator_peer(&peer);
                let request_id = match self.view_cert_gate.offer(
                    peer,
                    mapped,
                    channel,
                    Instant::now(),
                    committee,
                ) {
                    Ok(request_id) => request_id,
                    Err((reason, _channel)) => {
                        self.note_view_cert_refusal(peer, reason);
                        return;
                    }
                };
                self.emit_event(NetworkEvent::ViewCertRequest {
                    peer,
                    request_id,
                    view: request.0,
                });
            }
            Event::Message {
                peer,
                message:
                    Message::Response {
                        request_id,
                        response,
                    },
                ..
            } => {
                let Some((_, view)) = self.pending_view_cert_requests.remove(&request_id) else {
                    return;
                };
                self.emit_event(NetworkEvent::ViewCertResponse {
                    peer,
                    view,
                    outcome: Ok(response),
                });
            }
            Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                let Some((_, view)) = self.pending_view_cert_requests.remove(&request_id) else {
                    return;
                };
                tracing::debug!(target: "n42::net", %peer, %error, "view cert: no reply");
                self.emit_event(NetworkEvent::ViewCertResponse {
                    peer,
                    view,
                    outcome: Err(error.to_string()),
                });
            }
            Event::InboundFailure { .. } | Event::ResponseSent { .. } => {}
        }
    }

    fn handle_gov5_status_event(
        &mut self,
        event: libp2p::request_response::Event<Gov5Status, Gov5Status>,
    ) {
        let Some(local_status) = self.current_gov5_status() else {
            return;
        };
        match event {
            libp2p::request_response::Event::Message {
                peer,
                message:
                    libp2p::request_response::Message::Request {
                        request, channel, ..
                    },
                ..
            } => {
                if request.genesis_hash != local_status.genesis_hash {
                    self.gov5_chain_authenticated_peers.remove(&peer);
                    tracing::warn!(%peer, remote_genesis = %request.genesis_hash, local_genesis = %local_status.genesis_hash, "gov5 status genesis mismatch");
                } else {
                    self.gov5_chain_authenticated_peers.insert(peer);
                    self.emit_event(NetworkEvent::Gov5PeerStatus {
                        peer,
                        height: request.current_height,
                    });
                }
                let _ = self
                    .swarm
                    .behaviour_mut()
                    .gov5_status
                    .send_response(channel, local_status);
            }
            libp2p::request_response::Event::Message {
                peer,
                message: libp2p::request_response::Message::Response { response, .. },
                ..
            } => {
                if response.genesis_hash == local_status.genesis_hash {
                    self.gov5_chain_authenticated_peers.insert(peer);
                    self.emit_event(NetworkEvent::Gov5PeerStatus {
                        peer,
                        height: response.current_height,
                    });
                    metrics::counter!("n42_gov5_status_succeeded_total").increment(1);
                    tracing::debug!(%peer, height = response.current_height, "validated gov5 status response");
                } else {
                    self.gov5_chain_authenticated_peers.remove(&peer);
                    metrics::counter!("n42_gov5_status_failed_total").increment(1);
                    tracing::warn!(%peer, remote_genesis = %response.genesis_hash, local_genesis = %local_status.genesis_hash, "rejected gov5 status response for another genesis");
                }
            }
            libp2p::request_response::Event::OutboundFailure { peer, error, .. } => {
                metrics::counter!("n42_gov5_status_failed_total").increment(1);
                tracing::info!(%peer, %error, "gov5 status outbound exchange failed");
            }
            libp2p::request_response::Event::InboundFailure { peer, error, .. } => {
                metrics::counter!("n42_gov5_status_failed_total").increment(1);
                tracing::info!(%peer, %error, "gov5 status inbound exchange failed");
            }
            libp2p::request_response::Event::ResponseSent { .. } => {}
        }
    }

    fn observe_block_announcement(&mut self, data: &[u8], source: &'static str) -> bool {
        let duplicate = self.recent_block_announcements.observe(data);
        if duplicate {
            metrics::counter!("n42_block_announcement_dup_raw_total", "source" => source)
                .increment(1);
            metrics::counter!(
                "n42_block_announcement_dup_raw_bytes_total",
                "source" => source
            )
            .increment(data.len() as u64);
            metrics::histogram!("n42_block_announcement_dup_raw_bytes", "source" => source)
                .record(data.len() as f64);
        }
        duplicate
    }

    fn handle_tx_forward_event(
        &mut self,
        event: libp2p::request_response::Event<TxForwardRequest, TxForwardResponse>,
    ) {
        match event {
            libp2p::request_response::Event::Message { peer, message, .. } => match message {
                libp2p::request_response::Message::Request {
                    request, channel, ..
                } => {
                    let count = request.txs.len();
                    metrics::counter!("n42_tx_forward_batches_received").increment(1);
                    metrics::counter!("n42_tx_forward_txs_received").increment(count as u64);
                    if self.authenticated_peer_validator_map.contains_key(&peer) {
                        tracing::debug!(%peer, count, "received forwarded tx batch from validator");
                        self.emit_event(NetworkEvent::TxForwardReceived {
                            source: peer,
                            txs: request.txs,
                        });
                        if self
                            .swarm
                            .behaviour_mut()
                            .tx_forward
                            .send_response(
                                channel,
                                TxForwardResponse {
                                    accepted: true,
                                    remaining_credit: None,
                                },
                            )
                            .is_err()
                        {
                            tracing::warn!(%peer, "failed to send tx forward ACK");
                        }
                    } else {
                        tracing::warn!(%peer, count, "rejected tx forward from unauthenticated peer");
                        if self
                            .swarm
                            .behaviour_mut()
                            .tx_forward
                            .send_response(
                                channel,
                                TxForwardResponse {
                                    accepted: false,
                                    remaining_credit: Some(0),
                                },
                            )
                            .is_err()
                        {
                            tracing::warn!(%peer, "failed to send tx forward rejection");
                        }
                    }
                }
                libp2p::request_response::Message::Response { response, .. } => {
                    if response.remaining_credit.is_some() {
                        self.emit_event(NetworkEvent::TxForwardCreditUpdate {
                            remaining_credit: response.remaining_credit,
                        });
                    }
                }
            },
            libp2p::request_response::Event::OutboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, ?error, "tx forward send failed");
            }
            libp2p::request_response::Event::InboundFailure { .. } => {}
            libp2p::request_response::Event::ResponseSent { .. } => {}
        }
    }

    fn handle_mdns_event(&mut self, event: libp2p::mdns::Event) {
        match event {
            libp2p::mdns::Event::Discovered(peers) => {
                if self.identify_private {
                    // The transport keeps mDNS off in this mode; ignore any
                    // discovery that still arrives.
                    tracing::debug!("mDNS discovery ignored (N42_H2_IDENTIFY_PRIVATE)");
                    return;
                }
                for (peer_id, addr) in peers {
                    tracing::info!(%peer_id, %addr, "mDNS: discovered peer");
                    // Avoid add_explicit_peer() — explicit peers are excluded from
                    // GossipSub mesh formation. Dial instead and let heartbeat add them.
                    self.reconnection
                        .register_peer(peer_id, vec![addr.clone()], false);
                    if let Err(e) = self.swarm.dial(addr.clone()) {
                        tracing::debug!(%peer_id, error = %e, "mDNS dial failed");
                    }
                }
            }
            libp2p::mdns::Event::Expired(peers) => {
                for (peer_id, _) in peers {
                    tracing::debug!(%peer_id, "mDNS: peer expired");
                }
            }
        }
    }

    fn handle_kademlia_event(&mut self, event: libp2p::kad::Event) {
        match event {
            libp2p::kad::Event::RoutingUpdated {
                peer, addresses, ..
            } => {
                tracing::debug!(%peer, addrs = addresses.len(), "kademlia routing updated");
            }
            libp2p::kad::Event::OutboundQueryProgressed { result, .. } => match result {
                libp2p::kad::QueryResult::GetClosestPeers(Ok(ok)) => {
                    tracing::debug!(peers = ok.peers.len(), "kademlia closest peers query done");
                    // The transport keeps Kademlia off in private mode.
                    let discovered = if self.identify_private {
                        &[][..]
                    } else {
                        &ok.peers[..]
                    };
                    for peer_info in discovered {
                        let peer_id = peer_info.peer_id;
                        if !self.swarm.is_connected(&peer_id) {
                            for addr in &peer_info.addrs {
                                if self.swarm.dial(addr.clone()).is_ok() {
                                    self.reconnection.register_peer(
                                        peer_id,
                                        vec![addr.clone()],
                                        false,
                                    );
                                    break;
                                }
                            }
                        }
                    }
                }
                libp2p::kad::QueryResult::Bootstrap(Ok(ok)) => {
                    tracing::debug!(
                        num_remaining = ok.num_remaining,
                        "kademlia bootstrap progress"
                    );
                }
                libp2p::kad::QueryResult::Bootstrap(Err(e)) => {
                    tracing::warn!(error = ?e, "kademlia bootstrap failed");
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Sends a network event to the node layer via the appropriate channel.
    ///
    /// Consensus messages AND block data go to the high-priority channel so they
    /// are never delayed by high-volume TX events in the data channel.
    /// BlockData is critical for follower import pipeline — deprioritizing it
    /// delays block import → delays voting → delays commit.
    fn emit_event(&mut self, event: NetworkEvent) {
        self.hand_up_event(event);
    }

    /// [`Self::emit_event`]; returns whether the event was kept. A fetched block
    /// that was not is told of as a failed fetch and may be asked for at once.
    fn hand_up_event(&mut self, event: NetworkEvent) -> bool {
        let fetched = match &event {
            NetworkEvent::Gov5BlockFetched {
                source,
                requested_hash,
                ..
            } => Some((*source, *requested_hash)),
            _ => None,
        };
        let became = self.try_emit(event, false);
        // A fetched block is asked for again, so it is not lost.
        if became == Backlogged::Lost && fetched.is_none() {
            let arrival = self.arrivals.arrival();
            match self.message_checks {
                Some(_) => arrival.not_checked(),
                // Nobody looked at who signed it.
                None => arrival.own_not_checked(),
            }
        }
        if became != Backlogged::Kept
            && let Some((source, block_hash)) = fetched
        {
            self.recent_gov5_block_fulfilled.remove(&block_hash);
            self.emit_event(NetworkEvent::Gov5BlockFetchFailed {
                source,
                block_hash,
                error: NO_LANE_ROOM.to_owned(),
                permanent: false,
                wrong_body: false,
            });
        }
        became == Backlogged::Kept
    }

    /// [`Self::emit_event`]; returns what became of the event. One that is
    /// `needed` is charged to no peer.
    fn try_emit(&mut self, mut event: NetworkEvent, needed: bool) -> Backlogged {
        // H2 participant block bodies are part of the execution-gated
        // consensus path. Routing gossip/fetch responses through the lower
        // data lane lets a continuously readable consensus lane starve them:
        // the node can authenticate and commit several hashes while reth
        // remains unable to execute any of their bodies. Preserve observer
        // isolation by promoting these events only in participant mode.
        let reliable_consensus = event_uses_consensus_lane(&event, self.h2_v4_participant);
        let reliable_data = event_uses_data_backlog(&event);
        let checks = self.message_checks.as_ref();
        let listed = |peer: &PeerId| checks.is_none_or(|checks| checks.is_member(peer));
        if reliable_consensus
            && self.profile1.is_some()
            && let Some(refused) = self.lane_blocks.refuse(&mut event, listed)
        {
            // Another peer's copy of a block that was dropped is no repeat.
            if let NetworkEvent::BlockAnnouncement { data, .. } = &event {
                self.recent_block_announcements
                    .forget(&keccak256(&data[..]));
            }
            return refused;
        }
        let tx = if reliable_consensus {
            &self.consensus_event_tx
        } else {
            &self.event_tx
        };
        match tx.try_send(event) {
            Ok(()) => Backlogged::Kept,
            Err(mpsc::error::TrySendError::Full(event)) => {
                let announced = match &event {
                    NetworkEvent::BlockAnnouncement { data, .. } => Some(keccak256(&data[..])),
                    _ => None,
                };
                let became = if reliable_consensus {
                    push_event_backlog(
                        &mut self.pending_reliable_events,
                        MAX_PENDING_RELIABLE_EVENTS,
                        event,
                        needed,
                        "consensus",
                    )
                } else if reliable_data {
                    push_event_backlog(
                        &mut self.pending_data_events,
                        MAX_PENDING_DATA_EVENTS,
                        event,
                        needed,
                        "data",
                    )
                } else {
                    metrics::counter!("n42_network_event_drops_total").increment(1);
                    tracing::warn!("event channel full, dropping event");
                    match event_carries_certificates(&event) {
                        true => Backlogged::Lost,
                        false => Backlogged::Dropped,
                    }
                };
                // Another peer's copy of a block that was dropped is no repeat.
                if became != Backlogged::Kept
                    && let Some(id) = announced
                {
                    self.recent_block_announcements.forget(&id);
                }
                became
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::warn!("event channel closed, consumer gone");
                Backlogged::Lost
            }
        }
    }

    /// Publish raw data to a gossipsub topic.
    fn gossipsub_publish(&mut self, topic: gossipsub::IdentTopic, data: Vec<u8>, label: &str) {
        // Profile 1 (AM34 item 4): nothing leaves on a topic outside G2.
        if let Some(profile1) = &self.profile1
            && !profile1.g2.contains(&topic.hash())
        {
            metrics::counter!("n42_profile1_non_g2_publish_dropped_total").increment(1);
            tracing::debug!(topic = %topic.hash(), "profile 1: not publishing {label} outside the G2 topics");
            return;
        }
        match self.swarm.behaviour_mut().gossipsub.publish(topic, data) {
            Ok(_) => {}
            Err(gossipsub::PublishError::NoPeersSubscribedToTopic) => {
                tracing::debug!("failed to publish {label}: no peers subscribed to topic");
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to publish {label}");
            }
        }
    }

    /// The validation reports of this service's gossip (AM36; profile 1
    /// only, zero elsewhere).
    pub fn gossip_validation_stats(&self) -> Arc<GossipValidationStats> {
        Arc::clone(&self.gossip_validation)
    }

    /// The decoded size cap of a gov5 block on gossip: the chain's
    /// `maxBlockBytes` on profile 1 (B15, V9), gov5's 1 MiB default otherwise.
    fn gov5_block_fits_gossip(&self, decoded_bytes: usize) -> bool {
        match &self.profile1 {
            Some(profile1) => {
                crate::gossipsub::profile1::gov5_block_fits(profile1.max_block_bytes, decoded_bytes)
            }
            None => gov5_block_fits_gossip(decoded_bytes),
        }
    }

    /// The snappy-encoded size cap of a gov5 block message on gossip.
    fn gov5_block_gossip_wire_cap(&self) -> usize {
        match &self.profile1 {
            Some(profile1) => {
                crate::gossipsub::profile1::max_gossip_wire_size(profile1.max_block_bytes)
            }
            None => crate::transport::MAX_GOSSIP_MESSAGE_SIZE,
        }
    }

    /// Encode a consensus message and publish it to the consensus topic.
    fn publish_consensus(&mut self, msg: &ConsensusMessage, label: &str) {
        match encode_consensus_message(msg) {
            Ok(data) => self.gossipsub_publish(consensus_topic(), data, label),
            Err(e) => tracing::error!(error = %e, "failed to encode {label}"),
        }
    }

    fn handle_command(&mut self, command: NetworkCommand) {
        match command {
            NetworkCommand::BroadcastConsensus(msg) => {
                metrics::counter!("n42_broadcast_messages_sent").increment(1);
                self.publish_consensus(&msg, "consensus message");
            }
            NetworkCommand::BroadcastH2V4(envelope) => {
                if !self.h2_v4_participant {
                    tracing::warn!(target: "n42::interop::h2v4", "refusing H2-v4 publish outside participant mode");
                    return;
                }
                // Publish on the chain's own topic and also fan out the
                // canonical payload over Gov5's reliable Rotor/direct stream.
                // Direct delivery is required for leader/vote latency even
                // while the GossipSub mesh is still converging.
                let use_time = (
                    crate::gossipsub::profile1::h2_message_view(&envelope.message),
                    unsent::Until::of(&envelope.message),
                );
                match encode_gov5_gossip_message(&envelope.message) {
                    Ok(data) => {
                        metrics::counter!(
                            "n42_gov5_h2_messages_sent_total",
                            "kind" => envelope.message.kind().as_str()
                        )
                        .increment(1);
                        let sent = self.send_h2_direct(&data);
                        self.publish_h2(
                            use_time,
                            gov5_h2_topic(envelope.identity.genesis_hash),
                            data.clone(),
                            Some(data),
                        );
                        metrics::counter!(
                            "n42_gov5_h2_direct_sent_total",
                            "kind" => envelope.message.kind().as_str()
                        )
                        .increment(sent as u64);
                    }
                    Err(error) => {
                        tracing::warn!(
                            target: "n42::interop::h2v4",
                            %error,
                            "failed to encode canonical Gov5 H2-v4 message"
                        )
                    }
                }
                // Every participant reads the chain's own topic above. Only a
                // follower of the Decides still listens on this one.
                if envelope.message.kind() != crate::h2_wire::H2MessageKind::Decide {
                    return;
                }
                match encode_h2_v4_gossip(&envelope) {
                    Ok(data) => {
                        metrics::counter!("n42_h2_v4_messages_sent_total", "kind" => envelope.message.kind().as_str()).increment(1);
                        self.publish_h2(use_time, h2_v4_topic(), data, None);
                    }
                    Err(error) => {
                        tracing::warn!(target: "n42::interop::h2v4", %error, "failed to encode H2-v4 message")
                    }
                }
            }
            NetworkCommand::BroadcastGov5Block(rlp) => {
                let Some(identity) = self.h2_v4_identity.filter(|_| self.h2_v4_participant) else {
                    tracing::warn!(target: "n42::interop::h2v4", "refusing gov5 block publish outside participant mode");
                    return;
                };

                if let Err(error) = cache_own_gov5_served_block(
                    &mut self.gov5_served_blocks,
                    &mut self.gov5_served_block_order,
                    &rlp,
                ) {
                    tracing::warn!(
                        target: "n42::interop::h2v4",
                        %error,
                        "refusing to retain malformed local Gov5 block"
                    );
                    return;
                }

                // Gov5's canonical leader delivery is a one-way direct stream.
                // Fan out the raw RLP to every connected validator before the
                // gossip fallback; a lone block publisher cannot rely on a
                // GossipSub mesh being formed for the block topic.
                let direct_peers = self.h2_v4_direct_peers(&self.gov5_block_push_peers);
                for peer in &direct_peers {
                    self.swarm.behaviour_mut().gov5_block_push.send_request(
                        peer,
                        Gov5BlockPushRequest {
                            rlp: rlp.clone(),
                            fork_digest: identity.genesis_hash.as_slice()[..4]
                                .try_into()
                                .expect("four-byte genesis prefix"),
                        },
                    );
                }
                metrics::counter!("n42_gov5_block_push_sent_total")
                    .increment(direct_peers.len() as u64);
                tracing::info!(
                    target: "n42::interop::h2v4",
                    peers = direct_peers.len(),
                    bytes = rlp.len(),
                    "direct-pushed gov5 leader block"
                );

                // Large blocks were already retained and queued for direct
                // delivery above. Our gossip receiver rejects their decoded
                // size, so avoid compressing and publishing a useless duplicate.
                if !self.gov5_block_fits_gossip(rlp.len()) {
                    metrics::counter!("n42_gov5_block_gossip_skipped_total", "reason" => "oversized")
                        .increment(1);
                    tracing::debug!(target: "n42::interop::h2v4", bytes = rlp.len(),
                        "gov5 block exceeds gossip receive cap; using direct delivery");
                    return;
                }

                match crate::snappy_pool::raw_compress(&rlp) {
                    Ok(data) => {
                        metrics::counter!("n42_h2_v4_blocks_sent_total").increment(1);
                        self.gossipsub_publish(
                            gov5_block_topic(identity.genesis_hash),
                            data,
                            "gov5 block",
                        );
                    }
                    Err(error) => {
                        tracing::warn!(target: "n42::interop::h2v4", %error, "failed to compress gov5 block")
                    }
                }
            }
            NetworkCommand::SendDirect { peer, message } => {
                metrics::counter!("n42_direct_messages_sent").increment(1);
                // Use request-response for true point-to-point delivery instead of gossipsub.
                match encode_consensus_message(&message) {
                    Ok(bytes) => {
                        let req = ConsensusDirectRequest {
                            message_bytes: bytes,
                        };
                        self.swarm
                            .behaviour_mut()
                            .consensus_direct
                            .send_request(&peer, req);
                        tracing::debug!(%peer, "sending direct message via request-response");
                    }
                    Err(e) => {
                        tracing::warn!(%peer, error = %e, "failed to encode direct message, falling back to broadcast");
                        self.publish_consensus(&message, "direct fallback");
                    }
                }
            }
            NetworkCommand::RequestGov5BlockByHash { peer, block_hash } => {
                if self.hold_fetch(peer, block_hash) {
                    return;
                }
                let now = Instant::now();
                if gov5_block_fulfilled_recently(
                    &mut self.recent_gov5_block_fulfilled,
                    block_hash,
                    now,
                ) {
                    metrics::counter!(
                        "n42_gov5_block_fetch_suppressed_total",
                        "reason" => "already_fulfilled"
                    )
                    .increment(1);
                    return;
                }
                // Hash de-duplication must not outlive the transport request
                // that created it. In live catch-up a request could lose
                // every terminal swarm event, leaving the orchestrator's
                // orchestrator retry suppressed even though all
                // Gov5 peers already served the body. Give up every request
                // the transport must have ended before the checks below.
                let requests_before = self.pending_gov5_block_requests.len();
                self.pending_gov5_block_requests.retain(|_, (_, _, sent)| {
                    now.saturating_duration_since(*sent) < GOV5_BLOCK_REQUEST_LOST_AFTER
                });
                let lost = requests_before - self.pending_gov5_block_requests.len();
                if lost > 0 {
                    metrics::counter!("n42_gov5_block_fetch_lost_total").increment(lost as u64);
                    tracing::warn!(
                        lost,
                        "gave up Gov5 block fetches after the transport deadline"
                    );
                }
                let requests = self.pending_gov5_block_requests.values();
                let open: Vec<_> = requests
                    .filter(|(hash, ..)| *hash == block_hash)
                    .map(|(_, peer, _)| *peer)
                    .collect();
                let others = self.swarm.connected_peers().any(|p| !open.contains(p));
                let previous = self.recent_gov5_block_requests.get(&block_hash).copied();
                let newest = previous.map(|(attempted, _)| now.duration_since(attempted));
                if self.pending_gov5_block_requests.len() >= MAX_PENDING_GOV5_BLOCK_REQUESTS
                    || self.is_decoding(&block_hash)
                    || !one_more_gov5_block_fetch(open.len(), newest)
                    || open.contains(&peer) && !(others && self.h2_v4_participant)
                {
                    metrics::counter!(
                        "n42_gov5_block_fetch_suppressed_total",
                        "reason" => "pending"
                    )
                    .increment(1);
                    return;
                }
                if open.contains(&peer) {
                    // The engine asks the next one at once.
                    self.emit_event(NetworkEvent::Gov5BlockFetchFailed {
                        source: peer,
                        block_hash,
                        error: "its request is still open".to_owned(),
                        permanent: false,
                        wrong_body: false,
                    });
                    return;
                }

                if self.recent_gov5_block_requests.len() >= MAX_RECENT_GOV5_BLOCK_REQUESTS {
                    self.recent_gov5_block_requests.retain(|_, (attempted, _)| {
                        now.duration_since(*attempted) < Duration::from_secs(60)
                    });
                }
                if previous.is_some_and(|(attempted, _)| {
                    now.duration_since(attempted) < GOV5_BLOCK_REQUEST_COOLDOWN
                }) {
                    metrics::counter!(
                        "n42_gov5_block_fetch_suppressed_total",
                        "reason" => "cooldown"
                    )
                    .increment(1);
                    return;
                }

                let last_peer = previous.map(|(_, last_peer)| last_peer);
                // Gov5 registers the compatible stream handler after its
                // identify service starts, so older peers do not always
                // advertise the protocol in their first identify snapshot.
                // A trusted, connected preferred peer is still safe to try:
                // multistream-select will reject it cleanly if unsupported.
                // Falling back across all connected peers also avoids a
                // Rust↔Rust missing-parent loop when only Rust peers happened
                // to advertise the capability.
                // A peer whose request for this hash is open is not asked again.
                let connected: Vec<_> = self
                    .swarm
                    .connected_peers()
                    .copied()
                    .filter(|connected| !open.contains(connected))
                    .collect();
                let advertised_connected: Vec<_> = self
                    .gov5_block_by_hash_peers
                    .iter()
                    .copied()
                    .filter(|candidate| connected.contains(candidate))
                    .collect();
                let mut selected_peers =
                    gov5_block_fetch_fanout(peer, last_peer, &advertised_connected, &connected);
                let available =
                    MAX_PENDING_GOV5_BLOCK_REQUESTS - self.pending_gov5_block_requests.len();
                selected_peers.truncate(available);
                if selected_peers.is_empty() {
                    metrics::counter!(
                        "n42_gov5_block_fetch_suppressed_total",
                        "reason" => "unsupported_peer"
                    )
                    .increment(1);
                    tracing::debug!(
                        %peer,
                        %block_hash,
                        "no connected peer advertises gov5 block-by-hash"
                    );
                    return;
                }
                for selected_peer in &selected_peers {
                    let request_id = self
                        .swarm
                        .behaviour_mut()
                        .gov5_block_by_hash
                        .send_request(selected_peer, Gov5BlockByHashRequest { block_hash });
                    self.pending_gov5_block_requests
                        .insert(request_id, (block_hash, *selected_peer, now));
                }
                self.recent_gov5_block_requests
                    .insert(block_hash, (now, selected_peers[0]));
                metrics::counter!("n42_gov5_block_fetch_fanout_total")
                    .increment(selected_peers.len() as u64);
            }
            NetworkCommand::RequestGov5Range { peer, start, count }
                if self.gov5_status.is_some() && self.peer_speaks_range_v2(&peer) =>
            {
                let request = RangeV2Request {
                    start,
                    count,
                    max_bytes: 0,
                    flags: 0,
                };
                if request.validate().is_err() {
                    self.emit_event(NetworkEvent::Gov5RangeResponse {
                        source: peer,
                        start,
                        count,
                        outcome: Gov5RangeOutcome::Failed {
                            error: "range request not sendable".to_owned(),
                            unsupported: false,
                        },
                    });
                    return;
                }
                let request_id = self
                    .swarm
                    .behaviour_mut()
                    .gov5_bodies_by_range_v2
                    .send_request(&peer, request);
                self.pending_gov5_range_v2_requests
                    .insert(request_id, (peer, request));
                metrics::counter!("n42_gov5_range_v2_client_requests_total").increment(1);
                tracing::info!(
                    target: "n42::interop::range",
                    %peer,
                    protocol = "/2",
                    start,
                    count,
                    "range request sent"
                );
            }
            NetworkCommand::RequestGov5Range { peer, start, count } => {
                self.send_gov5_range_v1(peer, start, count);
            }
            NetworkCommand::RequestGov5CommitQc { peer, number, hash } => {
                let request = CommitQcRequest { number, hash };
                if self.gov5_status.is_none() {
                    self.emit_event(NetworkEvent::Gov5CommitQcResponse {
                        source: peer,
                        request,
                        outcome: Gov5CommitQcOutcome::Failed {
                            error: "commit_qc needs Gov5 interop".to_owned(),
                            unsupported: true,
                        },
                    });
                    return;
                }
                if !self.gov5_commit_qc_peers.contains(&peer) {
                    self.emit_event(NetworkEvent::Gov5CommitQcResponse {
                        source: peer,
                        request,
                        outcome: Gov5CommitQcOutcome::Failed {
                            error: "peer does not list commit_qc/1".to_owned(),
                            unsupported: true,
                        },
                    });
                    return;
                }
                tracing::info!(
                    target: "n42::interop::range",
                    %peer,
                    number,
                    %hash,
                    "commit_qc request sent"
                );
                let request_id = self
                    .swarm
                    .behaviour_mut()
                    .gov5_commit_qc
                    .send_request(&peer, request);
                self.pending_gov5_commit_qc_requests
                    .insert(request_id, (peer, request));
            }
            NetworkCommand::SendConsensusMsg { envelope } => {
                self.send_consensus_msg(envelope, None);
            }
            NetworkCommand::RequestViewReport { peer, nonce } => {
                let request_id = self
                    .swarm
                    .behaviour_mut()
                    .view_report
                    .send_request(&peer, ViewReportRequest(nonce));
                self.pending_view_report_requests
                    .insert(request_id, (peer, nonce));
            }
            NetworkCommand::RespondViewReport { request_id, body } => {
                let Some(channel) = self.view_report_queue.take(request_id) else {
                    return;
                };
                // No body: dropping the channel closes the stream unanswered.
                if let Some(body) = body {
                    let _ = self
                        .swarm
                        .behaviour_mut()
                        .view_report
                        .send_response(channel, ViewReportResponse(body));
                    metrics::counter!("n42_view_report_served_total").increment(1);
                }
            }
            NetworkCommand::PenalizeViewReportPeer { peer, reason } => {
                let count = self.view_report_penalties.entry(peer).or_default();
                *count += 1;
                // The weight of one gossip Reject: counted and logged as the
                // AM36 verdicts are, per peer.
                metrics::counter!(
                    "n42_profile1_gossip_validation_total",
                    "verdict" => "reject",
                    "topic" => crate::view_report::VIEW_REPORT_PROTOCOL
                )
                .increment(1);
                tracing::info!(target: "n42::net", %peer, reason, penalties = *count, "V14-1 view report reply refused, peer penalized");
            }
            NetworkCommand::RequestViewCert { peer, view } => {
                let request_id = self
                    .swarm
                    .behaviour_mut()
                    .view_cert
                    .send_request(&peer, ViewCertRequest(view));
                self.pending_view_cert_requests
                    .insert(request_id, (peer, view));
            }
            NetworkCommand::RespondViewCert {
                request_id,
                response,
            } => {
                let Some(channel) = self.view_cert_gate.take(request_id) else {
                    return;
                };
                let _ = self
                    .swarm
                    .behaviour_mut()
                    .view_cert
                    .send_response(channel, response);
                metrics::counter!("n42_view_cert_served_total").increment(1);
            }
            NetworkCommand::PenalizeViewCertPeer { peer, reason } => {
                let count = self.view_cert_penalties.entry(peer).or_default();
                *count += 1;
                // The weight of one gossip Reject, as for view reports.
                metrics::counter!(
                    "n42_profile1_gossip_validation_total",
                    "verdict" => "reject",
                    "topic" => crate::view_cert::VIEW_CERT_PROTOCOL
                )
                .increment(1);
                tracing::info!(target: "n42::net", %peer, reason, penalties = *count, "view cert reply refused, peer penalized");
            }
            NetworkCommand::NoteCommittedBlock { hash } => {
                if let Some(reader) = &self.gov5_canonical_blocks {
                    reader.note_committed(hash);
                }
            }
            NetworkCommand::NoteCommittedQc { wire } => {
                if wire.len() > crate::sync_v11::MAX_QC_WIRE_BYTES {
                    return;
                }
                let Ok(qc) = crate::h2_wire::decode_h2_qc(&wire) else {
                    return;
                };
                if let Some(reader) = &self.gov5_canonical_blocks {
                    reader.note_committed(qc.block_hash);
                }
                self.note_committed_view(qc.view);
                self.gov5_committed_qc = Some(wire);
            }
            NetworkCommand::RearmGov5BlockFetch { block_hash } => {
                self.recent_gov5_block_fulfilled.remove(&block_hash);
            }
            NetworkCommand::CancelGov5BlockFetch { block_hash } => {
                self.forget_held_fetch(&block_hash);
                let requests_before = self.pending_gov5_block_requests.len();
                self.pending_gov5_block_requests
                    .retain(|_, (pending_hash, ..)| *pending_hash != block_hash);
                let reaped = requests_before - self.pending_gov5_block_requests.len();
                let recent = self.recent_gov5_block_requests.remove(&block_hash);
                remember_gov5_block_fulfilled(
                    &mut self.recent_gov5_block_fulfilled,
                    block_hash,
                    Instant::now(),
                );
                if reaped > 0 || recent.is_some() {
                    metrics::counter!("n42_gov5_block_fetch_cross_path_retired_total").increment(1);
                    tracing::debug!(
                        %block_hash,
                        reaped,
                        "retired Gov5 block fetch satisfied by another delivery path"
                    );
                }
            }
            NetworkCommand::AnnounceBlock(data) => {
                self.gossipsub_publish(block_announce_topic(), data, "block announcement");
            }
            NetworkCommand::PublishGov5Transactions(txs) => {
                let Some(topic) = self.gov5_tx_topic.clone() else {
                    tracing::debug!(target: "n42::interop::tx", "refusing gov5 transaction publish outside participant mode");
                    return;
                };
                let raws: Vec<alloy_primitives::Bytes> = txs
                    .iter()
                    .filter_map(|rlp| crate::gov5_tx_gossip::network_rlp_to_eip2718(rlp))
                    .collect();
                metrics::counter!("n42_gov5_tx_gossip_published_total")
                    .increment(raws.len() as u64);
                for message in crate::gov5_tx_gossip::encode_gossip_messages(&raws) {
                    self.gossipsub_publish(topic.clone(), message, "gov5 transaction batch");
                }
                tracing::debug!(target: "n42::interop::tx", count = raws.len(), "published transactions on the gov5 topic");
            }
            NetworkCommand::BroadcastBlobSidecar(data) => {
                self.gossipsub_publish(blob_sidecar_topic(), data, "blob sidecar");
            }
            NetworkCommand::SendBlockDirect { peer, data } => {
                self.enqueue_or_dispatch_block_direct(peer, data);
            }
            NetworkCommand::ForwardTxBatch { peer, txs } => {
                let count = txs.len();
                metrics::counter!("n42_tx_forward_batches_sent").increment(1);
                metrics::counter!("n42_tx_forward_txs_sent").increment(count as u64);
                let req = TxForwardRequest { txs };
                self.swarm
                    .behaviour_mut()
                    .tx_forward
                    .send_request(&peer, req);
            }
            NetworkCommand::Dial(addr) => {
                if let Err(e) = self.swarm.dial(addr.clone()) {
                    tracing::warn!(%addr, error = %e, "failed to dial peer");
                }
            }
            NetworkCommand::RequestSync { peer, request } => {
                if !self.state_sync_peers.contains(&peer) {
                    metrics::counter!(
                        "n42_state_sync_requests_suppressed_total",
                        "reason" => "unsupported_peer"
                    )
                    .increment(1);
                    tracing::debug!(
                        %peer,
                        from_view = request.from_view,
                        to_view = request.to_view,
                        "not sending N42 state-sync request to peer without advertised support"
                    );
                    self.emit_event(NetworkEvent::SyncRequestFailed {
                        peer,
                        error: "peer does not advertise N42 state-sync".to_string(),
                        unsupported_protocol: true,
                    });
                    return;
                }
                tracing::debug!(
                    %peer,
                    from_view = request.from_view,
                    to_view = request.to_view,
                    "sending sync request"
                );
                self.swarm
                    .behaviour_mut()
                    .state_sync
                    .send_request(&peer, request);
            }
            NetworkCommand::SendSyncResponse {
                request_id,
                response,
            } => {
                if let Some(channel) = self.pending_sync_channels.remove(&request_id) {
                    let block_count = response.blocks.len();
                    if self
                        .swarm
                        .behaviour_mut()
                        .state_sync
                        .send_response(channel, response)
                        .is_err()
                    {
                        tracing::warn!(request_id, "failed to send sync response (channel closed)");
                    } else {
                        tracing::debug!(request_id, blocks = block_count, "sync response sent");
                    }
                } else {
                    tracing::warn!(request_id, "no pending channel for sync response");
                }
            }
            NetworkCommand::RegisterPeer {
                peer_id,
                addrs,
                trusted,
            } => {
                tracing::debug!(%peer_id, trusted, addrs = addrs.len(), "registering peer");
                if self.identify_private {
                    // The static addresses become the only ones the behaviours
                    // offer when a request-response send dials by peer id.
                    for addr in &addrs {
                        self.swarm.add_peer_address(peer_id, addr.clone());
                    }
                }
                self.reconnection.register_peer(peer_id, addrs, trusted);
            }
            NetworkCommand::AuthenticateValidatorPeer {
                peer_id,
                validator_index,
            } => {
                self.authenticate_validator_peer(peer_id, validator_index);
            }
            NetworkCommand::ReplaceExpectedValidatorPeers { peers } => {
                self.replace_expected_validator_peers(peers);
            }
            NetworkCommand::AddKademliaPeer { peer_id, addrs } => {
                if !self.identify_private
                    && let Some(kad) = self.swarm.behaviour_mut().kademlia.as_mut()
                {
                    for addr in &addrs {
                        kad.add_address(&peer_id, addr.clone());
                    }
                    tracing::debug!(%peer_id, addrs = addrs.len(), "added peer to kademlia");
                }
            }
            NetworkCommand::SetValidatorContext {
                my_index,
                validator_count,
            } => {
                self.my_validator_index = Some(my_index);
                self.validator_count = validator_count;
            }
            NetworkCommand::MarkArrivals { ticket } => self.arrivals.mark(ticket),
        }
    }
}

/// One info line per range reply, so a live run shows what each peer served.
fn log_range_outcome(
    peer: &PeerId,
    protocol: &'static str,
    start: u64,
    count: u64,
    end: Option<crate::sync_v11::RangeEnd>,
    outcome: &Gov5RangeOutcome,
) {
    let (end_next, end_reason) = end.map_or((None, None), |end| (Some(end.next), Some(end.reason)));
    match outcome {
        Gov5RangeOutcome::Blocks(blocks) => tracing::info!(
            target: "n42::interop::range",
            %peer, protocol, start, count, blocks = blocks.len(), ?end_next, ?end_reason,
            "range reply"
        ),
        Gov5RangeOutcome::Unavailable {
            canonical_end,
            retry_after,
        } => tracing::info!(
            target: "n42::interop::range",
            %peer, protocol, start, count, blocks = 0, ?end_reason, canonical_end, ?retry_after,
            "range reply: nothing served"
        ),
        Gov5RangeOutcome::Refused { code, message } => tracing::info!(
            target: "n42::interop::range",
            %peer, protocol, start, count, code, %message,
            "range reply: refused"
        ),
        Gov5RangeOutcome::Failed { error, .. } => tracing::info!(
            target: "n42::interop::range",
            %peer, protocol, start, count, %error, ?end_reason,
            "range reply: failed"
        ),
        Gov5RangeOutcome::Faulty { reason } => tracing::warn!(
            target: "n42::interop::range",
            %peer, protocol, start, count, reason, ?end_next, ?end_reason,
            "range reply: inconsistent"
        ),
    }
}

#[cfg(test)]
mod own_key_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::deterministic_validator_peer_id;

    #[test]
    fn h2_v4_direct_fanout_without_bindings_reaches_every_capable_peer() {
        let routed_peer = PeerId::random();
        let mine = PeerId::random();
        let routed = HashMap::from([(0, routed_peer), (1, mine)]);
        let capable: HashSet<PeerId> = (0..3).map(|_| PeerId::random()).collect();

        // With bindings: the routed validators other than this node.
        assert_eq!(
            h2_v4_direct_fanout_peers(false, &routed, Some(1), &capable),
            vec![routed_peer]
        );
        // Profile 1 without bindings: every peer that advertised the protocol.
        let mut expected: Vec<PeerId> = capable.iter().copied().collect();
        expected.sort_unstable();
        assert_eq!(
            h2_v4_direct_fanout_peers(true, &HashMap::new(), Some(1), &capable),
            expected
        );
        assert!(h2_v4_direct_fanout_peers(true, &routed, Some(1), &HashSet::new()).is_empty());
    }

    fn h2_v4_fixture_envelope() -> (H2V4ChainIdentity, H2V4Envelope) {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/h2_v4_envelope_v1.json")).unwrap();
        let identity = H2V4ChainIdentity {
            chain_id: 94,
            genesis_hash: B256::repeat_byte(0x11),
        };
        let wire = hex::decode(fixture["envelope_hex"].as_str().unwrap()).unwrap();
        let envelope = crate::h2_v4::decode_envelope(&wire, identity).unwrap();
        (identity, envelope)
    }

    fn h2_participant_service(
        identity: H2V4ChainIdentity,
        index: u32,
        expected: HashMap<u32, PeerId>,
    ) -> (
        NetworkService,
        NetworkHandle,
        mpsc::Receiver<NetworkEvent>,
        mpsc::Receiver<NetworkEvent>,
    ) {
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            crate::transport::TransportConfig::for_network_size(4),
            index,
            identity.genesis_hash,
        )
        .unwrap();
        NetworkService::new_gov5_h2_participant(
            swarm,
            expected,
            false,
            identity.chain_id,
            identity.genesis_hash,
        )
        .unwrap()
    }

    fn profile1_transport() -> crate::transport::TransportConfig {
        let mut config = crate::transport::TransportConfig::for_network_size(4);
        config.profile1_max_block_bytes = Some(64 << 20);
        config
    }

    fn subscribed(service: &NetworkService) -> HashSet<gossipsub::TopicHash> {
        service
            .swarm
            .behaviour()
            .gossipsub
            .topics()
            .cloned()
            .collect()
    }

    /// AM34 items 4-5: a profile-1 participant joins the G2 topics only
    /// (gov5 block, hotstuff_consensus, H2-v4, transaction_v2), none of the
    /// native `/n42/*/1` topics and no cohort topic.
    #[test]
    fn profile1_participant_joins_only_g2_topics() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let (identity, _) = h2_v4_fixture_envelope();
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            profile1_transport(),
            0,
            identity.genesis_hash,
        )
        .unwrap();
        let (service, ..) = NetworkService::new_profile1_participant(
            swarm,
            HashMap::new(),
            false,
            identity.chain_id,
            identity.genesis_hash,
            64 << 20,
        )
        .unwrap();
        let expected: HashSet<_> =
            crate::gossipsub::profile1::g2_topics(identity.genesis_hash, true)
                .iter()
                .map(|topic| topic.hash())
                .collect();
        assert_eq!(subscribed(&service), expected);
        assert!(expected.contains(&gov5_tx_topic(identity.genesis_hash).hash()));
        for native in [
            consensus_topic(),
            block_announce_topic(),
            verification_receipts_topic(),
            crate::gossipsub::topics::mempool_topic(),
            blob_sidecar_topic(),
        ] {
            assert!(!subscribed(&service).contains(&native.hash()), "{native}");
        }
        // The profile-1 router: V9's values and the 64 MiB block cap.
        assert!(service.gov5_block_fits_gossip(64 << 20));
        assert!(!service.gov5_block_fits_gossip((64 << 20) + 1));
        assert_eq!(service.gov5_block_gossip_wire_cap(), 78_293_706);
    }

    /// The observer variant joins G2 without transaction_v2.
    #[test]
    fn profile1_observer_joins_only_g2_topics() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let (identity, _) = h2_v4_fixture_envelope();
        let swarm = crate::transport::build_interop_observer_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            profile1_transport(),
            identity.genesis_hash,
        )
        .unwrap();
        let (service, ..) = NetworkService::new_profile1_observer(
            swarm,
            identity.chain_id,
            identity.genesis_hash,
            64 << 20,
        )
        .unwrap();
        let expected: HashSet<_> =
            crate::gossipsub::profile1::g2_topics(identity.genesis_hash, false)
                .iter()
                .map(|topic| topic.hash())
                .collect();
        assert_eq!(subscribed(&service), expected);
    }

    /// AM34 item 4: nothing is published outside G2 on profile 1 (a native
    /// block announcement or consensus message is dropped before the
    /// router), while the non-profile service keeps its native topics.
    #[test]
    fn profile1_drops_publishes_outside_g2() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let (identity, _) = h2_v4_fixture_envelope();
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            profile1_transport(),
            0,
            identity.genesis_hash,
        )
        .unwrap();
        let (mut service, ..) = NetworkService::new_profile1_participant(
            swarm,
            HashMap::new(),
            false,
            identity.chain_id,
            identity.genesis_hash,
            64 << 20,
        )
        .unwrap();
        let g2 = service.profile1.as_ref().unwrap().g2.clone();
        assert!(!g2.contains(&block_announce_topic().hash()));
        assert!(!g2.contains(&consensus_topic().hash()));
        // Dropped silently: no panic, and the router never learns the topic
        // (a fanout entry would appear for a real publish).
        service.gossipsub_publish(block_announce_topic(), vec![1, 2, 3], "test");
        service.gossipsub_publish(consensus_topic(), vec![1, 2, 3], "test");
        assert!(!subscribed(&service).contains(&block_announce_topic().hash()));

        // Without profile 1 the gov5 H2 participant keeps the native topics.
        let (plain, ..) = h2_participant_service(identity, 0, HashMap::new());
        assert!(plain.profile1.is_none());
        assert!(subscribed(&plain).contains(&consensus_topic().hash()));
        assert!(!plain.gov5_block_fits_gossip((1 << 20) + 1));
    }

    struct AnySeal;
    impl crate::message_checks::BlockSealVerifier for AnySeal {
        fn names_leader(
            &self,
            _: &n42_chainspec::profile1::Profile1Header,
        ) -> crate::message_checks::Checked {
            crate::message_checks::Checked::Good
        }
        fn block_seal(
            &self,
            _: &n42_chainspec::profile1::Profile1Header,
        ) -> crate::message_checks::Checked {
            crate::message_checks::Checked::Good
        }
    }

    /// AM36 on a live three-node line, publisher -> profile-1 service ->
    /// observer (the publisher and observer are not connected): on every G2
    /// topic a valid message is forwarded and a malformed one is reported
    /// Reject and not forwarded; an out-of-range view (2^64-1) or an
    /// undecodable transaction entry is Reject; an H2 message below the
    /// committed view is Ignore. Every message received gets a report.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile1_validates_before_forwarding() {
        use crate::h2_wire::{H2Decide, H2QuorumCertificate};
        use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
        use alloy_eips::eip2718::Encodable2718;
        use futures::StreamExt;
        use libp2p::swarm::SwarmEvent;

        let (identity, _) = h2_v4_fixture_envelope();
        let genesis = identity.genesis_hash;
        let snappy = |raw: &[u8]| crate::snappy_pool::raw_compress(raw).unwrap();
        let qc = |view| H2QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(0x44),
            aggregate_signature: vec![0xaa; 96],
            signers_bitmap: vec![4, 0, 0x0f],
        };
        let decide = |view| {
            H2Message::Decide(H2Decide {
                view,
                block_hash: B256::repeat_byte(0x44),
                commit_qc: qc(view),
            })
        };
        let h2 = |view| encode_gov5_gossip_message(&decide(view)).unwrap();
        let h2_v4 = |view| {
            crate::h2_v4::encode_gossip(&H2V4Envelope {
                identity,
                changes_hash: B256::ZERO,
                message: decide(view),
            })
            .unwrap()
        };
        let tx = {
            let tx = TxEip1559 {
                chain_id: 94,
                gas_limit: 21_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1,
                to: alloy_primitives::TxKind::Call(alloy_primitives::Address::repeat_byte(0x33)),
                ..Default::default()
            };
            let sig = alloy_primitives::Signature::new(
                alloy_primitives::U256::from(1u64),
                alloy_primitives::U256::from(2u64),
                false,
            );
            alloy_primitives::Bytes::from(TxEnvelope::Eip1559(tx.into_signed(sig)).encoded_2718())
        };
        let txs = |entries: &[alloy_primitives::Bytes]| {
            snappy(&crate::gov5_tx_gossip::encode_tx_batch(entries).unwrap())
        };
        let block = {
            let v1: serde_json::Value = serde_json::from_slice(
                &std::fs::read(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json"),
                )
                .unwrap(),
            )
            .unwrap();
            let raw = hex::decode(
                v1["headers"][0]["rlp"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches("0x"),
            )
            .unwrap();
            let mut header = n42_chainspec::profile1::Profile1Header::decode(&raw).unwrap();
            header.header.transactions_root = alloy_consensus::EMPTY_ROOT_HASH;
            header.header.withdrawals_root = Some(n42_consensus::gov5_native_rewards_root(&[]));
            // In the window of the committed view 50.
            header.header.extra_data = n42_chainspec::profile1::profile1_extra(50, &[]);
            snappy(&crate::gov5_block::encode_profile1_block_rlp(
                &header,
                &[],
                &[],
            ))
        };
        let garbage = |tag: u8| snappy(&[tag; 40]);
        // AM36 item 5: a Decide whose commit QC is for another view, and a
        // proposal whose justify QC is not for an earlier view.
        let bad_decide = |view| {
            H2Message::Decide(H2Decide {
                view,
                block_hash: B256::repeat_byte(0x44),
                commit_qc: qc(view - 1),
            })
        };
        let bad_proposal = H2Message::Proposal(crate::h2_wire::H2Proposal {
            view: 200,
            block_hash: B256::repeat_byte(0x45),
            justify_qc: qc(200),
            proposer: 0,
            signature: n42_primitives::BlsSecretKey::random()
                .unwrap()
                .sign(b"am36"),
            prepare_qc: None,
            tx_root_hash: B256::ZERO,
        });
        // AM36 item 8: decodes, but a type outside profile 1 (a blob
        // transaction; an unknown type byte).
        let blob_tx = {
            let tx = alloy_consensus::TxEip4844 {
                chain_id: 94,
                gas_limit: 21_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1,
                max_fee_per_blob_gas: 1,
                blob_versioned_hashes: vec![B256::repeat_byte(1)],
                ..Default::default()
            };
            let sig = alloy_primitives::Signature::new(
                alloy_primitives::U256::from(1u64),
                alloy_primitives::U256::from(2u64),
                false,
            );
            alloy_primitives::Bytes::from(TxEnvelope::from(tx.into_signed(sig)).encoded_2718())
        };
        let unknown_type_tx = alloy_primitives::Bytes::from_static(&[0x05, 0xc0]);

        let block_topic = gov5_block_topic(genesis);
        let h2_topic = gov5_h2_topic(genesis);
        let h2_v4 = (h2_v4_topic(), h2_v4);
        let tx_topic = gov5_tx_topic(genesis);
        let valid = vec![
            (block_topic.clone(), block),
            (h2_topic.clone(), h2(100)),
            (h2_v4.0.clone(), (h2_v4.1)(101)),
            (tx_topic.clone(), txs(std::slice::from_ref(&tx))),
            // AM36 item 6: the committed view itself is not stale, and a
            // future view is accepted with no cap.
            (h2_topic.clone(), h2(50)),
            (h2_topic.clone(), h2(1_000_000)),
            (h2_v4.0.clone(), (h2_v4.1)(1_000_001)),
        ];
        let invalid = vec![
            // Malformed on every G2 topic.
            (block_topic.clone(), garbage(1)),
            (h2_topic.clone(), garbage(2)),
            (h2_v4.0.clone(), garbage(3)),
            (tx_topic.clone(), garbage(4)),
            // Decodes, but a field is out of range.
            (h2_topic.clone(), h2(u64::MAX)),
            (h2_v4.0.clone(), (h2_v4.1)(u64::MAX)),
            // Bytes that do not decode as a transaction of their type.
            (
                tx_topic.clone(),
                txs(&[
                    tx.clone(),
                    alloy_primitives::Bytes::from_static(&[0x02, 1, 2]),
                ]),
            ),
            // AM36 item 5.
            (
                h2_topic.clone(),
                encode_gov5_gossip_message(&bad_decide(300)).unwrap(),
            ),
            (
                h2_v4.0.clone(),
                crate::h2_v4::encode_gossip(&H2V4Envelope {
                    identity,
                    changes_hash: B256::ZERO,
                    message: bad_decide(301),
                })
                .unwrap(),
            ),
            (
                h2_topic.clone(),
                encode_gov5_gossip_message(&bad_proposal).unwrap(),
            ),
        ];
        // Ignore: well-formed H2 for a view below the committed one (still
        // delivered locally), and transaction batches naming a type outside
        // profile 1 (neither forwarded nor delivered).
        let stale = vec![
            (h2_topic.clone(), h2(10)),
            (h2_v4.0.clone(), (h2_v4.1)(20)),
            (tx_topic.clone(), txs(std::slice::from_ref(&blob_tx))),
            (
                tx_topic.clone(),
                txs(&[tx.clone(), unknown_type_tx.clone()]),
            ),
        ];

        // The service under test.
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            profile1_transport(),
            0,
            genesis,
        )
        .unwrap();
        let (mut service, handle, mut consensus_rx, mut data_rx) =
            NetworkService::new_profile1_participant(
                swarm,
                HashMap::new(),
                false,
                identity.chain_id,
                genesis,
                64 << 20,
            )
            .unwrap();
        let stats = service.gossip_validation_stats();
        service.judge_blocks(480_000_000, Arc::new(AnySeal));
        service
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let listen_addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    service.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready");
        let service_task = tokio::spawn(service.run());
        handle
            .note_committed_qc(crate::h2_wire::encode_h2_qc(&qc(50)).unwrap())
            .unwrap();

        let g2 = crate::gossipsub::profile1::g2_topics(genesis, true);
        let peer = || {
            let mut swarm = crate::transport::build_interop_participant_swarm(
                libp2p::identity::Keypair::generate_ed25519(),
                profile1_transport(),
                0,
                genesis,
            )
            .unwrap();
            for topic in &g2 {
                swarm.behaviour_mut().gossipsub.subscribe(topic).unwrap();
            }
            swarm.dial(listen_addr.clone()).unwrap();
            swarm
        };
        let mut publisher = peer();
        let mut observer = peer();

        let all: Vec<_> = valid
            .iter()
            .chain(&invalid)
            .chain(&stale)
            .cloned()
            .collect();
        let mut unpublished = all.clone();
        let mut heard: Vec<Vec<u8>> = Vec::new();
        // What the node was handed: H2 views and transaction batches.
        let mut delivered_views: Vec<u64> = Vec::new();
        let mut delivered_tx_batches = 0usize;
        let mut note = |event: NetworkEvent| match event {
            NetworkEvent::Gov5H2Message { message, .. } => {
                delivered_views.push(crate::gossipsub::profile1::h2_message_view(&message));
            }
            NetworkEvent::H2V4Message { envelope, .. } => {
                delivered_views.push(crate::gossipsub::profile1::h2_message_view(
                    &envelope.message,
                ));
            }
            NetworkEvent::Gov5TransactionsReceived { .. } => delivered_tx_batches += 1,
            _ => {}
        };
        let start = tokio::time::Instant::now();
        let settle = Duration::from_secs(3);
        let deadline = start + Duration::from_secs(25);
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let mut done_at = None;
        loop {
            tokio::select! {
                _ = publisher.select_next_some() => {}
                Some(event) = consensus_rx.recv() => note(event),
                Some(event) = data_rx.recv() => note(event),
                event = observer.select_next_some() => {
                    if let SwarmEvent::Behaviour(crate::transport::N42BehaviourEvent::Gossipsub(
                        libp2p::gossipsub::Event::Message { message, .. },
                    )) = event
                    {
                        heard.push(message.data);
                    }
                }
                _ = tick.tick() => {
                    // Publish once the mesh had a few heartbeats to form.
                    if start.elapsed() > Duration::from_secs(2) {
                        unpublished.retain(|(topic, data)| {
                            publisher
                                .behaviour_mut()
                                .gossipsub
                                .publish(topic.clone(), data.clone())
                                .is_err()
                        });
                    }
                    let received_all = unpublished.is_empty()
                        && stats.received() as usize >= all.len()
                        && heard.len() >= valid.len();
                    if received_all && done_at.is_none() {
                        done_at = Some(tokio::time::Instant::now());
                    }
                    // Wait a little longer so a wrongly forwarded message
                    // would still arrive.
                    if done_at.is_some_and(|at| at.elapsed() > settle)
                        || tokio::time::Instant::now() > deadline
                    {
                        break;
                    }
                }
            }
        }
        service_task.abort();

        assert!(unpublished.is_empty(), "the publisher never found peers");
        assert_eq!(stats.received() as usize, all.len());
        assert_eq!(stats.accepted() as usize, valid.len());
        assert_eq!(stats.rejected() as usize, invalid.len());
        assert_eq!(stats.ignored() as usize, stale.len());
        assert_eq!(stats.unreported(), 0, "a message left without a report");
        // Accepted H2 and the stale ones go to the handler; rejected and
        // outside-profile transactions do not.
        delivered_views.sort_unstable();
        assert_eq!(
            delivered_views,
            [10, 20, 50, 100, 101, 1_000_000, 1_000_001]
        );
        assert_eq!(delivered_tx_batches, 1);
        heard.sort();
        let mut expected: Vec<Vec<u8>> = valid.into_iter().map(|(_, data)| data).collect();
        expected.sort();
        assert_eq!(
            heard, expected,
            "the observer hears the valid messages only"
        );
    }

    /// Flood ruling phase 1, test 1: a peer not on a Profile-1 validator's
    /// allowlist cannot connect, and nothing it sends reaches the validator's
    /// gossip (so not its duplicate cache either): the same valid message it
    /// tried first is delivered when a member sends it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile1_allowlist_refuses_an_outsider_before_any_stream() {
        use crate::h2_wire::{H2Decide, H2QuorumCertificate};
        use futures::StreamExt;
        use libp2p::swarm::SwarmEvent;

        let (identity, _) = h2_v4_fixture_envelope();
        let genesis = identity.genesis_hash;
        let qc = |view| H2QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(0x44),
            aggregate_signature: vec![0xaa; 96],
            signers_bitmap: vec![4, 0, 0x0f],
        };
        let message = encode_gov5_gossip_message(&H2Message::Decide(H2Decide {
            view: 100,
            block_hash: B256::repeat_byte(0x44),
            commit_qc: qc(100),
        }))
        .unwrap();
        let topic = gov5_h2_topic(genesis);
        // An honest vote (a validator's, view 100) that the outsider copies
        // first; a member relays it later (second review point 4).
        let vote = encode_gov5_gossip_message(&H2Message::Vote(crate::h2_wire::H2Vote {
            view: 100,
            block_hash: B256::repeat_byte(0x44),
            voter: 2,
            signature: n42_primitives::BlsSecretKey::random()
                .unwrap()
                .sign(b"honest vote"),
            high_tc: crate::h2_wire::H2HighTc::Absent,
        }))
        .unwrap();

        let member_key = libp2p::identity::Keypair::generate_ed25519();
        let outsider_key = libp2p::identity::Keypair::generate_ed25519();
        let mut config = profile1_transport();
        config.peer_allowlist = Some(HashSet::from([member_key.public().to_peer_id()]));
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            config,
            0,
            genesis,
        )
        .unwrap();
        let (mut service, handle, mut consensus_rx, _data_rx) =
            NetworkService::new_profile1_participant(
                swarm,
                HashMap::new(),
                false,
                identity.chain_id,
                genesis,
                64 << 20,
            )
            .unwrap();
        let validator = *service.swarm.local_peer_id();
        let stats = service.gossip_validation_stats();
        service
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let listen_addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    service.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready");
        let service_task = tokio::spawn(service.run());
        handle
            .note_committed_qc(crate::h2_wire::encode_h2_qc(&qc(50)).unwrap())
            .unwrap();

        let g2 = crate::gossipsub::profile1::g2_topics(genesis, true);
        let peer = |key| {
            let mut swarm = crate::transport::build_interop_participant_swarm(
                key,
                profile1_transport(),
                1,
                genesis,
            )
            .unwrap();
            for topic in &g2 {
                swarm.behaviour_mut().gossipsub.subscribe(topic).unwrap();
            }
            swarm.dial(listen_addr.clone()).unwrap();
            swarm
        };

        // The outsider dials and keeps trying to publish for 4 s.
        let mut outsider = peer(outsider_key);
        let start = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        let mut outsider_published = 0usize;
        while start.elapsed() < Duration::from_secs(4) {
            tokio::select! {
                _ = outsider.select_next_some() => {}
                _ = tick.tick() => {
                    for data in [&message, &vote] {
                        if outsider.behaviour_mut().gossipsub.publish(topic.clone(), data.clone()).is_ok() {
                            outsider_published += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(
            stats.received(),
            0,
            "nothing of the outsider reached gossip"
        );
        assert!(
            !outsider.is_connected(&validator),
            "the outsider holds no connection (published {outsider_published} times)"
        );
        drop(outsider);

        // A member relays the same Decide and the honest vote the outsider
        // tried: both delivered (the outsider's attempts left nothing that
        // suppresses them, such as a seen-cache entry).
        let mut member = peer(member_key);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let (mut published_decide, mut published_vote) = (false, false);
        let (mut decide_delivered, mut vote_delivered) = (false, false);
        while !(decide_delivered && vote_delivered) && tokio::time::Instant::now() < deadline {
            tokio::select! {
                _ = member.select_next_some() => {}
                Some(event) = consensus_rx.recv() => {
                    if let NetworkEvent::Gov5H2Message { message, .. } = event {
                        match *message {
                            H2Message::Decide(ref decide) if decide.view == 100 => decide_delivered = true,
                            H2Message::Vote(ref vote) if vote.view == 100 && vote.voter == 2 => vote_delivered = true,
                            _ => {}
                        }
                    }
                }
                _ = tick.tick() => {
                    if start.elapsed() > Duration::from_secs(6) {
                        let gossip = &mut member.behaviour_mut().gossipsub;
                        if !published_decide {
                            published_decide = gossip.publish(topic.clone(), message.clone()).is_ok();
                        } else if !published_vote {
                            published_vote = gossip.publish(topic.clone(), vote.clone()).is_ok();
                        }
                    }
                }
            }
        }
        service_task.abort();
        assert!(member.is_connected(&validator), "a member connects");
        assert!(
            decide_delivered,
            "the member's copy of the Decide is delivered"
        );
        assert!(
            vote_delivered,
            "the honest vote relayed by a member is delivered"
        );
        assert_eq!(stats.received(), 2);
        assert_eq!(stats.accepted(), 2);
    }

    /// A Profile-1 participant service with a peer allowlist, listening on
    /// QUIC; returns its handle, events and listen address.
    async fn allowlisted_member(
        key: libp2p::identity::Keypair,
        index: u32,
        allowed: HashSet<PeerId>,
        identity: H2V4ChainIdentity,
    ) -> (
        NetworkService,
        NetworkHandle,
        mpsc::Receiver<NetworkEvent>,
        mpsc::Receiver<NetworkEvent>,
        Multiaddr,
    ) {
        use futures::StreamExt;
        use libp2p::swarm::SwarmEvent;
        let mut config = profile1_transport();
        config.peer_allowlist = Some(allowed);
        let swarm = crate::transport::build_interop_participant_swarm(
            key,
            config,
            index,
            identity.genesis_hash,
        )
        .unwrap();
        let (mut service, handle, consensus_rx, data_rx) =
            NetworkService::new_profile1_participant(
                swarm,
                HashMap::new(),
                false,
                identity.chain_id,
                identity.genesis_hash,
                64 << 20,
            )
            .unwrap();
        service
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    service.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready");
        (service, handle, consensus_rx, data_rx, addr)
    }

    /// Runs a 7-member fleet whose lists come from `lists[i]` (member i's
    /// view of the members' ids). Every member publishes an H2 Decide for
    /// view 100 + i (real wire encoding, through the real gossip and direct
    /// stream paths and their validation; BLS is the orchestrator's, not
    /// exercised here) until each member got what it can get or 30 s pass.
    /// Returns, per member, the views delivered and the peers connected at
    /// the end (`PeerConnected` minus `PeerDisconnected`; one dial per pair,
    /// so no duplicate connection closes under a live one).
    async fn allowlisted_fleet(
        keys: Vec<libp2p::identity::Keypair>,
        lists: Vec<crate::peer_allowlist::PeerAllowlist>,
        expect: impl Fn(usize) -> HashSet<u64>,
    ) -> Vec<(HashSet<u64>, HashSet<PeerId>)> {
        use crate::h2_wire::{H2Decide, H2QuorumCertificate};
        let (identity, _) = h2_v4_fixture_envelope();
        let qc = |view, block| H2QuorumCertificate {
            view,
            block_hash: block,
            aggregate_signature: vec![0xaa; 96],
            signers_bitmap: vec![7, 0, 0x1f],
        };
        let n = keys.len();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<(usize, NetworkEvent)>();
        let mut handles = Vec::new();
        let mut addrs = Vec::new();
        let mut tasks = Vec::new();
        for (i, key) in keys.into_iter().enumerate() {
            let local = key.public().to_peer_id();
            let allowed = lists[i].allowed(&local);
            let (service, handle, mut consensus_rx, mut data_rx, addr) =
                allowlisted_member(key, i as u32, allowed, identity).await;
            handle
                .note_committed_qc(
                    crate::h2_wire::encode_h2_qc(&qc(50, B256::repeat_byte(0x50))).unwrap(),
                )
                .unwrap();
            tasks.push(tokio::spawn(service.run()));
            for mut rx in [
                std::mem::replace(&mut consensus_rx, mpsc::channel(1).1),
                std::mem::replace(&mut data_rx, mpsc::channel(1).1),
            ] {
                let tx = event_tx.clone();
                tasks.push(tokio::spawn(async move {
                    while let Some(event) = rx.recv().await {
                        if tx.send((i, event)).is_err() {
                            break;
                        }
                    }
                }));
            }
            handles.push(handle);
            addrs.push(addr);
        }
        // One dial per pair (no simultaneous-dial duplicates).
        for (i, handle) in handles.iter().enumerate() {
            for addr in addrs.iter().skip(i + 1) {
                let _ = handle.dial(addr.clone());
            }
        }
        let mut got: Vec<(HashSet<u64>, HashSet<PeerId>)> = vec![Default::default(); n];
        let done = |got: &Vec<(HashSet<u64>, HashSet<PeerId>)>| {
            // Each expected message comes from a distinct connected peer.
            (0..n).all(|i| expect(i).is_subset(&got[i].0) && got[i].1.len() >= expect(i).len())
        };
        let start = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        while start.elapsed() < Duration::from_secs(30) && !done(&got) {
            tokio::select! {
                Some((i, event)) = event_rx.recv() => match event {
                    NetworkEvent::Gov5H2Message { message, .. } => {
                        got[i].0.insert(crate::gossipsub::profile1::h2_message_view(&message));
                    }
                    NetworkEvent::H2V4Message { envelope, .. } => {
                        got[i].0.insert(crate::gossipsub::profile1::h2_message_view(&envelope.message));
                    }
                    NetworkEvent::PeerConnected(peer) => {
                        got[i].1.insert(peer);
                    }
                    NetworkEvent::PeerDisconnected(peer) => {
                        got[i].1.remove(&peer);
                    }
                    _ => {}
                },
                _ = tick.tick() => {
                    if start.elapsed() < Duration::from_secs(2) {
                        continue;
                    }
                    for (i, handle) in handles.iter().enumerate() {
                        let view = 100 + i as u64;
                        let _ = handle.broadcast_h2_v4(H2V4Envelope {
                            identity,
                            changes_hash: B256::ZERO,
                            message: H2Message::Decide(H2Decide {
                                view,
                                block_hash: B256::repeat_byte(i as u8 + 1),
                                commit_qc: qc(view, B256::repeat_byte(i as u8 + 1)),
                            }),
                        });
                    }
                }
            }
        }
        // Let a stray message arrive before the result is read.
        let settle = tokio::time::Instant::now();
        while settle.elapsed() < Duration::from_secs(2) {
            tokio::select! {
                Some((i, event)) = event_rx.recv() => match event {
                    NetworkEvent::Gov5H2Message { message, .. } => {
                        got[i].0.insert(crate::gossipsub::profile1::h2_message_view(&message));
                    }
                    NetworkEvent::H2V4Message { envelope, .. } => {
                        got[i].0.insert(crate::gossipsub::profile1::h2_message_view(&envelope.message));
                    }
                    NetworkEvent::PeerConnected(peer) => {
                        got[i].1.insert(peer);
                    }
                    NetworkEvent::PeerDisconnected(peer) => {
                        got[i].1.remove(&peer);
                    }
                    _ => {}
                },
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
        for task in tasks {
            task.abort();
        }
        got
    }

    fn fleet_list(ids: &[PeerId]) -> crate::peer_allowlist::PeerAllowlist {
        let members = ids
            .iter()
            .enumerate()
            .map(|(i, id)| format!("{i}={id}"))
            .collect::<Vec<_>>()
            .join(",");
        crate::peer_allowlist::PeerAllowlist::parse(&members, "").unwrap()
    }

    /// Second review point 4: seven members, each with the full list, connect
    /// to each other and every member's consensus message reaches every
    /// other member.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_seven_member_fleet_with_lists_delivers_every_message() {
        let keys: Vec<_> = (0..7)
            .map(|_| libp2p::identity::Keypair::generate_ed25519())
            .collect();
        let ids: Vec<_> = keys.iter().map(|k| k.public().to_peer_id()).collect();
        let list = fleet_list(&ids);
        let expect = |i: usize| {
            (0..7u64)
                .filter(|j| *j != i as u64)
                .map(|j| 100 + j)
                .collect()
        };
        let got = allowlisted_fleet(keys, vec![list; 7], expect).await;
        for (i, (views, peers)) in got.iter().enumerate() {
            let want: HashSet<u64> = expect(i);
            assert!(want.is_subset(views), "member {i}: views {views:?}");
            assert_eq!(peers.len(), 6, "member {i} connects to the six others");
        }
    }

    /// Second review point 4: a stale peer id for validator 6 in the lists of
    /// members 0-5. The six deliver every message among themselves; validator
    /// 6 is refused (none of its messages arrive, it connects to nobody);
    /// the watch of every other member names index 6, and only it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stale_member_id_isolates_that_member_and_the_watch_names_its_index() {
        let keys: Vec<_> = (0..7)
            .map(|_| libp2p::identity::Keypair::generate_ed25519())
            .collect();
        let ids: Vec<_> = keys.iter().map(|k| k.public().to_peer_id()).collect();
        let mut stale_ids = ids.clone();
        stale_ids[6] = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let stale = fleet_list(&stale_ids);
        let mut lists = vec![stale.clone(); 6];
        lists.push(fleet_list(&ids));
        let expect = |i: usize| {
            if i == 6 {
                HashSet::new()
            } else {
                (0..6u64)
                    .filter(|j| *j != i as u64)
                    .map(|j| 100 + j)
                    .collect()
            }
        };
        let started = std::time::Instant::now();
        let got = allowlisted_fleet(keys, lists, expect).await;
        for (i, (views, peers)) in got.iter().enumerate().take(6) {
            assert!(expect(i).is_subset(views), "member {i}: views {views:?}");
            assert!(
                !views.contains(&106),
                "member {i} got validator 6's message"
            );
            assert_eq!(peers.len(), 5, "member {i} connects to the five others");
            let mut watch = crate::peer_allowlist::AllowlistWatch::new(&stale, &ids[i], started);
            let alarms = watch.tick(
                started + crate::peer_allowlist::MEMBER_UNCONNECTED_AFTER + Duration::from_secs(1),
                |peer| peers.contains(peer),
            );
            assert_eq!(alarms.len(), 1, "member {i}: {alarms:?}");
            assert!(
                matches!(
                    alarms[0],
                    crate::peer_allowlist::Alarm::MemberUnconnected { index: Some(6), peer, .. }
                        if peer == stale_ids[6]
                ),
                "member {i}: {alarms:?}"
            );
        }
        let (views, peers) = &got[6];
        assert!(views.is_empty(), "validator 6 is refused: {views:?}");
        assert!(
            peers.is_empty(),
            "validator 6 holds no connection: {peers:?}"
        );
    }

    /// A TOOL, not a test (second review point 4): it asserts only that it
    /// sent something; the measurement is the target's metrics and logs.
    ///
    /// Flood ruling point 8, manual (ignored): floods a running Profile-1
    /// node (a relay) with well-formed H2 Decide messages carrying forged
    /// certificates, for views just above the committed one, at
    /// `FLOOD_RATE` messages per second (default 5000) for `FLOOD_SECONDS`.
    /// `FLOOD_TARGET` is the relay's multiaddr, `FLOOD_GENESIS` the genesis
    /// hash, `FLOOD_VIEW` the committed view to start above.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "manual: needs a running node"]
    async fn allowlist_flood_at_a_relay() {
        use crate::h2_wire::{H2Decide, H2QuorumCertificate};
        use futures::StreamExt;
        let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} unset"));
        let target: Multiaddr = env("FLOOD_TARGET").parse().unwrap();
        let genesis: B256 = env("FLOOD_GENESIS").parse().unwrap();
        let view: u64 = env("FLOOD_VIEW").parse().unwrap();
        let rate: u64 = std::env::var("FLOOD_RATE").map_or(5000, |v| v.parse().unwrap());
        let seconds: u64 = std::env::var("FLOOD_SECONDS").map_or(60, |v| v.parse().unwrap());
        let topic = gov5_h2_topic(genesis);
        let mut swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            profile1_transport(),
            1,
            genesis,
        )
        .unwrap();
        for g2 in crate::gossipsub::profile1::g2_topics(genesis, true) {
            swarm.behaviour_mut().gossipsub.subscribe(&g2).unwrap();
        }
        swarm.dial(target).unwrap();
        let start = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        let per_tick = (rate / 100).max(1);
        let (mut sent, mut failed, mut n) = (0u64, 0u64, 0u64);
        while start.elapsed() < Duration::from_secs(seconds + 3) {
            tokio::select! {
                _ = swarm.select_next_some() => {}
                _ = tick.tick() => {
                    if start.elapsed() < Duration::from_secs(3) {
                        continue;
                    }
                    for _ in 0..per_tick {
                        n += 1;
                        let mut hash = [0u8; 32];
                        hash[..8].copy_from_slice(&n.to_be_bytes());
                        let v = view + 1 + n % 32;
                        let data = encode_gov5_gossip_message(&H2Message::Decide(H2Decide {
                            view: v,
                            block_hash: B256::from(hash),
                            commit_qc: H2QuorumCertificate {
                                view: v,
                                block_hash: B256::from(hash),
                                aggregate_signature: vec![0xaa; 96],
                                signers_bitmap: vec![7, 0, 0x1f],
                            },
                        }))
                        .unwrap();
                        match swarm.behaviour_mut().gossipsub.publish(topic.clone(), data) {
                            Ok(_) => sent += 1,
                            Err(_) => failed += 1,
                        }
                    }
                }
            }
        }
        eprintln!("FLOOD sent={sent} failed={failed} seconds={seconds} rate={rate}");
        assert!(sent > 0, "the flood never reached the relay");
    }

    /// A profile-1 swarm needs the gov5 transport (anonymous envelope).
    #[test]
    fn profile1_swarm_needs_the_gov5_transport() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let result = crate::transport::build_swarm_with_validator_index(
            libp2p::identity::Keypair::generate_ed25519(),
            profile1_transport(),
            Some(0),
            B256::ZERO,
        );
        assert!(result.is_err());
    }

    #[test]
    fn unbound_signed_trust_is_refused_when_bindings_exist() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let (identity, _) = h2_v4_fixture_envelope();
        let (mut bound, ..) =
            h2_participant_service(identity, 0, HashMap::from([(1, PeerId::random())]));
        assert!(bound.trust_signed_messages_without_peer_bindings().is_err());
        assert!(!bound.trusts_signed_messages_without_peer_bindings());

        let swarm = crate::transport::build_swarm_with_validator_index(
            libp2p::identity::Keypair::generate_ed25519(),
            crate::transport::TransportConfig::for_network_size(4),
            Some(0),
            identity.genesis_hash,
        )
        .unwrap();
        let (mut native, ..) =
            NetworkService::new_with_expected_validator_peer_ids(swarm, HashMap::new(), false)
                .unwrap();
        assert!(
            native
                .trust_signed_messages_without_peer_bindings()
                .is_err()
        );

        let (mut unbound, ..) = h2_participant_service(identity, 0, HashMap::new());
        unbound
            .trust_signed_messages_without_peer_bindings()
            .unwrap();
        assert!(unbound.trusts_signed_messages_without_peer_bindings());
    }

    /// A Profile-1 validator without bindings exchanges direct H2-v4 traffic
    /// with a peer whose transport id it cannot bind to a validator (a gov5 or
    /// n42-rs node): it accepts that peer's `hotstuff_direct` message and its
    /// own broadcast reaches the peer over `hotstuff_direct` as well. Without
    /// the Profile-1 rule the same inbound message is refused.
    async fn unbound_direct_exchange(trust_unbound: bool) -> (bool, bool) {
        use futures::StreamExt;
        use libp2p::swarm::SwarmEvent;

        let (identity, envelope) = h2_v4_fixture_envelope();
        let (mut service, handle, mut consensus_rx, _data_rx) =
            h2_participant_service(identity, 3, HashMap::new());
        if trust_unbound {
            service
                .trust_signed_messages_without_peer_bindings()
                .unwrap();
        }
        let service_peer = *service.swarm.local_peer_id();
        service
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let listen_addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    service.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready");
        let service_task = tokio::spawn(service.run());

        // The "foreign" validator: a bare participant swarm, not subscribed to
        // any H2 topic, so only the direct stream can carry messages.
        let mut foreign = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            crate::transport::TransportConfig::for_network_size(4),
            0,
            identity.genesis_hash,
        )
        .unwrap();
        foreign.dial(listen_addr).unwrap();
        let data = encode_gov5_gossip_message(&envelope.message).unwrap();

        let mut inbound_accepted = false;
        let mut outbound_received = false;
        let mut sent_direct = false;
        let mut broadcast_sent = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            tokio::select! {
                event = foreign.select_next_some() => match event {
                    SwarmEvent::Behaviour(crate::transport::N42BehaviourEvent::Identify(
                        libp2p::identify::Event::Received { peer_id, .. },
                    )) if peer_id == service_peer && !sent_direct => {
                        sent_direct = true;
                        foreign.behaviour_mut().gov5_hotstuff_direct.send_request(
                            &service_peer,
                            Gov5HotstuffDirectRequest { data: data.clone() },
                        );
                    }
                    SwarmEvent::Behaviour(crate::transport::N42BehaviourEvent::Gov5HotstuffDirect(
                        libp2p::request_response::Event::Message {
                            peer,
                            message: libp2p::request_response::Message::Request { request, channel, .. },
                            ..
                        },
                    )) if peer == service_peer => {
                        assert_eq!(decode_gov5_gossip_message(&request.data).unwrap(), envelope.message);
                        outbound_received = true;
                        let _ = foreign
                            .behaviour_mut()
                            .gov5_hotstuff_direct
                            .send_response(channel, Gov5HotstuffDirectResponse);
                    }
                    _ => {}
                },
                Some(event) = consensus_rx.recv() => {
                    if let NetworkEvent::Gov5H2Message { source, message } = event {
                        assert_eq!(*message, envelope.message);
                        if source == *foreign.local_peer_id() {
                            inbound_accepted = true;
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
            // Broadcast once the service has identified the foreign peer.
            if sent_direct && !broadcast_sent {
                broadcast_sent = true;
                tokio::time::sleep(Duration::from_millis(300)).await;
                handle.broadcast_h2_v4(envelope.clone()).unwrap();
            }
            if (inbound_accepted && outbound_received) || tokio::time::Instant::now() > deadline {
                break;
            }
        }
        service_task.abort();
        (inbound_accepted, outbound_received)
    }

    /// A participant and a bare gov5-like swarm share `transaction_v2`: a
    /// batch the foreign member publishes in gov5's wire form reaches the
    /// participant's data lane in the pool bridge's RLP form, and a
    /// transaction the participant publishes arrives at the foreign member
    /// in gov5's wire form.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gov5_transaction_topic_carries_batches_both_ways() {
        use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
        use alloy_eips::eip2718::{Decodable2718, Encodable2718};
        use futures::StreamExt;
        use libp2p::swarm::SwarmEvent;

        fn tx(nonce: u64) -> TxEnvelope {
            let tx = TxEip1559 {
                chain_id: 94,
                nonce,
                gas_limit: 21_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1,
                to: alloy_primitives::TxKind::Call(alloy_primitives::Address::repeat_byte(0x33)),
                ..Default::default()
            };
            let sig = alloy_primitives::Signature::new(
                alloy_primitives::U256::from(1u64),
                alloy_primitives::U256::from(2u64),
                false,
            );
            TxEnvelope::Eip1559(tx.into_signed(sig))
        }

        let (identity, _) = h2_v4_fixture_envelope();
        let topic = gov5_tx_topic(identity.genesis_hash);
        let (mut service, handle, _consensus_rx, mut data_rx) =
            h2_participant_service(identity, 3, HashMap::new());
        service
            .trust_signed_messages_without_peer_bindings()
            .unwrap();
        service
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let listen_addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    service.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready");
        let service_task = tokio::spawn(service.run());

        let mut foreign = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            crate::transport::TransportConfig::for_network_size(4),
            0,
            identity.genesis_hash,
        )
        .unwrap();
        foreign.behaviour_mut().gossipsub.subscribe(&topic).unwrap();
        foreign.dial(listen_addr).unwrap();

        let inbound: Vec<alloy_primitives::Bytes> = [tx(0), tx(1)]
            .iter()
            .map(|t| t.encoded_2718().into())
            .collect();
        let inbound_message = crate::snappy_pool::raw_compress(
            &crate::gov5_tx_gossip::encode_tx_batch(&inbound).unwrap(),
        )
        .unwrap();
        let local = tx(7);
        let local_network_rlp = alloy_rlp::encode(
            n42_tx_types::N42TxEnvelope::decode_2718_exact(&local.encoded_2718()).unwrap(),
        );

        let mut heard_inbound = false;
        let mut heard_outbound = false;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !(heard_inbound && heard_outbound) && tokio::time::Instant::now() < deadline {
            tokio::select! {
                event = foreign.select_next_some() => {
                    if let SwarmEvent::Behaviour(crate::transport::N42BehaviourEvent::Gossipsub(
                        libp2p::gossipsub::Event::Message { message, .. },
                    )) = event
                        && message.topic == topic.hash()
                    {
                        let txs = crate::gov5_tx_gossip::decode_gossip_message(&message.data).unwrap();
                        assert_eq!(txs, vec![alloy_primitives::Bytes::from(local.encoded_2718())]);
                        heard_outbound = true;
                    }
                }
                Some(event) = data_rx.recv() => {
                    if let NetworkEvent::Gov5TransactionsReceived { source, txs } = event {
                        assert_eq!(source, *foreign.local_peer_id());
                        let expected: Vec<Vec<u8>> = [tx(0), tx(1)]
                            .iter()
                            .map(|t| alloy_rlp::encode(
                                n42_tx_types::N42TxEnvelope::decode_2718_exact(&t.encoded_2718()).unwrap(),
                            ))
                            .collect();
                        assert_eq!(txs, expected);
                        heard_inbound = true;
                    }
                }
                _ = tick.tick() => {
                    // Until the meshes know of each other a publish has no
                    // peers; repeat (gossipsub drops duplicates by id).
                    if !heard_inbound {
                        let _ = foreign
                            .behaviour_mut()
                            .gossipsub
                            .publish(topic.clone(), inbound_message.clone());
                    }
                    if !heard_outbound {
                        handle.publish_gov5_transactions(vec![local_network_rlp.clone()]).unwrap();
                    }
                }
            }
        }
        service_task.abort();
        assert!(heard_inbound, "the participant heard the gov5 batch");
        assert!(
            heard_outbound,
            "the gov5 member heard the participant's transaction"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile1_unbound_validator_exchanges_direct_h2_v4_with_an_unbound_peer() {
        assert_eq!(unbound_direct_exchange(true).await, (true, true));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bound_validator_refuses_direct_h2_v4_from_an_unbound_peer() {
        assert_eq!(unbound_direct_exchange(false).await, (false, false));
    }

    /// The AM36 test messages for the direct stream: a QC of `view`.
    fn direct_test_qc(view: u64) -> crate::h2_wire::H2QuorumCertificate {
        crate::h2_wire::H2QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(0x44),
            aggregate_signature: vec![0xaa; 96],
            signers_bitmap: vec![4, 0, 0x0f],
        }
    }

    fn direct_test_proposal(view: u64, justify_view: u64) -> H2Message {
        H2Message::Proposal(crate::h2_wire::H2Proposal {
            view,
            block_hash: B256::repeat_byte(0x45),
            justify_qc: direct_test_qc(justify_view),
            proposer: 0,
            signature: n42_primitives::BlsSecretKey::random()
                .unwrap()
                .sign(b"am36"),
            prepare_qc: None,
            tx_root_hash: B256::ZERO,
        })
    }

    /// What a member is handed from the `hotstuff_direct` stream of an
    /// authorized peer that sends `messages` one after another: the views of
    /// the messages handed up, in arrival order.
    async fn direct_stream_views_handed_up(profile1: bool, messages: Vec<H2Message>) -> Vec<u64> {
        use futures::StreamExt;
        use libp2p::swarm::SwarmEvent;

        let (identity, _) = h2_v4_fixture_envelope();
        let genesis = identity.genesis_hash;
        let transport = || {
            if profile1 {
                profile1_transport()
            } else {
                crate::transport::TransportConfig::for_network_size(4)
            }
        };
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            transport(),
            3,
            genesis,
        )
        .unwrap();
        let (mut service, _handle, mut consensus_rx, _data_rx) = if profile1 {
            NetworkService::new_profile1_participant(
                swarm,
                HashMap::new(),
                false,
                identity.chain_id,
                genesis,
                64 << 20,
            )
            .unwrap()
        } else {
            NetworkService::new_gov5_h2_participant(
                swarm,
                HashMap::new(),
                false,
                identity.chain_id,
                genesis,
            )
            .unwrap()
        };
        // The sender counts as a validator's peer, as the leader's does.
        service
            .trust_signed_messages_without_peer_bindings()
            .unwrap();
        let service_peer = *service.swarm.local_peer_id();
        service
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let listen_addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    service.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready");
        let service_task = tokio::spawn(service.run());

        let mut to_send = messages
            .iter()
            .map(|message| encode_gov5_gossip_message(message).unwrap())
            .collect::<std::collections::VecDeque<_>>();

        let mut sender = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            transport(),
            0,
            genesis,
        )
        .unwrap();
        sender.dial(listen_addr).unwrap();

        let mut handed_up = Vec::new();
        let mut identified = false;
        let mut answered = 0usize;
        let mut settle_until = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            tokio::select! {
                event = sender.select_next_some() => match event {
                    SwarmEvent::Behaviour(crate::transport::N42BehaviourEvent::Identify(
                        libp2p::identify::Event::Received { peer_id, .. },
                    )) if peer_id == service_peer && !identified => {
                        identified = true;
                        let data = to_send.pop_front().unwrap();
                        sender
                            .behaviour_mut()
                            .gov5_hotstuff_direct
                            .send_request(&service_peer, Gov5HotstuffDirectRequest { data });
                    }
                    // One message at a time: the next goes out when the
                    // member has finished with the one before.
                    SwarmEvent::Behaviour(crate::transport::N42BehaviourEvent::Gov5HotstuffDirect(
                        libp2p::request_response::Event::Message {
                            message: libp2p::request_response::Message::Response { .. },
                            ..
                        }
                        | libp2p::request_response::Event::OutboundFailure { .. },
                    )) => {
                        answered += 1;
                        match to_send.pop_front() {
                            Some(data) => {
                                sender.behaviour_mut().gov5_hotstuff_direct.send_request(
                                    &service_peer,
                                    Gov5HotstuffDirectRequest { data },
                                );
                            }
                            None => {
                                settle_until = Some(
                                    tokio::time::Instant::now() + Duration::from_millis(500),
                                );
                            }
                        }
                    }
                    _ => {}
                },
                Some(event) = consensus_rx.recv() => {
                    if let NetworkEvent::Gov5H2Message { source, message } = event {
                        assert_eq!(source, *sender.local_peer_id());
                        assert!(messages.contains(&message));
                        handed_up.push(crate::gossipsub::profile1::h2_message_view(&message));
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            let now = tokio::time::Instant::now();
            if settle_until.is_some_and(|at| now >= at) || now > deadline {
                break;
            }
        }
        service_task.abort();
        assert_eq!(
            answered,
            messages.len(),
            "every direct message was answered"
        );
        handed_up
    }

    /// A proposal whose justify QC is for its own view, one whose justify QC
    /// is for a later view, a Decide whose commit QC is for another view,
    /// and a proposal whose justify QC is for the view before.
    fn direct_test_am36_messages() -> Vec<H2Message> {
        vec![
            direct_test_proposal(200, 200),
            direct_test_proposal(201, 204),
            H2Message::Decide(crate::h2_wire::H2Decide {
                view: 202,
                block_hash: B256::repeat_byte(0x44),
                commit_qc: direct_test_qc(201),
            }),
            direct_test_proposal(203, 202),
        ]
    }

    /// AM36 item 5 on the direct stream (Profile 1): of the four messages
    /// only the proposal whose justify QC is for an earlier view reaches the
    /// node; the gossip topics refuse the same three.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile1_direct_stream_drops_h2_messages_with_a_field_out_of_range() {
        assert_eq!(
            direct_stream_views_handed_up(true, direct_test_am36_messages()).await,
            vec![203]
        );
    }

    /// Off Profile 1 the direct stream applies no AM36 rule, as the gossip
    /// topics do not: all four are handed up (the engine refuses the
    /// proposals itself).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_direct_stream_range_check_is_profile1_only() {
        assert_eq!(
            direct_stream_views_handed_up(false, direct_test_am36_messages()).await,
            vec![200, 201, 202, 203]
        );
    }

    /// Ruled 2026-12-09: a Timeout's or a TC's HighQC view is not bounded by
    /// the message's view. On the Profile-1 direct stream a Timeout, a Vote
    /// carrying a TC and a NewView whose HighQC is at or above their view
    /// are all handed up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile1_direct_stream_hands_up_a_high_qc_at_or_above_the_view() {
        use crate::h2_wire::{H2HighTc, H2NewView, H2Timeout, H2TimeoutCertificate, H2Vote};
        let signature = n42_primitives::BlsSecretKey::random()
            .unwrap()
            .sign(b"am36");
        let tc = |view, high| H2TimeoutCertificate {
            view,
            aggregate_signature: vec![0xaa; 96],
            signers_bitmap: vec![4, 0, 0x0f],
            high_qc: direct_test_qc(high),
        };
        let messages = vec![
            H2Message::Timeout(H2Timeout {
                view: 300,
                high_qc: direct_test_qc(300),
                sender: 0,
                signature: signature.clone(),
                high_tc: crate::h2_wire::H2HighTc::Absent,
            }),
            H2Message::Timeout(H2Timeout {
                view: 301,
                high_qc: direct_test_qc(304),
                sender: 0,
                signature: signature.clone(),
                high_tc: H2HighTc::Certificate(tc(300, 303)),
            }),
            H2Message::Vote(H2Vote {
                view: 302,
                block_hash: B256::repeat_byte(0x45),
                voter: 0,
                signature: signature.clone(),
                high_tc: H2HighTc::Certificate(tc(301, 305)),
            }),
            H2Message::NewView(H2NewView {
                view: 303,
                timeout_certificate: tc(302, 306),
                leader: 0,
                signature,
            }),
        ];
        assert_eq!(
            direct_stream_views_handed_up(true, messages).await,
            vec![300, 301, 302, 303]
        );
    }

    fn served_block_fixture(number: u64) -> Vec<u8> {
        use alloy_consensus::{Block, Header, TxEnvelope, proofs::calculate_transaction_root};
        let block: Block<TxEnvelope> = Block {
            header: Header {
                number,
                ommers_hash: B256::ZERO,
                transactions_root: calculate_transaction_root::<TxEnvelope>(&[]),
                base_fee_per_gas: Some(0),
                extra_data: alloy_primitives::Bytes::from_static(b"N42H\x07\0\0\0\0\0\0\0"),
                ..Default::default()
            },
            body: Default::default(),
        };
        crate::gov5_block::encode_gov5_block_rlp(
            &alloy_rpc_types_engine::ExecutionData::from_block_unchecked(
                block.header.hash_slow(),
                &block,
            ),
        )
        .unwrap()
    }

    #[test]
    fn gov5_mismatched_fetch_does_not_remove_cached_block_or_grow_fifo() {
        let mut blocks = HashMap::new();
        let mut order = VecDeque::new();
        let rlp = served_block_fixture(1);
        let hash = cache_gov5_served_block(&mut blocks, &mut order, &rlp, None).unwrap();
        let other = served_block_fixture(2);
        for response in [&rlp, &other]
            .into_iter()
            .cycle()
            .take(MAX_SERVED_GOV5_BLOCKS * 2)
        {
            assert!(matches!(
                cache_gov5_served_block(&mut blocks, &mut order, response, Some(B256::ZERO)),
                Err(Gov5BlockError::UnexpectedBlockHash { .. })
            ));
        }
        assert_eq!(blocks.len(), 1);
        assert_eq!(*blocks[&hash].rlp, rlp);
        assert_eq!(order, VecDeque::from([hash]));
    }

    #[test]
    fn gov5_duplicate_keeps_one_entry_and_validates_changed_body() {
        let mut blocks = HashMap::new();
        let mut order = VecDeque::new();
        let rlp = served_block_fixture(1);
        let hash = cache_gov5_served_block(&mut blocks, &mut order, &rlp, None).unwrap();
        assert_eq!(
            cache_gov5_served_block(&mut blocks, &mut order, &rlp, Some(hash)).unwrap(),
            hash
        );
        assert_eq!(blocks.len(), 1);
        let mut corrupt = rlp.clone();
        *corrupt.last_mut().unwrap() = 0x80;
        assert_eq!(attributable_hash(&corrupt), Some(hash));
        assert!(cache_gov5_served_block(&mut blocks, &mut order, &corrupt, Some(hash)).is_err());
        assert_eq!(*blocks[&hash].rlp, rlp);
        assert_eq!(order, VecDeque::from([hash]));
    }

    #[test]
    fn gov5_unverified_body_is_checked_when_served() {
        let mut blocks = HashMap::new();
        let mut order = VecDeque::new();
        let rlp = served_block_fixture(1);
        let mut corrupt = rlp.clone();
        *corrupt.last_mut().unwrap() = 0x80;
        // A corrupt body with an honest header is retained unchecked and
        // dropped instead of served.
        let hash = cache_gov5_served_block_unverified(&mut blocks, &mut order, &corrupt).unwrap();
        assert!(!blocks[&hash].verified);
        assert!(servable_gov5_block(&mut blocks, &mut order, &hash).is_none());
        assert!(blocks.is_empty() && order.is_empty());
        // Of a corrupt body and a good one the good one is served, whichever
        // came first, and is not displaced in turn.
        for (first, second) in [(&corrupt, &rlp), (&rlp, &corrupt)] {
            for body in [first, second] {
                cache_gov5_served_block_unverified(&mut blocks, &mut order, body).unwrap();
            }
            assert_eq!(blocks[&hash].bytes(), 2 * rlp.len());
            let served = servable_gov5_block(&mut blocks, &mut order, &hash);
            assert_eq!(*served.unwrap(), rlp);
            cache_gov5_served_block_unverified(&mut blocks, &mut order, &corrupt).unwrap();
            assert_eq!(*blocks[&hash].rlp, rlp);
            assert!(blocks[&hash].verified && blocks[&hash].other.is_none());
            assert_eq!(order, VecDeque::from([hash]));
            blocks.clear();
            order.clear();
        }
        cache_gov5_served_block_unverified(&mut blocks, &mut order, &rlp).unwrap();
        // A checked fetch response replaces an unchecked body.
        let other = served_block_fixture(2);
        let other_hash =
            cache_gov5_served_block_unverified(&mut blocks, &mut order, &other).unwrap();
        assert_eq!(
            cache_gov5_served_block(&mut blocks, &mut order, &other, Some(other_hash)).unwrap(),
            other_hash
        );
        assert!(blocks[&other_hash].verified);
        assert_eq!(order, VecDeque::from([hash, other_hash]));
    }

    #[test]
    fn gov5_serve_cache_drops_the_oldest_bodies_over_its_byte_budget() {
        let mut blocks = HashMap::new();
        let mut order = VecDeque::new();
        let hashes: Vec<_> = (1..=4u64)
            .map(|number| {
                cache_gov5_served_block(
                    &mut blocks,
                    &mut order,
                    &served_block_fixture(number),
                    None,
                )
                .unwrap()
            })
            .collect();
        let size = blocks[&hashes[0]].rlp.len();
        // Room for two and a half: the two oldest go.
        evict_served_gov5_blocks_over(&mut blocks, &mut order, size * 5 / 2);
        assert_eq!(order, VecDeque::from([hashes[2], hashes[3]]));
        assert_eq!(blocks.len(), 2);
        // The newest stays even when it alone is over the budget.
        evict_served_gov5_blocks_over(&mut blocks, &mut order, 0);
        assert_eq!(order, VecDeque::from([hashes[3]]));
        assert!(blocks.contains_key(&hashes[3]));
    }

    /// The last own bodies are neither replaced nor pushed out by those of others,
    /// however many come; older own ones are as any other.
    #[test]
    fn an_own_body_gives_way_to_later_own_ones_only() {
        let (mut blocks, mut order) = (HashMap::new(), VecDeque::new());
        let of_a_peer = |blocks: &mut _, order: &mut _, rlp: &[u8]| {
            cache_gov5_served_block_unverified(blocks, order, rlp).unwrap()
        };
        let own = served_block_fixture(1);
        let mut wrong = own.clone();
        *wrong.last_mut().unwrap() = 0x80;
        let hash = of_a_peer(&mut blocks, &mut order, &wrong);
        assert_eq!(
            cache_own_gov5_served_block(&mut blocks, &mut order, &own).unwrap(),
            hash
        );
        of_a_peer(&mut blocks, &mut order, &wrong);
        assert_eq!(*blocks[&hash].rlp, own);
        assert!(blocks[&hash].verified && blocks[&hash].other.is_none());
        for number in 2..5 {
            let last = of_a_peer(&mut blocks, &mut order, &served_block_fixture(number));
            evict_served_gov5_blocks_over(&mut blocks, &mut order, 0);
            assert_eq!(order, VecDeque::from([hash, last]));
        }
        for number in 5..=10 + MAX_SERVED_GOV5_BLOCKS as u64 {
            of_a_peer(&mut blocks, &mut order, &served_block_fixture(number));
        }
        assert_eq!(blocks.len(), MAX_SERVED_GOV5_BLOCKS);
        assert_eq!((order[0], *blocks[&hash].rlp == own), (hash, true));

        let later: Vec<_> = (2_000..2_000 + OWN_SERVED_GOV5_BLOCKS as u64)
            .map(|number| {
                let rlp = served_block_fixture(number);
                cache_own_gov5_served_block(&mut blocks, &mut order, &rlp).unwrap()
            })
            .collect();
        let last = of_a_peer(&mut blocks, &mut order, &served_block_fixture(3_000));
        evict_served_gov5_blocks_over(&mut blocks, &mut order, 0);
        assert_eq!(order, [&later[..], &[last]].concat());
        // Beyond the budget the own ones give way to a newer own one.
        let newest = served_block_fixture(4_000);
        let newest = cache_own_gov5_served_block(&mut blocks, &mut order, &newest).unwrap();
        evict_served_gov5_blocks_over(&mut blocks, &mut order, 0);
        assert_eq!(order, VecDeque::from([newest]));
    }

    #[test]
    fn gov5_serve_cache_evicts_in_fifo_order_at_capacity() {
        let mut blocks = HashMap::new();
        let mut order = VecDeque::new();
        let first =
            cache_gov5_served_block(&mut blocks, &mut order, &served_block_fixture(0), None)
                .unwrap();
        for number in 1..=MAX_SERVED_GOV5_BLOCKS {
            cache_gov5_served_block(
                &mut blocks,
                &mut order,
                &served_block_fixture(number as u64),
                None,
            )
            .unwrap();
        }
        assert_eq!(blocks.len(), MAX_SERVED_GOV5_BLOCKS);
        assert_eq!(order.len(), MAX_SERVED_GOV5_BLOCKS);
        assert!(!blocks.contains_key(&first));
        assert!(order.iter().all(|hash| blocks.contains_key(hash)));
    }

    #[test]
    fn gov5_direct_requires_trust_or_validator_binding() {
        let peer = PeerId::random();
        let other = PeerId::random();
        let routed = HashMap::from([(peer, 3)]);
        let authenticated = HashMap::from([(peer, 3)]);

        assert!(!gov5_direct_source_authorized(
            peer,
            false,
            &HashMap::new(),
            &HashMap::new(),
        ));
        assert!(gov5_direct_source_authorized(
            peer,
            true,
            &HashMap::new(),
            &HashMap::new(),
        ));
        assert!(gov5_direct_source_authorized(
            peer,
            false,
            &routed,
            &HashMap::new(),
        ));
        assert!(gov5_direct_source_authorized(
            peer,
            false,
            &HashMap::new(),
            &authenticated,
        ));
        assert!(!gov5_direct_source_authorized(
            other,
            false,
            &routed,
            &authenticated,
        ));
    }

    #[test]
    fn block_direct_digest_cache_reuses_arc_without_retaining_it() {
        let mut cache = BlockDirectDigestCache::default();
        let data = Arc::new(vec![0x42; 4096]);

        let first = cache.transfer_id(&data);
        let second = cache.transfer_id(&data);

        assert_eq!(first, second);
        assert_eq!(Arc::strong_count(&data), 1, "cache must retain only a Weak");
        let cached = cache
            .last
            .as_ref()
            .and_then(|(weak, _)| weak.upgrade())
            .expect("live Arc remains cache-addressable");
        assert!(Arc::ptr_eq(&cached, &data));

        let replacement = Arc::new(vec![0x24; 4096]);
        assert_ne!(cache.transfer_id(&replacement), first);
        let cached = cache
            .last
            .as_ref()
            .and_then(|(weak, _)| weak.upgrade())
            .expect("replacement Arc remains cache-addressable");
        assert!(Arc::ptr_eq(&cached, &replacement));
    }

    /// Creates a test handle with both normal and priority channels.
    /// Returns (handle, normal_rx, priority_rx).
    fn test_handle() -> (
        NetworkHandle,
        mpsc::Receiver<NetworkCommand>,
        mpsc::Receiver<NetworkCommand>,
    ) {
        let (tx, rx) = mpsc::channel(8);
        let (ptx, prx) = mpsc::channel(8);
        (NetworkHandle::new(tx, ptx), rx, prx)
    }

    #[test]
    fn test_handle_announce_block() {
        let (handle, _rx, mut prx) = test_handle();
        handle.announce_block(vec![1, 2, 3]).unwrap();
        match prx.try_recv().unwrap() {
            NetworkCommand::AnnounceBlock(data) => assert_eq!(data, vec![1, 2, 3]),
            other => panic!("expected AnnounceBlock, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_handle_cancel_gov5_block_fetch_uses_priority_lane() {
        let (handle, _rx, mut prx) = test_handle();
        let block_hash = B256::repeat_byte(0x42);

        handle
            .cancel_gov5_block_fetch_reliable(block_hash)
            .await
            .expect("fetch cancellation should queue");

        match prx.try_recv().expect("queued cancellation") {
            NetworkCommand::CancelGov5BlockFetch {
                block_hash: received,
            } => assert_eq!(received, block_hash),
            other => panic!("expected CancelGov5BlockFetch, got {other:?}"),
        }
    }

    /// A delivered hash is not asked for again, until its body is gone.
    #[tokio::test]
    async fn a_rearmed_gov5_fetch_is_no_longer_suppressed() {
        let (identity, _) = h2_v4_fixture_envelope();
        let (mut service, handle, ..) = h2_participant_service(identity, 0, HashMap::new());
        let block_hash = B256::repeat_byte(0x44);
        let delivered = |service: &mut NetworkService| {
            let notes = &mut service.recent_gov5_block_fulfilled;
            gov5_block_fulfilled_recently(notes, block_hash, Instant::now())
        };
        service.handle_command(NetworkCommand::CancelGov5BlockFetch { block_hash });
        assert!(delivered(&mut service));
        handle.rearm_gov5_block_fetch(block_hash).unwrap();
        let command = service.priority_rx.try_recv().unwrap();
        service.handle_command(command);
        assert!(!delivered(&mut service));
    }

    #[test]
    fn fulfilled_gov5_block_suppresses_reordered_request_until_expiry() {
        let block_hash = B256::repeat_byte(0x43);
        let started = Instant::now();
        let mut fulfilled = HashMap::new();
        remember_gov5_block_fulfilled(&mut fulfilled, block_hash, started);

        assert!(gov5_block_fulfilled_recently(
            &mut fulfilled,
            block_hash,
            started + Duration::from_secs(29)
        ));
        assert!(!gov5_block_fulfilled_recently(
            &mut fulfilled,
            block_hash,
            started + Duration::from_secs(31)
        ));
        assert!(!fulfilled.contains_key(&block_hash));
    }

    #[test]
    fn test_handle_dial() {
        let (handle, mut rx, _prx) = test_handle();
        let addr: Multiaddr = "/ip4/127.0.0.1/udp/9400/quic-v1".parse().unwrap();
        handle.dial(addr.clone()).unwrap();
        match rx.try_recv().unwrap() {
            NetworkCommand::Dial(a) => assert_eq!(a, addr),
            other => panic!("expected Dial, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_channel_closed_returns_error() {
        let (handle, _rx, prx) = test_handle();
        drop(prx);
        let result = handle.announce_block(vec![1]);
        assert!(matches!(result.unwrap_err(), NetworkError::ChannelClosed));
    }

    #[test]
    fn test_handle_channel_full_returns_error() {
        let (handle, _rx, mut prx) = test_handle();
        for _ in 0..8 {
            handle.announce_block(vec![1]).unwrap();
        }
        let result = handle.announce_block(vec![2]);
        assert!(matches!(result.unwrap_err(), NetworkError::ChannelFull));
        while prx.try_recv().is_ok() {}
    }

    #[tokio::test]
    async fn test_reliable_priority_send_waits_for_capacity() {
        let (tx, _rx) = mpsc::channel(1);
        let (ptx, mut prx) = mpsc::channel(1);
        let handle = NetworkHandle::new(tx, ptx);

        handle.announce_block(vec![1]).unwrap();

        let drain = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let first = prx.recv().await.expect("first queued command");
            let second = prx.recv().await.expect("reliable queued command");
            (first, second)
        });

        handle
            .announce_block_reliable(vec![2, 3, 4])
            .await
            .expect("reliable send should wait for capacity");

        let (first, second) = drain.await.expect("drain task");
        match first {
            NetworkCommand::AnnounceBlock(data) => assert_eq!(data, vec![1]),
            other => panic!("expected first AnnounceBlock, got {other:?}"),
        }
        match second {
            NetworkCommand::AnnounceBlock(data) => assert_eq!(data, vec![2, 3, 4]),
            other => panic!("expected second AnnounceBlock, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn reliable_send_reports_closed_channel_and_full_channel_timeout() {
        let (closed_tx, closed_rx) = mpsc::channel(1);
        drop(closed_rx);
        assert!(matches!(
            NetworkHandle::send_with_backpressure(
                &closed_tx,
                NetworkCommand::AnnounceBlock(vec![1]),
            )
            .await,
            Err(NetworkError::ChannelClosed)
        ));

        let (full_tx, _full_rx) = mpsc::channel(1);
        full_tx
            .try_send(NetworkCommand::AnnounceBlock(vec![0]))
            .unwrap();
        assert!(matches!(
            NetworkHandle::send_with_backpressure(
                &full_tx,
                NetworkCommand::AnnounceBlock(vec![1]),
            )
            .await,
            Err(NetworkError::ChannelFull)
        ));
    }

    #[test]
    fn register_peer_rejects_more_than_sixteen_addresses_without_enqueueing() {
        let (handle, mut rx, _prx) = test_handle();
        let addresses = (0..17)
            .map(|port| {
                format!("/ip4/127.0.0.1/udp/{}/quic-v1", 9400 + port)
                    .parse()
                    .unwrap()
            })
            .collect();

        let error = handle
            .register_peer(PeerId::random(), addresses, false)
            .expect_err("an unbounded peer address list must be rejected");

        assert!(matches!(error, NetworkError::Dial(message) if message.contains("max is 16")));
        assert!(
            rx.try_recv().is_err(),
            "rejected peer must not reach the service"
        );
    }

    #[test]
    fn test_handle_validator_peer_map() {
        let (handle, _rx, _prx) = test_handle();
        assert!(handle.validator_peer(0).is_none());

        let peer = PeerId::random();
        handle.validator_peer_map.write().unwrap().insert(0, peer);
        assert_eq!(handle.validator_peer(0), Some(peer));
        assert!(handle.validator_peer(1).is_none());
    }

    #[test]
    fn sync_request_window_enforces_limit_and_resets() {
        let started_at = Instant::now();
        let mut window = SyncRequestWindow::new(started_at);

        for _ in 0..MAX_SYNC_REQUESTS_UNTRUSTED {
            assert!(window.allow(started_at, MAX_SYNC_REQUESTS_UNTRUSTED));
        }
        assert!(!window.allow(started_at, MAX_SYNC_REQUESTS_UNTRUSTED));
        assert!(window.allow(started_at + SYNC_RATE_WINDOW, MAX_SYNC_REQUESTS_UNTRUSTED));
    }

    #[test]
    fn validator_sync_window_has_explicit_higher_allowance() {
        let now = Instant::now();
        let mut validator = SyncRequestWindow::new(now);
        let mut untrusted = SyncRequestWindow::new(now);

        for _ in 0..MAX_SYNC_REQUESTS_UNTRUSTED {
            assert!(validator.allow(now, MAX_SYNC_REQUESTS_VALIDATOR));
            assert!(untrusted.allow(now, MAX_SYNC_REQUESTS_UNTRUSTED));
        }
        assert!(validator.allow(now, MAX_SYNC_REQUESTS_VALIDATOR));
        assert!(!untrusted.allow(now, MAX_SYNC_REQUESTS_UNTRUSTED));
    }

    #[test]
    fn gov5_range_quota_matches_four_batch_burst_and_steady_refill() {
        let now = Instant::now();
        let mut quota = Gov5RangeQuota::new(now);

        for _ in 0..4 {
            assert!(quota.allow(now, 1024));
        }
        assert!(!quota.allow(now, 1));
        assert!(quota.allow(now + Duration::from_secs(1), 1024));
        assert!(!quota.allow(now + Duration::from_secs(1), 1));
    }

    /// A listed asker of 1,024 large blocks gets two an answer and asks on at
    /// once: every request is answered, in either version.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn short_range_answers_leave_the_rest_of_the_quota() {
        use crate::transport::N42BehaviourEvent;
        use futures::StreamExt;
        use libp2p::request_response::{Event, Message};
        use libp2p::swarm::SwarmEvent;

        let (identity, _) = h2_v4_fixture_envelope();
        let (mut service, _handle, _consensus_rx, _data_rx) =
            h2_participant_service(identity, 3, HashMap::new());
        let mut asker = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            crate::transport::TransportConfig::for_network_size(4),
            0,
            identity.genesis_hash,
        )
        .unwrap();
        let (peer, server) = (*asker.local_peer_id(), *service.swarm.local_peer_id());
        service.reconnection.register_peer(peer, Vec::new(), true);
        service.gov5_chain_authenticated_peers.insert(peer);
        let mut parent = B256::ZERO;
        let blocks: Vec<_> = (0..1024)
            .map(|number| {
                let (hash, block) = crate::gov5_rpc::tests::range_block(number, parent);
                parent = hash;
                block
            })
            .collect();
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(1023),
            move |number| Ok(blocks.get(number as usize).cloned()),
        );
        // One byte an answer: it ends after the two blocks that go whole.
        service.set_gov5_canonical_block_reader(reader.with_range_bytes(1));
        service
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let address = loop {
            if let SwarmEvent::NewListenAddr { address, .. } =
                service.swarm.select_next_some().await
            {
                break address;
            }
        };
        let service_task = tokio::spawn(service.run());
        asker.dial(address).unwrap();

        let ask = async {
            loop {
                if let SwarmEvent::ConnectionEstablished { .. } = asker.select_next_some().await {
                    break;
                }
            }
            for round in 0..12 {
                let (start, count) = (0, 1024);
                if round % 2 == 0 {
                    let (step, v1) = (1, &mut asker.behaviour_mut().gov5_bodies_by_range);
                    v1.send_request(&server, Gov5BodiesByRangeRequest { start, count, step });
                } else {
                    let request = RangeV2Request {
                        start,
                        count,
                        max_bytes: 0,
                        flags: 0,
                    };
                    let v2 = &mut asker.behaviour_mut().gov5_bodies_by_range_v2;
                    v2.send_request(&server, request);
                }
                let served = loop {
                    let SwarmEvent::Behaviour(event) = asker.select_next_some().await else {
                        continue;
                    };
                    match event {
                        N42BehaviourEvent::Gov5BodiesByRange(Event::Message {
                            message: Message::Response { response, .. },
                            ..
                        }) => match response {
                            Gov5BodiesByRangeResponse::Blocks(blocks) => break blocks.len(),
                            other => panic!("round {round}: {other:?}"),
                        },
                        N42BehaviourEvent::Gov5BodiesByRangeV2(Event::Message {
                            message: Message::Response { response, .. },
                            ..
                        }) => match response {
                            RangeV2Response::Reply(reply) if reply.error.is_none() => {
                                break reply.chunks.len();
                            }
                            other => panic!("round {round}: {other:?}"),
                        },
                        N42BehaviourEvent::Gov5BodiesByRange(Event::OutboundFailure {
                            error,
                            ..
                        })
                        | N42BehaviourEvent::Gov5BodiesByRangeV2(Event::OutboundFailure {
                            error,
                            ..
                        }) => panic!("round {round}: {error}"),
                        _ => {}
                    }
                };
                assert_eq!(served, 2, "round {round}");
            }
        };
        let done = tokio::time::timeout(Duration::from_secs(20), ask).await;
        service_task.abort();
        done.expect("twelve answers");
    }

    /// Requests under way hold all they ask for, so together they never take more
    /// than the quota has; the rest of each comes back once.
    #[test]
    fn ranges_under_way_hold_all_they_ask_for() {
        let now = Instant::now();
        let quota = Arc::new(Mutex::new(Gov5RangeQuota::new(now)));
        let take = |asked| RangeCharge::take(&quota, now, asked);
        let left = || quota.lock().unwrap().tokens;
        let mut held: Vec<_> = (0..4).map(|_| take(1024).unwrap()).collect();
        assert!(take(1).is_none(), "four times 1,024 are all there is");

        let sends = held.pop().unwrap();
        sends.note_sent(1);
        sends.note_sent(2);
        assert_eq!(left(), 0.0, "nothing back while it is under way");
        drop(sends);
        assert_eq!(left(), 1022.0);
        assert!(take(1023).is_none());
        held.iter().for_each(|charge| charge.note_sent(1024));
        drop(held);
        assert_eq!(left(), 1022.0, "what was sent stays taken");

        // One at least, and never more than the quota holds.
        let quota = Arc::new(Mutex::new(Gov5RangeQuota::new(now)));
        drop(RangeCharge::take(&quota, now, 1));
        assert_eq!(quota.lock().unwrap().tokens, 4095.0);
        let charge = RangeCharge::take(&quota, now, 1024);
        let later = now + Duration::from_secs(60);
        assert!(quota.lock().unwrap().allow(later, 1));
        drop(charge);
        assert_eq!(quota.lock().unwrap().tokens, 4096.0);
    }

    /// However a range answer ends, its peer's quota keeps the blocks that were
    /// sent or ready, one at least, over `/1` and `/2`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_quota_keeps_what_a_range_answer_sent() {
        use crate::gov5_rpc::{Gov5BodiesByRangeCodec, tests::range_block};
        use crate::sync_v11::{Gov5BodiesByRangeV2Codec, range_v2_response};
        use libp2p::request_response::Codec;

        let mut parent = B256::ZERO;
        let blocks: Vec<_> = (0..40)
            .map(|number| {
                let (hash, block) = range_block(number, parent);
                parent = hash;
                block
            })
            .collect();
        let head = |head: Result<u64, String>, missing: u64| {
            let blocks = blocks.clone();
            Gov5CanonicalBlockReader::new(
                move || head.clone(),
                move |number| match blocks.get(number as usize) {
                    Some(block) if number < missing => Ok(Some(block.clone())),
                    _ => Err("no such block".to_owned()),
                },
            )
        };
        let count = 1024;
        let quota = || Arc::new(Mutex::new(Gov5RangeQuota::new(Instant::now())));
        let taken = |quota: &Arc<Mutex<Gov5RangeQuota>>| 4096.0 - quota.lock().unwrap().tokens;
        let answer = |quota: &Arc<Mutex<Gov5RangeQuota>>, reader: Gov5CanonicalBlockReader, v2| {
            let now = quota.lock().unwrap().updated_at;
            let reader = reader.charged(RangeCharge::take(quota, now, count).unwrap());
            async move {
                let protocol = libp2p::StreamProtocol::new("/any");
                // Takes 300 kB; the short one breaks in the first part.
                let room = vec![0; if v2 > 1 { 9 } else { 300_000 }];
                let mut wire = futures::io::Cursor::new(room.into_boxed_slice());
                if v2 % 2 == 1 {
                    let request = RangeV2Request {
                        start: 0,
                        count,
                        max_bytes: 0,
                        flags: 0,
                    };
                    let response = range_v2_response(request, [0; 4], reader);
                    let mut codec = Gov5BodiesByRangeV2Codec;
                    codec.write_response(&protocol, &mut wire, response).await
                } else {
                    let response = Gov5BodiesByRangeResponse::Stream {
                        request: Gov5BodiesByRangeRequest {
                            start: 0,
                            count,
                            step: 1,
                        },
                        fork_digest: [0; 4],
                        reader,
                    };
                    let mut codec = Gov5BodiesByRangeCodec;
                    codec.write_response(&protocol, &mut wire, response).await
                }
            }
        };
        for v2 in [0, 1] {
            for (case, reader, kept) in [
                ("up to the head", head(Ok(39), 40), 40.0),
                ("cut", head(Ok(39), 40).with_range_bytes(1), 2.0),
                ("a read that fails", head(Ok(39), 0), 1.0),
                ("a later read that fails", head(Ok(39), 35), 32.0),
                ("no head", head(Err("none".to_owned()), 40), 1.0),
            ] {
                let quota = quota();
                answer(&quota, reader, v2).await.unwrap();
                assert_eq!(taken(&quota), kept, "{case}, version {}", v2 + 1);
            }
            let broken = quota();
            let written = answer(&broken, head(Ok(39), 40), v2 + 2).await;
            assert!(written.is_err());
            assert_eq!(taken(&broken), 32.0, "the part that was ready");
            let unwritten = quota();
            drop(answer(&unwritten, head(Ok(39), 40), v2));
            assert_eq!(taken(&unwritten), 1.0);

            // The stream goes while its part is read: all stays taken until the
            // read has ended, and then what it read.
            let (go, wait) = std::sync::mpsc::channel::<()>();
            let (wait, stored) = (Mutex::new(wait), blocks.clone());
            let slow = Gov5CanonicalBlockReader::new(
                || Ok(39),
                move |number| {
                    if number == 0 {
                        let _ = wait.lock().unwrap().recv();
                    }
                    Ok(stored.get(number as usize).cloned())
                },
            );
            let gone = quota();
            let stream = answer(&gone, slow, v2);
            let stream = tokio::time::timeout(Duration::from_millis(200), stream).await;
            assert!(stream.is_err());
            assert_eq!(taken(&gone), 1024.0);
            go.send(()).unwrap();
            let start = Instant::now();
            while taken(&gone) == 1024.0 && start.elapsed() < Duration::from_secs(5) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(taken(&gone), 32.0);
        }
    }

    #[test]
    fn test_handle_register_peer() {
        let (handle, mut rx, _prx) = test_handle();
        let peer = PeerId::random();
        let addr: Multiaddr = "/ip4/10.0.0.1/udp/9400/quic-v1".parse().unwrap();
        handle.register_peer(peer, vec![addr], true).unwrap();
        match rx.try_recv().unwrap() {
            NetworkCommand::RegisterPeer {
                peer_id,
                addrs,
                trusted,
            } => {
                assert_eq!(peer_id, peer);
                assert_eq!(addrs.len(), 1);
                assert!(trusted);
            }
            other => panic!("expected RegisterPeer, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_authenticate_validator_peer() {
        let (handle, mut rx, _prx) = test_handle();
        let peer = PeerId::random();
        handle.authenticate_validator_peer(peer, 7).unwrap();
        match rx.try_recv().unwrap() {
            NetworkCommand::AuthenticateValidatorPeer {
                peer_id,
                validator_index,
            } => {
                assert_eq!(peer_id, peer);
                assert_eq!(validator_index, 7);
            }
            other => panic!("expected AuthenticateValidatorPeer, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_replace_expected_validator_peers() {
        let (handle, mut rx, _prx) = test_handle();
        let peer = PeerId::random();
        let mut peers = HashMap::new();
        peers.insert(7, peer);
        handle
            .replace_expected_validator_peers(peers.clone())
            .unwrap();
        match rx.try_recv().unwrap() {
            NetworkCommand::ReplaceExpectedValidatorPeers { peers: received } => {
                assert_eq!(received, peers);
            }
            other => panic!("expected ReplaceExpectedValidatorPeers, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_request_sync() {
        let (handle, mut rx, _prx) = test_handle();
        let peer = PeerId::random();
        let request = BlockSyncRequest {
            from_view: 10,
            to_view: 20,
            local_committed_view: 5,
        };
        handle.request_sync(peer, request).unwrap();
        match rx.try_recv().unwrap() {
            NetworkCommand::RequestSync {
                peer: p,
                request: r,
            } => {
                assert_eq!(p, peer);
                assert_eq!(r.from_view, 10);
                assert_eq!(r.to_view, 20);
            }
            other => panic!("expected RequestSync, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_broadcast_blob_sidecar() {
        let (handle, mut rx, _prx) = test_handle();
        handle.broadcast_blob_sidecar(vec![0xDE, 0xAD]).unwrap();
        match rx.try_recv().unwrap() {
            NetworkCommand::BroadcastBlobSidecar(data) => assert_eq!(data, vec![0xDE, 0xAD]),
            other => panic!("expected BroadcastBlobSidecar, got {other:?}"),
        }
    }

    #[test]
    fn test_handle_clone_shares_peer_map() {
        let (handle1, _rx, _prx) = test_handle();
        let handle2 = handle1.clone();
        let peer = PeerId::random();
        handle1.validator_peer_map.write().unwrap().insert(42, peer);
        assert_eq!(handle2.validator_peer(42), Some(peer));
    }

    #[test]
    fn test_block_direct_uses_priority_channel() {
        let (handle, _rx, mut prx) = test_handle();
        let peer = PeerId::random();
        handle.send_block_direct(peer, vec![0x42]).unwrap();
        match prx.try_recv().unwrap() {
            NetworkCommand::SendBlockDirect { peer: p, data } => {
                assert_eq!(p, peer);
                assert_eq!(data.as_slice(), &[0x42]);
            }
            other => panic!("expected SendBlockDirect, got {other:?}"),
        }
    }

    #[test]
    fn test_recent_block_announcement_dedup_drops_only_repeats() {
        let mut dedup = RecentBlockAnnouncementDedup::default();
        assert!(!dedup.observe(b"block-a"));
        // Dropped for lack of room: the next copy is taken.
        dedup.forget(&keccak256(b"block-a"));
        assert!(dedup.order.is_empty());
        assert!(!dedup.observe(b"block-a"));
        assert!(dedup.observe(b"block-a"));
        assert!(!dedup.observe(b"block-b"));
        assert!(dedup.observe(b"block-b"));
    }

    #[test]
    fn recent_block_announcement_dedup_forgets_oldest_after_capacity() {
        let mut dedup = RecentBlockAnnouncementDedup::default();
        for index in 0_u32..RECENT_BLOCK_ANNOUNCEMENT_IDS_LIMIT as u32 {
            assert!(!dedup.observe(&index.to_be_bytes()));
        }
        let oldest = 0_u32.to_be_bytes();
        let newest = (RECENT_BLOCK_ANNOUNCEMENT_IDS_LIMIT as u32).to_be_bytes();

        assert!(!dedup.observe(&newest));
        assert!(!dedup.observe(&oldest), "evicted ids may be accepted again");
        assert_eq!(dedup.order.len(), RECENT_BLOCK_ANNOUNCEMENT_IDS_LIMIT);
        assert_eq!(dedup.ids.len(), RECENT_BLOCK_ANNOUNCEMENT_IDS_LIMIT);
    }

    #[test]
    fn gov5_block_fetch_uses_one_preferred_peer_per_attempt() {
        let preferred = PeerId::random();
        let advertised = PeerId::random();
        let rust_peer = PeerId::random();
        let connected = vec![preferred, advertised, rust_peer];

        let peers = gov5_block_fetch_fanout(preferred, Some(rust_peer), &[advertised], &connected);

        assert_eq!(peers, vec![preferred]);

        let rotated =
            gov5_block_fetch_fanout(preferred, Some(preferred), &[advertised], &connected);
        assert_eq!(rotated, vec![advertised]);
    }

    #[test]
    fn gov5_block_fetch_fanout_ignores_unconnected_preferred_peer() {
        let preferred = PeerId::random();
        let connected = vec![PeerId::random(), PeerId::random()];

        let peers = gov5_block_fetch_fanout(preferred, None, &[], &connected);

        assert!(!peers.contains(&preferred));
        assert_eq!(peers.len(), 1);
        assert!(connected.contains(&peers[0]));
    }

    #[test]
    fn gov5_block_fetch_fanout_uses_last_connected_peer_as_final_fallback() {
        let preferred = PeerId::random();
        let last = PeerId::random();
        let connected = vec![last];

        let peers = gov5_block_fetch_fanout(preferred, Some(last), &[], &connected);

        assert_eq!(peers, vec![last]);
    }

    /// A second request goes out when the first is stale, a third and a fourth
    /// when all are silent, a fifth never; one at once when another has failed.
    #[test]
    fn a_silent_gov5_block_fetch_lets_one_more_out() {
        let (stale, silent) = (
            Some(GOV5_BLOCK_REQUEST_STALE_AFTER),
            Some(GOV5_BLOCK_REQUESTS_SILENT_AFTER),
        );
        assert!(one_more_gov5_block_fetch(0, Some(Duration::ZERO)));
        assert!(!one_more_gov5_block_fetch(1, Some(Duration::ZERO)));
        assert!(one_more_gov5_block_fetch(1, stale));
        for open in [2, 3] {
            assert!(!one_more_gov5_block_fetch(open, stale));
            assert!(one_more_gov5_block_fetch(open, silent));
            assert!(one_more_gov5_block_fetch(open, None));
        }
        assert!(!one_more_gov5_block_fetch(4, silent));
        assert!(!one_more_gov5_block_fetch(4, None));
    }

    /// Four unlisted peers with two ranges each leave a member its own two.
    #[test]
    fn a_member_has_its_range_streams_whatever_others_have() {
        let others: [_; 4] = std::array::from_fn(|_| PeerId::random());
        let (member, unlisted) = (PeerId::random(), PeerId::random());
        let mut pending = [others, others].concat();
        let free = |pending: &[PeerId], peer| {
            range_stream_slot_free(pending.iter(), peer, |peer| *peer == member)
        };
        assert!(!free(&pending, &unlisted));
        assert!(free(&pending, &member));
        pending.push(member);
        assert!(free(&pending, &member));
        pending.push(member);
        assert!(!free(&pending, &member));
        // What a member has takes nothing from the others.
        pending.drain(..2);
        assert!(free(&pending, &unlisted));
    }

    #[test]
    fn fulfilled_gov5_block_cache_prunes_expired_entries_when_full() {
        let now = Instant::now();
        let expired = B256::repeat_byte(0x61);
        let retained = B256::repeat_byte(0x62);
        let mut fulfilled = HashMap::with_capacity(MAX_RECENT_GOV5_BLOCK_REQUESTS);
        fulfilled.insert(expired, now - GOV5_BLOCK_FULFILLED_RETENTION);
        for index in 1_u64..MAX_RECENT_GOV5_BLOCK_REQUESTS as u64 {
            let mut bytes = [0; 32];
            bytes[24..].copy_from_slice(&index.to_be_bytes());
            fulfilled.insert(B256::from(bytes), now - Duration::from_secs(1));
        }
        fulfilled.insert(retained, now);

        remember_gov5_block_fulfilled(&mut fulfilled, B256::repeat_byte(0x63), now);

        assert_eq!(fulfilled.len(), MAX_RECENT_GOV5_BLOCK_REQUESTS);
        assert!(!fulfilled.contains_key(&expired));
        assert!(fulfilled.contains_key(&retained));
        assert!(fulfilled.contains_key(&B256::repeat_byte(0x63)));
    }

    #[test]
    fn h2_participant_block_lifecycle_uses_consensus_lane() {
        let source = PeerId::random();
        let block_hash = B256::repeat_byte(0x42);
        let events = [
            NetworkEvent::Gov5Block {
                source,
                rlp: vec![0xc0_u8].into(),
            },
            NetworkEvent::Gov5BlockFetched {
                source,
                requested_hash: block_hash,
                rlp: vec![0xc0_u8].into(),
            },
            NetworkEvent::Gov5BlockFetchFailed {
                source,
                block_hash,
                error: "deadline".to_owned(),
                permanent: false,
                wrong_body: false,
            },
        ];

        for event in &events {
            assert!(
                event_uses_consensus_lane(event, true),
                "participant execution event must not be starved in the data lane: {event:?}"
            );
            assert!(
                !event_uses_consensus_lane(event, false),
                "observer block handling must remain isolated from the consensus lane: {event:?}"
            );
        }
    }

    /// A reply with a CommitQC that this node asked for is not lost silently.
    #[test]
    fn an_asked_commit_carries_a_certificate() {
        let event = NetworkEvent::Gov5CommitQcResponse {
            source: PeerId::random(),
            request: CommitQcRequest {
                number: 0,
                hash: B256::ZERO,
            },
            outcome: Gov5CommitQcOutcome::Failed {
                error: String::new(),
                unsupported: false,
            },
        };
        assert!(event_carries_certificates(&event));
        assert!(event_uses_data_backlog(&event));
    }

    #[test]
    fn test_claimed_validator_index_parses_expected_format() {
        assert_eq!(claimed_validator_index("n42/1.0.0/v7"), Some(7));
        assert_eq!(claimed_validator_index("n42/1.0.0"), None);
        assert_eq!(claimed_validator_index("n42/1.0.0/vbad"), None);
    }

    #[test]
    fn test_deterministic_validator_peer_id_is_stable() {
        let peer_id = deterministic_validator_peer_id(3).expect("deterministic peer id");
        assert_eq!(
            deterministic_validator_peer_id(3).expect("repeat derivation"),
            peer_id
        );
        assert_ne!(
            deterministic_validator_peer_id(4).expect("different validator"),
            peer_id
        );
    }

    #[test]
    fn test_expected_peer_id_for_validator_uses_explicit_binding() {
        let peer_id = PeerId::random();
        let mut expected = HashMap::new();
        expected.insert(7, peer_id);

        assert_eq!(
            expected_peer_id_for_validator(&expected, 7, false).unwrap(),
            peer_id
        );
    }

    #[test]
    fn test_validator_index_for_expected_peer_requires_exact_noise_identity() {
        let expected_peer = PeerId::random();
        let mut expected = HashMap::new();
        expected.insert(7, expected_peer);

        assert_eq!(
            validator_index_for_expected_peer(&expected, expected_peer),
            Some(7)
        );
        assert_eq!(
            validator_index_for_expected_peer(&expected, PeerId::random()),
            None
        );
    }

    #[test]
    fn test_expected_peer_id_for_validator_respects_strict_policy() {
        let error = expected_peer_id_for_validator(&HashMap::new(), 3, false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no configured expected peer id for validator index 3")
        );
    }

    #[test]
    fn test_expected_peer_id_for_validator_can_use_deterministic_fallback() {
        assert_eq!(
            expected_peer_id_for_validator(&HashMap::new(), 3, true).unwrap(),
            deterministic_validator_peer_id(3).unwrap()
        );
    }

    #[test]
    fn test_push_bounded_backlog_drops_newest_when_full() {
        let mut queue = VecDeque::from([1, 2]);

        push_bounded_backlog(&mut queue, 2, 3, "test");

        assert_eq!(queue, VecDeque::from([1, 2]));
    }

    /// What one identify-private scenario observed.
    struct IdentifyPrivateOutcome {
        /// B's two listen addresses; A is configured with `listen[0]` only.
        listen: [Multiaddr; 2],
        /// The listen addresses B announced to A via identify.
        announced: Vec<Multiaddr>,
        /// The addresses A's reconnection manager held for B after identify.
        reconnect_addrs: Vec<Multiaddr>,
        /// B's local address of every inbound connection attempt from A after
        /// identify, across the request-response redial and the forced
        /// reconnect.
        redialed: HashSet<Multiaddr>,
    }

    /// Node A (a `NetworkService`) and node B (a bare swarm listening on two
    /// QUIC addresses). A is configured with B's first address only. After
    /// identify, B drops the connection twice: first A redials through a
    /// request-response send by peer id, then through a forced reconnect.
    async fn identify_private_scenario(a_private: bool, b_private: bool) -> IdentifyPrivateOutcome {
        use crate::transport::{
            N42BehaviourEvent, TransportConfig, build_swarm_with_validator_index,
            deterministic_validator_keypair,
        };
        use futures::StreamExt;
        use libp2p::{core::ConnectedPoint, swarm::SwarmEvent};

        let strip_p2p = |addr: &Multiaddr| {
            addr.iter()
                .filter(|p| !matches!(p, libp2p::multiaddr::Protocol::P2p(_)))
                .collect::<Multiaddr>()
        };
        let config = |private: bool| TransportConfig {
            identify_private: private,
            ..TransportConfig::for_network_size(2)
        };

        let mut b = build_swarm_with_validator_index(
            deterministic_validator_keypair(1).unwrap(),
            config(b_private),
            Some(1),
            B256::ZERO,
        )
        .unwrap();
        let b_peer = *b.local_peer_id();
        b.listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        b.listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let mut listen = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while listen.len() < 2 {
                if let SwarmEvent::NewListenAddr { address, .. } = b.select_next_some().await {
                    listen.push(address);
                }
            }
        })
        .await
        .expect("B listens on two addresses");
        let listen: [Multiaddr; 2] = listen.try_into().unwrap();

        let a_swarm = build_swarm_with_validator_index(
            deterministic_validator_keypair(0).unwrap(),
            config(a_private),
            Some(0),
            B256::ZERO,
        )
        .unwrap();
        let (mut a, _handle, _consensus_rx, _data_rx) = NetworkService::new(a_swarm).unwrap();
        a.set_identify_private(a_private);
        let a_peer = *a.swarm.local_peer_id();

        // The static peer list: B's first address only.
        let static_addr = listen[0].clone().with_p2p(b_peer).unwrap();
        a.handle_command(NetworkCommand::RegisterPeer {
            peer_id: b_peer,
            addrs: vec![static_addr],
            trusted: true,
        });
        a.reconnection.retry_now_for_test(&b_peer);
        a.reconnect_due_peers();

        let mut announced = None;
        let mut redialed = HashSet::new();
        let mut recording = false;
        // 0: wait for identify; 1: wait for the request-response redial;
        // 2: wait for the forced reconnect.
        let mut phase = 0;
        let mut disconnect_pending = false;
        let mut reconnect_addrs = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while phase < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "scenario stalled in phase {phase}"
            );
            tokio::select! {
                event = a.swarm.select_next_some() => {
                    if let SwarmEvent::Behaviour(N42BehaviourEvent::Identify(
                        libp2p::identify::Event::Received { peer_id, info, .. },
                    )) = &event
                        && *peer_id == b_peer
                        && announced.is_none()
                    {
                        announced = Some(info.listen_addrs.clone());
                    }
                    let established = matches!(
                        &event,
                        SwarmEvent::ConnectionEstablished { peer_id, .. } if *peer_id == b_peer
                    );
                    let closed = matches!(
                        &event,
                        SwarmEvent::ConnectionClosed { peer_id, num_established: 0, .. }
                            if *peer_id == b_peer
                    );
                    a.handle_swarm_event(event);
                    if closed && disconnect_pending {
                        disconnect_pending = false;
                        match phase {
                            1 => {
                                // Dial by peer id through the behaviours.
                                a.swarm.behaviour_mut().tx_forward.send_request(
                                    &b_peer,
                                    crate::tx_forward::TxForwardRequest { txs: Vec::new() },
                                );
                            }
                            2 => {
                                a.reconnection.retry_now_for_test(&b_peer);
                                a.reconnect_due_peers();
                            }
                            _ => unreachable!(),
                        }
                    } else if established && recording && !disconnect_pending {
                        phase += 1;
                        if phase < 3 {
                            disconnect_pending = true;
                        }
                    }
                }
                event = b.select_next_some() => match event {
                    SwarmEvent::IncomingConnection { local_addr, .. } if recording => {
                        redialed.insert(strip_p2p(&local_addr));
                    }
                    SwarmEvent::ConnectionEstablished {
                        peer_id,
                        endpoint: ConnectedPoint::Listener { local_addr, .. },
                        ..
                    } if peer_id == a_peer && recording => {
                        redialed.insert(strip_p2p(&local_addr));
                    }
                    _ => {}
                },
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            if phase == 0 && announced.is_some() {
                // Identify has been handled: snapshot what reconnect would use,
                // then force the first redial.
                reconnect_addrs = a
                    .reconnection
                    .addrs_for_test(&b_peer)
                    .unwrap_or_default()
                    .to_vec();
                recording = true;
                phase = 1;
                disconnect_pending = true;
            }
            if disconnect_pending && b.is_connected(&a_peer) {
                let _ = b.disconnect_peer_id(a_peer);
            }
        }

        IdentifyPrivateOutcome {
            listen,
            announced: announced.unwrap().iter().map(strip_p2p).collect(),
            reconnect_addrs: reconnect_addrs.iter().map(strip_p2p).collect(),
            redialed,
        }
    }

    /// `N42_H2_IDENTIFY_PRIVATE` on both nodes: B announces no listen
    /// addresses, and every redial by A goes to the configured address only.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identify_private_dials_only_static_addresses() {
        let outcome = identify_private_scenario(true, true).await;
        assert!(
            outcome.announced.is_empty(),
            "announced {:?}",
            outcome.announced
        );
        assert_eq!(
            outcome.redialed,
            HashSet::from([outcome.listen[0].clone()]),
            "A dialed a non-static address of B"
        );
        assert_eq!(outcome.reconnect_addrs, vec![outcome.listen[0].clone()]);
    }

    /// Only A runs private: B still announces both listen addresses, and A
    /// ignores them, redialing the configured address only.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identify_private_ignores_announced_addresses() {
        let outcome = identify_private_scenario(true, false).await;
        assert!(
            outcome.announced.contains(&outcome.listen[1]),
            "B should announce its second address, got {:?}",
            outcome.announced
        );
        assert_eq!(
            outcome.redialed,
            HashSet::from([outcome.listen[0].clone()]),
            "A dialed a non-static address of B"
        );
        assert_eq!(outcome.reconnect_addrs, vec![outcome.listen[0].clone()]);
    }

    /// Default (off): identify announces both addresses and the reconnection
    /// manager adopts them, as before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identify_default_still_learns_announced_addresses() {
        let outcome = identify_private_scenario(false, false).await;
        for addr in &outcome.listen {
            assert!(
                outcome.announced.contains(addr),
                "B should announce {addr}, got {:?}",
                outcome.announced
            );
        }
        assert_eq!(outcome.reconnect_addrs, outcome.announced);
        assert!(
            outcome
                .redialed
                .iter()
                .all(|addr| outcome.listen.contains(addr))
        );
    }
}

/// V14-1 over a real libp2p connection: two Profile-1 participant services.
#[cfg(test)]
mod view_report_tests {
    use super::*;

    fn participant(
        genesis: B256,
    ) -> (
        NetworkService,
        NetworkHandle,
        mpsc::Receiver<NetworkEvent>,
        PeerId,
    ) {
        let mut config = crate::transport::TransportConfig::for_network_size(4);
        config.profile1_max_block_bytes = Some(64 << 20);
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            config,
            0,
            genesis,
        )
        .unwrap();
        let peer = *swarm.local_peer_id();
        let (service, handle, _consensus_rx, data_rx) = NetworkService::new_profile1_participant(
            swarm,
            HashMap::new(),
            false,
            1143,
            genesis,
            64 << 20,
        )
        .unwrap();
        (service, handle, data_rx, peer)
    }

    /// The marks of a ticket go behind the events that wait in the backlogs, also
    /// when a channel has room again, and tell of one that found no room.
    #[tokio::test]
    async fn the_marks_of_a_ticket_come_after_the_backlog() {
        let (mut service, _handle, mut data_rx, _peer) = participant(B256::repeat_byte(0x5A));
        let reply = |view| NetworkEvent::ViewCertResponse {
            peer: PeerId::random(),
            view,
            outcome: Err(String::new()),
        };
        let fill = service.event_tx.clone();
        while fill
            .try_send(NetworkEvent::PeerConnected(PeerId::random()))
            .is_ok()
        {}
        service.emit_event(reply(1));
        assert_eq!(service.pending_data_events.len(), 1);
        data_rx.recv().await.unwrap();
        service.arrivals.mark(1);
        service.answer_tickets();
        assert!(matches!(
            service.pending_data_events.back(),
            Some(NetworkEvent::ArrivalsHandedUp {
                ticket: 1,
                data: true,
                all_checked: true,
                own_checked: true,
            })
        ));
        fill.try_send(NetworkEvent::PeerConnected(PeerId::random()))
            .expect("there was room, and the mark did not take it");

        let more =
            MAX_PENDING_DATA_EVENTS + BACKLOG_KEPT_PLACES - service.pending_data_events.len();
        for _ in 0..=more {
            service.emit_event(reply(2));
        }
        service.arrivals.mark(2);
        service.answer_tickets();
        assert!(matches!(
            service.pending_data_events.back(),
            Some(NetworkEvent::ArrivalsHandedUp {
                ticket: 2,
                all_checked: false,
                ..
            })
        ));
    }

    /// A service whose consensus channel has no room left.
    fn with_full_channel() -> (NetworkService, mpsc::Receiver<NetworkEvent>) {
        let mut service = participant(B256::repeat_byte(0x5A)).0;
        let (consensus_tx, consensus_rx) = mpsc::channel(1);
        service.consensus_event_tx = consensus_tx;
        service.emit_event(NetworkEvent::OwnSignedView {
            view: 1,
            new_view: 0,
        });
        assert!(service.pending_reliable_events.is_empty());
        (service, consensus_rx)
    }

    /// While the engine abstains, a checked message that leads further than all
    /// before has a place though its peer has used its own up. One that leads no
    /// further is let go, and nothing waits for it.
    #[tokio::test]
    async fn a_certificate_that_leads_further_always_has_a_place() {
        use crate::h2_wire::{H2QuorumCertificate, H2Timeout};
        use crate::message_checks::{Checked, EngineMarks, MessageVerifier, QueueCaps};

        struct Good;
        impl MessageVerifier for Good {
            fn sender(&self, _: &H2V4Envelope) -> Checked {
                Checked::Good
            }
            fn certificates(&self, _: &H2V4Envelope) -> Checked {
                Checked::Good
            }
        }
        let timeout = |view, high| {
            H2Message::Timeout(H2Timeout {
                view,
                high_qc: H2QuorumCertificate {
                    view: high,
                    block_hash: B256::ZERO,
                    aggregate_signature: vec![1; 96],
                    signers_bitmap: vec![0b1110],
                },
                sender: 1,
                signature: n42_primitives::BlsSecretKey::key_gen(&[7; 32])
                    .unwrap()
                    .sign(b"any"),
                high_tc: Default::default(),
            })
        };
        let (mut service, _consensus_rx) = with_full_channel();
        let marks = Arc::new(EngineMarks::default());
        marks.set_abstaining(Some(0));
        service
            .check_messages(Arc::new(Good), marks, [], QueueCaps::default())
            .unwrap();
        let peer = PeerId::random();
        let other = |service: &mut NetworkService| {
            let message = Box::new(timeout(1, 0));
            let source = peer;
            service.try_emit(NetworkEvent::Gov5H2Message { source, message }, false)
        };
        while other(&mut service) == Backlogged::Kept {}
        let waiting = service.pending_reliable_events.len();
        for (view, high, places) in [(40, 39, 1), (50, 30, 1), (900, 45, 2), (901, 44, 2)] {
            assert!(
                service
                    .queue_direct_check(peer, timeout(view, high))
                    .is_none()
            );
            let (work, found) = checks::finished(&mut service.message_checks).await;
            service.finish_check(work, found);
            let now = service.pending_reliable_events.len();
            assert_eq!(now, waiting + places, "view {view}");
        }
        service.arrivals.mark(1);
        service.answer_tickets();
        assert!(matches!(
            service.pending_reliable_events.back(),
            Some(NetworkEvent::ArrivalsHandedUp {
                all_checked: true,
                ..
            })
        ));
    }

    /// An announcement that found no room is not noted as seen: the copy of
    /// another peer is taken.
    #[tokio::test]
    async fn an_announcement_that_was_dropped_is_no_repeat() {
        let (mut service, _consensus_rx) = with_full_channel();
        let block = |source, data: &[u8]| NetworkEvent::BlockAnnouncement {
            source,
            data: data.to_vec().into(),
        };
        let first = PeerId::random();
        let mut kept = 0;
        while service.try_emit(block(first, b"other"), false) == Backlogged::Kept {
            kept += 1;
        }
        assert_eq!(kept, lane_blocks::PER_PEER.0);
        assert!(!service.observe_block_announcement(b"block", "test"));
        service.emit_event(block(first, b"block"));
        assert!(!service.observe_block_announcement(b"block", "test"));
        service.emit_event(block(PeerId::random(), b"block"));
        assert!(service.observe_block_announcement(b"block", "test"));
    }

    /// A peer that fills the backlog, by blocks or by replies, takes no place of
    /// another. What it sends beyond its own places is not told of as lost; what a
    /// peer with places left sends is, when there is no room at all.
    #[test]
    fn a_full_backlog_keeps_places_for_every_peer() {
        let (flooder, honest) = (PeerId::random(), PeerId::random());
        let reply = |peer| NetworkEvent::ViewCertResponse {
            peer,
            view: 1,
            outcome: Err(String::new()),
        };
        let blocks = |source| {
            [
                NetworkEvent::Gov5Block {
                    source,
                    rlp: Vec::<u8>::new().into(),
                },
                NetworkEvent::Gov5BlockFetched {
                    source,
                    requested_hash: B256::ZERO,
                    rlp: Vec::<u8>::new().into(),
                },
                NetworkEvent::BlockAnnouncement {
                    source,
                    data: Vec::<u8>::new().into(),
                },
            ]
        };
        let other = |peer| NetworkEvent::Gov5PeerStatus { peer, height: 1 };
        let mut queue = VecDeque::new();
        let mut push = |event| {
            let needed = matches!(event, NetworkEvent::OwnSignedView { .. });
            push_event_backlog(&mut queue, 300, event, needed, "test")
        };
        for _ in 0..100 {
            for block in blocks(flooder) {
                assert_eq!(push(block), Backlogged::Kept);
            }
        }
        for block in blocks(flooder) {
            assert_eq!(push(block), Backlogged::Dropped);
        }
        assert_eq!(push(other(honest)), Backlogged::Dropped);
        for block in blocks(honest) {
            assert_eq!(push(block), Backlogged::Kept);
        }
        for _ in 0..BACKLOG_PLACES_PER_PEER {
            assert_eq!(push(reply(honest)), Backlogged::Kept);
        }
        assert_eq!(push(reply(honest)), Backlogged::Dropped);
        let own = || NetworkEvent::OwnSignedView {
            view: 1,
            new_view: 0,
        };
        assert_eq!(push(own()), Backlogged::Kept);
        while push(reply(PeerId::random())) == Backlogged::Kept {}
        for block in blocks(PeerId::random()) {
            assert_eq!(push(block), Backlogged::Lost);
        }
        assert_eq!(push(own()), Backlogged::Lost);
        for block in blocks(flooder) {
            assert_eq!(push(block), Backlogged::Dropped);
        }
        assert_eq!(queue.len(), 300 + BACKLOG_KEPT_PLACES);
    }

    /// A full event channel keeps view-report requests and replies in the
    /// bounded data backlog (delivered as the node drains the channel)
    /// instead of dropping them.
    #[tokio::test]
    async fn view_report_events_wait_in_the_backlog_when_the_event_channel_is_full() {
        // The receiver stays alive: the channel is full, not closed.
        let (mut service, _handle, _data_rx, _peer) = participant(B256::repeat_byte(0x5A));
        let filler = service.event_tx.clone();
        let mut filled = 0usize;
        while filler
            .try_send(NetworkEvent::PeerConnected(PeerId::random()))
            .is_ok()
        {
            filled += 1;
        }
        assert!(filled > 0);
        let peer = PeerId::random();
        service.emit_event(NetworkEvent::ViewReportResponse {
            peer,
            nonce: B256::repeat_byte(1),
            outcome: Ok(vec![1]),
        });
        service.emit_event(NetworkEvent::ViewReportRequest {
            peer,
            request_id: 3,
            nonce: B256::repeat_byte(2),
        });
        assert_eq!(service.pending_data_events.len(), 2, "kept, not dropped");
        assert!(matches!(
            service.pending_data_events.front(),
            Some(NetworkEvent::ViewReportResponse { .. })
        ));
        assert!(matches!(
            service.pending_data_events.back(),
            Some(NetworkEvent::ViewReportRequest { request_id: 3, .. })
        ));
    }
    #[tokio::test]
    async fn view_cert_serves_any_connected_peer_once_per_second() {
        use crate::view_cert::{ViewCertBody, ViewCertResponse};
        let genesis = B256::repeat_byte(0x43);
        let member_key = libp2p::identity::Keypair::generate_ed25519();
        let member_peer = member_key.public().to_peer_id();
        let build = |key: libp2p::identity::Keypair, expected: HashMap<u32, PeerId>| {
            let mut config = crate::transport::TransportConfig::for_network_size(4);
            config.profile1_max_block_bytes = Some(64 << 20);
            let swarm =
                crate::transport::build_interop_participant_swarm(key, config, 0, genesis).unwrap();
            let peer = *swarm.local_peer_id();
            let (service, handle, _consensus_rx, data_rx) =
                NetworkService::new_profile1_participant(
                    swarm, expected, false, 1143, genesis, 64 << 20,
                )
                .unwrap();
            (service, handle, data_rx, peer)
        };
        let (mut server, server_handle, mut server_rx, server_peer) = build(
            libp2p::identity::Keypair::generate_ed25519(),
            HashMap::from([(1, member_peer)]),
        );
        let (member, member_handle, mut member_rx, _) = build(member_key, HashMap::new());
        let (stranger, stranger_handle, mut stranger_rx, stranger_peer) = build(
            libp2p::identity::Keypair::generate_ed25519(),
            HashMap::new(),
        );
        server
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    server.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready");
        let tasks = [
            tokio::spawn(server.run()),
            tokio::spawn(member.run()),
            tokio::spawn(stranger.run()),
        ];
        member_handle.dial(addr.clone()).unwrap();
        stranger_handle.dial(addr).unwrap();

        let body = ViewCertBody {
            kind: 3,
            changes_hash: B256::ZERO,
            cert: vec![0x5A; 300],
        };
        // The member asks until the connection is up and it is answered.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut tick = tokio::time::interval(Duration::from_millis(1100));
        let reply = loop {
            tokio::select! {
                _ = tick.tick() => {
                    assert!(tokio::time::Instant::now() < deadline, "no view cert exchange");
                    member_handle.request_view_cert(server_peer, 16).unwrap();
                }
                Some(event) = server_rx.recv() => {
                    if let NetworkEvent::ViewCertRequest { request_id, view, peer } = event {
                        assert_eq!((peer, view), (member_peer, 16), "only the member is handed up");
                        server_handle
                            .respond_view_cert(request_id, ViewCertResponse::Cert(body.clone()))
                            .unwrap();
                    }
                }
                Some(event) = member_rx.recv() => {
                    if let NetworkEvent::ViewCertResponse { peer, view: 16, outcome: Ok(reply) } = event {
                        assert_eq!(peer, server_peer);
                        break reply;
                    }
                }
            }
        };
        assert_eq!(reply, ViewCertResponse::Cert(body.clone()));

        // Within the second the member is not answered; the unmapped peer
        // is, on its own per-peer allowance.
        member_handle.request_view_cert(server_peer, 17).unwrap();
        stranger_handle.request_view_cert(server_peer, 18).unwrap();
        let mut member_outcome = None;
        let mut stranger_outcome = None;
        tokio::time::timeout(Duration::from_secs(15), async {
            while member_outcome.is_none() || stranger_outcome.is_none() {
                tokio::select! {
                    Some(event) = server_rx.recv() => {
                        if let NetworkEvent::ViewCertRequest { request_id, view, peer } = event {
                            assert_eq!(
                                (peer, view),
                                (stranger_peer, 18),
                                "the rate-limited member is not handed up"
                            );
                            server_handle
                                .respond_view_cert(request_id, ViewCertResponse::Cert(body.clone()))
                                .unwrap();
                        }
                    }
                    Some(event) = member_rx.recv() => {
                        if let NetworkEvent::ViewCertResponse { view: 17, outcome, .. } = event {
                            member_outcome = Some(outcome);
                        }
                    }
                    Some(event) = stranger_rx.recv() => {
                        if let NetworkEvent::ViewCertResponse { view: 18, outcome, .. } = event {
                            stranger_outcome = Some(outcome);
                        }
                    }
                }
            }
        })
        .await
        .expect("both hear an outcome");
        assert!(member_outcome.unwrap().is_err(), "rate limited: no reply");
        assert_eq!(
            stranger_outcome
                .unwrap()
                .expect("an unmapped connected peer is served"),
            ViewCertResponse::Cert(body)
        );
        for task in tasks {
            task.abort();
        }
    }

    /// A profile-1 participant of chain 94 at the V13 genesis, with both
    /// event lanes.
    fn chain94_participant(
        identity: H2V4ChainIdentity,
        index: u32,
    ) -> (
        NetworkService,
        NetworkHandle,
        mpsc::Receiver<NetworkEvent>,
        mpsc::Receiver<NetworkEvent>,
        PeerId,
    ) {
        let mut config = crate::transport::TransportConfig::for_network_size(4);
        config.profile1_max_block_bytes = Some(64 << 20);
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            config,
            index,
            identity.genesis_hash,
        )
        .unwrap();
        let peer = *swarm.local_peer_id();
        let (service, handle, consensus_rx, data_rx) = NetworkService::new_profile1_participant(
            swarm,
            HashMap::new(),
            false,
            identity.chain_id,
            identity.genesis_hash,
            64 << 20,
        )
        .unwrap();
        (service, handle, consensus_rx, data_rx, peer)
    }

    /// AM42 transport, amended 2026-12-08 (n42-52): delivery over rpc never
    /// suppresses gossip forwarding. Three nodes in a line A - B - C: A sends
    /// its Timeout to B over `/rpc/consensus_msg/1`, B hands it up, then A
    /// publishes the same Timeout on gossip. B still validates and forwards
    /// the gossip copy, and C, connected to B only, receives it.
    #[tokio::test]
    async fn rpc_delivery_does_not_suppress_gossip_forwarding_in_a_line() {
        let v13: serde_json::Value =
            serde_json::from_slice(include_bytes!("../testdata/am42/consensus_msg.json")).unwrap();
        let hex_of = |v: &serde_json::Value| {
            hex::decode(v.as_str().unwrap().trim_start_matches("0x")).unwrap()
        };
        let identity = H2V4ChainIdentity {
            chain_id: v13["chainId"].as_u64().unwrap(),
            genesis_hash: B256::from_slice(&hex_of(&v13["genesisHash"])),
        };
        let timeout_bytes = hex_of(&v13["messages"]["timeout"]["envelope"]);
        let timeout = crate::h2_v4::decode_envelope(&timeout_bytes, identity).unwrap();
        let sender_key: [u8; 48] = hex_of(&v13["sender"]["blsPublicKey"]).try_into().unwrap();
        let keys: Vec<n42_primitives::BlsPublicKey> = (0..4u8)
            .map(|i| {
                if i == 1 {
                    n42_primitives::BlsPublicKey::from_bytes(&sender_key).unwrap()
                } else {
                    n42_primitives::BlsSecretKey::key_gen(&[0x40 + i; 32])
                        .unwrap()
                        .public_key()
                }
            })
            .collect();

        let (a, a_handle, _a_rx, _a_data, _) = chain94_participant(identity, 1);
        let (mut b, b_handle, mut b_rx, _b_data, b_peer) = chain94_participant(identity, 2);
        let (c, c_handle, mut c_rx, _c_data, _) = chain94_participant(identity, 3);
        b_handle.set_consensus_msg_base_eff(Duration::from_secs(12));
        b_handle.set_consensus_msg_keys(keys);
        b.listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let b_addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } = b.swarm.select_next_some().await
                {
                    break address.with(libp2p::multiaddr::Protocol::P2p(b_peer));
                }
            }
        })
        .await
        .expect("B listens");
        let tasks = [
            tokio::spawn(a.run()),
            tokio::spawn(b.run()),
            tokio::spawn(c.run()),
        ];
        a_handle.dial(b_addr.clone()).unwrap();
        c_handle.dial(b_addr).unwrap();

        // Warm-up: distinct Timeouts from A until one reaches C through B,
        // so the A - B - C gossip path is up.
        let warm_up = |view: u64| {
            let mut envelope = timeout.clone();
            if let crate::h2_wire::H2Message::Timeout(t) = &mut envelope.message {
                t.view = view;
            }
            envelope
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        let mut view = 1_000u64;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    assert!(tokio::time::Instant::now() < deadline, "no gossip path A - B - C");
                    view += 1;
                    let _ = a_handle.broadcast_h2_v4(warm_up(view));
                }
                Some(event) = c_rx.recv() => {
                    if matches!(event, NetworkEvent::Gov5H2Message { .. } | NetworkEvent::H2V4Message { .. }) {
                        break;
                    }
                }
            }
        }
        while c_rx.try_recv().is_ok() {}

        // 1. Over rpc to B (A is connected to B only); B hands it up. The
        // swarms are unbound (no `p2p_peer_id` bindings, no peer
        // authenticated as a validator), as in mixed gov5/rs Profile-1
        // runs: the sender must still reach B. Repeated until B has it.
        let delivered = tokio::time::timeout(Duration::from_secs(15), async {
            let mut resend = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = resend.tick() => {
                        a_handle.send_consensus_msg(timeout.clone()).unwrap();
                    }
                    event = b_rx.recv() => {
                        if let NetworkEvent::ConsensusMsgTimeout {
                            envelope,
                            verified_key,
                            ..
                        } = event.expect("B's event lane stays open")
                        {
                            break (envelope, verified_key);
                        }
                    }
                }
            }
        })
        .await
        .expect("B takes the Timeout over rpc");
        assert_eq!(*delivered.0, timeout);
        assert_eq!(delivered.1, sender_key);

        // 2. The same Timeout on gossip: B forwards it, C receives it.
        a_handle.broadcast_h2_v4(timeout.clone()).unwrap();
        let target_view = 14_701_401u64;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let event = c_rx.recv().await.expect("C's event lane stays open");
                let message = match event {
                    NetworkEvent::Gov5H2Message { message, .. } => *message,
                    NetworkEvent::H2V4Message { envelope, .. } => envelope.message,
                    _ => continue,
                };
                if crate::gossipsub::profile1::h2_message_view(&message) == target_view {
                    assert_eq!(message, timeout.message);
                    break;
                }
            }
        })
        .await
        .expect("C receives the rpc-delivered Timeout over gossip through B");
        for task in tasks {
            task.abort();
        }
    }

    /// AM42 runs on Profile 1 only (n42-52, 2026-12-08). A Profile-1
    /// participant sends its Timeout over `/rpc/consensus_msg/1` to a
    /// connected node that is not a Profile-1 validator: a gov5 H2
    /// participant built without `profile1_max_block_bytes`, a Profile-1
    /// follower (observer), and a swarm that lists the protocol under a
    /// service that is not a Profile-1 participant. None of them serves it
    /// (`consensus_msg_serving` is off: no reply, nothing handed up). The
    /// control, a Profile-1 participant with its keys set, hands the same
    /// Timeout up.
    #[tokio::test]
    async fn consensus_msg_is_served_on_profile1_participants_only() {
        let v13: serde_json::Value =
            serde_json::from_slice(include_bytes!("../testdata/am42/consensus_msg.json")).unwrap();
        let hex_of = |v: &serde_json::Value| {
            hex::decode(v.as_str().unwrap().trim_start_matches("0x")).unwrap()
        };
        let identity = H2V4ChainIdentity {
            chain_id: v13["chainId"].as_u64().unwrap(),
            genesis_hash: B256::from_slice(&hex_of(&v13["genesisHash"])),
        };
        let timeout = crate::h2_v4::decode_envelope(
            &hex_of(&v13["messages"]["timeout"]["envelope"]),
            identity,
        )
        .unwrap();
        let sender_key: [u8; 48] = hex_of(&v13["sender"]["blsPublicKey"]).try_into().unwrap();
        let keys: Vec<n42_primitives::BlsPublicKey> = (0..4u8)
            .map(|i| {
                if i == 1 {
                    n42_primitives::BlsPublicKey::from_bytes(&sender_key).unwrap()
                } else {
                    n42_primitives::BlsSecretKey::key_gen(&[0x40 + i; 32])
                        .unwrap()
                        .public_key()
                }
            })
            .collect();

        // (service, handle, consensus lane): case 0 gov5 H2 participant
        // without the Profile-1 bound, 1 Profile-1 follower, 2 the protocol
        // listed but a non-Profile-1 service, 3 the Profile-1 control.
        let build = |case: u8| {
            let mut config = crate::transport::TransportConfig::for_network_size(4);
            if case != 0 {
                config.profile1_max_block_bytes = Some(64 << 20);
            }
            let keypair = libp2p::identity::Keypair::generate_ed25519();
            let genesis = identity.genesis_hash;
            let (service, handle, consensus_rx, _data) = match case {
                1 => NetworkService::new_profile1_observer(
                    crate::transport::build_interop_observer_swarm(keypair, config, genesis)
                        .unwrap(),
                    identity.chain_id,
                    genesis,
                    64 << 20,
                ),
                3 => NetworkService::new_profile1_participant(
                    crate::transport::build_interop_participant_swarm(keypair, config, 2, genesis)
                        .unwrap(),
                    HashMap::new(),
                    false,
                    identity.chain_id,
                    genesis,
                    64 << 20,
                ),
                _ => NetworkService::new_gov5_h2_participant(
                    crate::transport::build_interop_participant_swarm(keypair, config, 2, genesis)
                        .unwrap(),
                    HashMap::new(),
                    false,
                    identity.chain_id,
                    genesis,
                ),
            }
            .unwrap();
            (service, handle, consensus_rx)
        };

        for case in 0..4u8 {
            let (mut server, server_handle, mut server_rx) = build(case);
            assert_eq!(server.consensus_msg_serving, case == 3, "case {case}");
            // Keys and base as a validator's node layer would set them: only
            // the serving gate differs.
            server_handle.set_consensus_msg_base_eff(Duration::from_secs(12));
            server_handle.set_consensus_msg_keys(keys.clone());
            let server_peer = *server.swarm.local_peer_id();
            server
                .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
                .unwrap();
            let addr = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let SwarmEvent::NewListenAddr { address, .. } =
                        server.swarm.select_next_some().await
                    {
                        break address.with(libp2p::multiaddr::Protocol::P2p(server_peer));
                    }
                }
            })
            .await
            .expect("listener ready");
            let (client, client_handle, _c_rx, _c_data, _) = chain94_participant(identity, 1);
            let tasks = [tokio::spawn(server.run()), tokio::spawn(client.run())];
            client_handle.dial(addr).unwrap();

            // The client sends every 500 ms for 6 s (or until handed up).
            let handed_up = tokio::time::timeout(Duration::from_secs(6), async {
                let mut resend = tokio::time::interval(Duration::from_millis(500));
                loop {
                    tokio::select! {
                        _ = resend.tick() => {
                            client_handle.send_consensus_msg(timeout.clone()).unwrap();
                        }
                        event = server_rx.recv() => {
                            if let Some(NetworkEvent::ConsensusMsgTimeout { .. }) = event {
                                break;
                            }
                        }
                    }
                }
            })
            .await
            .is_ok();
            assert_eq!(handed_up, case == 3, "case {case}: handed up");
            for task in tasks {
                task.abort();
            }
        }
    }

    /// The port of a participant that listens on TCP.
    async fn tcp_port(service: &mut NetworkService) -> u16 {
        service
            .listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .unwrap();
        loop {
            if let SwarmEvent::NewListenAddr { address, .. } =
                service.swarm.select_next_some().await
                && let Some(port) = address.iter().find_map(|part| match part {
                    libp2p::multiaddr::Protocol::Tcp(port) => Some(port),
                    _ => None,
                })
            {
                return port;
            }
        }
    }

    /// A way to `port` that passes bytes; each notice stops it or sets it going
    /// again. Both ends stay open and no byte is lost.
    async fn stoppable_way(port: u16) -> (Multiaddr, Arc<tokio::sync::Notify>) {
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp_addr(proxy.local_addr().unwrap().port());
        let turn = Arc::new(tokio::sync::Notify::new());
        let turned = turn.clone();
        tokio::spawn(async move {
            let (mut near, _) = proxy.accept().await.unwrap();
            let mut far = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let mut copy = std::pin::pin!(tokio::io::copy_bidirectional(&mut near, &mut far));
            loop {
                tokio::select! {
                    _ = &mut copy => break,
                    _ = turned.notified() => turned.notified().await,
                }
            }
        });
        (addr, turn)
    }

    fn member_swarm(
        key: libp2p::identity::Keypair,
        identity: H2V4ChainIdentity,
    ) -> Swarm<crate::transport::N42Behaviour> {
        let mut config = crate::transport::TransportConfig::for_network_size(4);
        config.profile1_max_block_bytes = Some(64 << 20);
        crate::transport::build_interop_participant_swarm(key, config, 1, identity.genesis_hash)
            .unwrap()
    }

    fn tcp_addr(port: u16) -> Multiaddr {
        format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()
    }

    /// A second dial beside a live connection is refused and closes nothing, and
    /// one where nothing gets through for 15 s, as under a large block, stays. When
    /// the link is dead and its peer dials again, it is closed and the next dial
    /// gets in; votes pass both ways, by gossip and direct.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dead_connection_gives_way_when_its_peer_dials_again() {
        use crate::gov5_rpc::Gov5HotstuffDirectRequest;
        use libp2p::request_response::{Event, Message};

        let identity = H2V4ChainIdentity {
            chain_id: 4459,
            genesis_hash: B256::repeat_byte(0x59),
        };
        let vote = |voter| {
            encode_gov5_gossip_message(&H2Message::Vote(crate::h2_wire::H2Vote {
                view: 100,
                block_hash: B256::repeat_byte(0x44),
                voter,
                signature: n42_primitives::BlsSecretKey::random().unwrap().sign(b"v"),
                high_tc: crate::h2_wire::H2HighTc::Absent,
            }))
            .unwrap()
        };
        let (ours, theirs) = (vote(0), vote(1));
        let topic = gov5_h2_topic(identity.genesis_hash);
        let (mut a, _handle, _rx, _data, a_peer) = chain94_participant(identity, 0);
        let port = tcp_port(&mut a).await;
        let addr = tcp_addr(port);
        let key = libp2p::identity::Keypair::generate_ed25519();
        let peer = key.public().to_peer_id();
        let swarm = || {
            let mut swarm = member_swarm(key.clone(), identity);
            swarm.behaviour_mut().gossipsub.subscribe(&topic).unwrap();
            swarm
        };
        let (mut first, mut second) = (swarm(), swarm());
        let (way, turn) = stoppable_way(port).await;
        first.dial(way).unwrap();

        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let (mut connected, mut refused, mut stalled) = (false, 0, None::<Instant>);
        let mut going = false;
        // A live link: two more dials refused. Then 15 s without a byte, and 8 s on.
        while stalled.is_none_or(|at| at.elapsed() < Duration::from_secs(23)) {
            tokio::select! {
                event = a.swarm.select_next_some() => {
                    connected |= matches!(event, SwarmEvent::ConnectionEstablished { .. });
                    assert!(!matches!(event, SwarmEvent::ConnectionClosed { .. }), "a live connection is closed");
                    refused += usize::from(matches!(event, SwarmEvent::IncomingConnectionError { .. }));
                    a.handle_swarm_event(event);
                }
                _ = first.select_next_some() => {}
                _ = second.select_next_some() => {}
                _ = tick.tick() => {
                    a.close_dead_links();
                    a.ask_for_status();
                    match stalled {
                        None if refused >= 2 => {
                            turn.notify_one();
                            stalled = Some(Instant::now());
                        }
                        None if connected => drop(second.dial(addr.clone())),
                        Some(at) if !going && at.elapsed() >= Duration::from_secs(15) => {
                            going = true;
                            turn.notify_one();
                        }
                        _ => {}
                    }
                }
            }
        }
        turn.notify_one();
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(first);

        // By gossip and direct at the peer, by gossip and direct at us.
        let (mut got, mut sent) = ([false; 4], [false; 2]);
        let dead = Instant::now();
        while got != [true; 4] && dead.elapsed() < DEAD_AFTER {
            tokio::select! {
                event = a.swarm.select_next_some() => {
                    match &event {
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(gossipsub::Event::Message { message, .. })) => got[2] |= message.data == theirs,
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gov5HotstuffDirect(Event::Message { message: Message::Request { request, .. }, .. })) => got[3] |= request.data == theirs,
                        _ => {}
                    }
                    a.handle_swarm_event(event);
                }
                event = second.select_next_some() => match event {
                    SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(gossipsub::Event::Message { message, .. })) => got[0] |= message.data == ours,
                    SwarmEvent::Behaviour(N42BehaviourEvent::Gov5HotstuffDirect(Event::Message { message: Message::Request { request, .. }, .. })) => got[1] |= request.data == ours,
                    _ => {}
                },
                _ = tick.tick() => {
                    if !second.is_connected(&a_peer) {
                        let _ = second.dial(addr.clone());
                        continue;
                    }
                    for (i, (swarm, to, data)) in [(&mut a.swarm, peer, &ours), (&mut second, a_peer, &theirs)].into_iter().enumerate() {
                        if !sent[i] && swarm.behaviour_mut().gossipsub.publish(topic.clone(), data.clone()).is_ok() {
                            sent[i] = true;
                            swarm.behaviour_mut().gov5_hotstuff_direct.send_request(&to, Gov5HotstuffDirectRequest { data: data.clone() });
                        }
                    }
                }
            }
        }
        assert_eq!(
            got, [true; 4],
            "votes at the peer and at us, by gossip and direct"
        );
    }

    /// Nobody dials: a dead connection is closed after 20 s, and a silent peer
    /// that doesn't know the status request stays connected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dead_connection_is_closed_without_a_dial() {
        use libp2p::request_response::{Event, OutboundFailure};

        let identity = H2V4ChainIdentity {
            chain_id: 4459,
            genesis_hash: B256::repeat_byte(0x59),
        };
        let (mut a, _handle, _rx, _data, _) = chain94_participant(identity, 0);
        let (way, turn) = stoppable_way(tcp_port(&mut a).await).await;
        a.listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let quic = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = a.swarm.select_next_some().await
                && quic_udp_port(&address).is_some()
            {
                break address;
            }
        };
        let mut lost = member_swarm(libp2p::identity::Keypair::generate_ed25519(), identity);
        lost.dial(way).unwrap();
        let mut stranger = crate::transport::build_swarm_with_validator_index(
            libp2p::identity::Keypair::generate_ed25519(),
            crate::transport::TransportConfig::for_network_size(4),
            None,
            identity.genesis_hash,
        )
        .unwrap();
        stranger.dial(quic).unwrap();
        let (lost_peer, stranger_peer) = (*lost.local_peer_id(), *stranger.local_peer_id());

        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let (mut since, mut closed, mut unknown) = (None::<Instant>, None, 0);
        while since.is_none_or(|at| at.elapsed() < Duration::from_secs(26)) {
            tokio::select! {
                event = a.swarm.select_next_some() => {
                    match &event {
                        SwarmEvent::ConnectionClosed { peer_id, .. } => {
                            assert_eq!(*peer_id, lost_peer, "the silent peer stays");
                            closed = since.map(|at| at.elapsed());
                        }
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gov5Status(Event::OutboundFailure { peer, error: OutboundFailure::UnsupportedProtocols, .. })) if *peer == stranger_peer => unknown += 1,
                        _ => {}
                    }
                    a.handle_swarm_event(event);
                }
                _ = lost.select_next_some() => {}
                _ = stranger.select_next_some() => {}
                _ = tick.tick() => {
                    a.close_dead_links();
                    a.ask_for_status();
                    if since.is_none() && a.swarm.is_connected(&lost_peer) && a.swarm.is_connected(&stranger_peer) {
                        since = Some(Instant::now());
                        turn.notify_one();
                    }
                }
            }
        }
        let closed = closed.expect("the dead connection is closed");
        assert!(closed >= Duration::from_secs(19), "closed after {closed:?}");
        assert!(a.swarm.is_connected(&stranger_peer));
        assert!(unknown >= 3, "the silent peer was asked {unknown} times");
    }

    /// AM42, ruled 2026-12-09 (n42-52): result 2 is "not accepted now; the
    /// sender backs off and may retry", and a receiver that is not ready
    /// gives it. A member whose node layer has not set the window and the
    /// keys answers 2 to anything, garbage included (nothing is decoded),
    /// and spends none of the peer's rate budget: once ready, the Timeout it
    /// refused is taken. A node that is not a member stays silent.
    #[tokio::test]
    async fn a_member_not_ready_answers_two_before_any_decode() {
        use crate::consensus_msg::{
            ConsensusMsgRequest, PER_PEER_KEYS, RESULT_INVALID, RESULT_RATE_LIMITED, RESULT_TAKEN,
        };
        use libp2p::request_response::{Event, Message};

        let v13: serde_json::Value =
            serde_json::from_slice(include_bytes!("../testdata/am42/consensus_msg.json")).unwrap();
        let hex_of = |v: &serde_json::Value| {
            hex::decode(v.as_str().unwrap().trim_start_matches("0x")).unwrap()
        };
        let identity = H2V4ChainIdentity {
            chain_id: v13["chainId"].as_u64().unwrap(),
            genesis_hash: B256::from_slice(&hex_of(&v13["genesisHash"])),
        };
        let timeout_bytes = hex_of(&v13["messages"]["timeout"]["envelope"]);
        let sender_key: [u8; 48] = hex_of(&v13["sender"]["blsPublicKey"]).try_into().unwrap();
        let keys: Vec<n42_primitives::BlsPublicKey> = (0..4u8)
            .map(|i| {
                if i == 1 {
                    n42_primitives::BlsPublicKey::from_bytes(&sender_key).unwrap()
                } else {
                    n42_primitives::BlsSecretKey::key_gen(&[0x40 + i; 32])
                        .unwrap()
                        .public_key()
                }
            })
            .collect();

        // One request from a bare client swarm; the result byte, or `None`
        // when the server gives no reply.
        async fn ask(
            client: &mut Swarm<crate::transport::N42Behaviour>,
            server: PeerId,
            bytes: Vec<u8>,
        ) -> Option<u8> {
            let id = client
                .behaviour_mut()
                .consensus_msg
                .send_request(&server, ConsensusMsgRequest(bytes));
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    match client.select_next_some().await {
                        SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusMsg(
                            Event::Message {
                                message:
                                    Message::Response {
                                        request_id,
                                        response,
                                    },
                                ..
                            },
                        )) if request_id == id => break Some(response),
                        SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusMsg(
                            Event::OutboundFailure { request_id, .. },
                        )) if request_id == id => break None,
                        _ => {}
                    }
                }
            })
            .await
            .expect("an answer or a failure")
        }

        for member in [true, false] {
            let (mut server, server_handle, mut server_rx, _data, server_peer) =
                chain94_participant(identity, 2);
            assert!(server.consensus_msg_serving);
            server.set_consensus_msg_member(member);
            server
                .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
                .unwrap();
            let addr = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let SwarmEvent::NewListenAddr { address, .. } =
                        server.swarm.select_next_some().await
                    {
                        break address.with(libp2p::multiaddr::Protocol::P2p(server_peer));
                    }
                }
            })
            .await
            .expect("listener ready");
            let server_task = tokio::spawn(server.run());
            let (client, _c_handle, _c_rx, _c_data, _) = chain94_participant(identity, 1);
            let mut client = client.swarm;
            client.dial(addr).unwrap();
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let SwarmEvent::ConnectionEstablished { peer_id, .. } =
                        client.select_next_some().await
                        && peer_id == server_peer
                    {
                        break;
                    }
                }
            })
            .await
            .expect("connected");

            if !member {
                // A follower's (or observer's) node layer never sets the
                // keys: no reply, as a peer without the protocol.
                assert_eq!(
                    ask(&mut client, server_peer, timeout_bytes.clone()).await,
                    None
                );
                server_task.abort();
                continue;
            }

            // Not ready: 2 for garbage (a ready receiver answers 1 to it),
            // more often than a ready receiver's whole per-peer budget, and
            // 2 for a valid Timeout. Nothing is handed up.
            for round in 0..PER_PEER_KEYS + 4 {
                let garbage = vec![0xFF; 64 + round];
                assert_eq!(
                    ask(&mut client, server_peer, garbage).await,
                    Some(RESULT_RATE_LIMITED),
                    "round {round}"
                );
            }
            assert_eq!(
                ask(&mut client, server_peer, vec![0xAB; 8]).await,
                Some(RESULT_RATE_LIMITED)
            );
            assert_eq!(
                ask(&mut client, server_peer, timeout_bytes.clone()).await,
                Some(RESULT_RATE_LIMITED)
            );
            assert!(server_rx.try_recv().is_err(), "nothing handed up");

            // Ready (the node layer's first sync): the ruled order, on an
            // untouched budget. Garbage is decoded and invalid; the Timeout
            // refused above is taken (a spent `(kind, view)` entry would
            // answer 2) and handed up.
            server_handle.set_consensus_msg_base_eff(Duration::from_secs(12));
            server_handle.set_consensus_msg_keys(keys.clone());
            assert_eq!(
                ask(&mut client, server_peer, vec![0xAB; 8]).await,
                Some(RESULT_INVALID)
            );
            assert_eq!(
                ask(&mut client, server_peer, timeout_bytes.clone()).await,
                Some(RESULT_TAKEN)
            );
            let handed_up = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(NetworkEvent::ConsensusMsgTimeout { verified_key, .. }) =
                        server_rx.recv().await
                    {
                        break verified_key;
                    }
                }
            })
            .await
            .expect("handed up");
            assert_eq!(handed_up, sender_key);
            // The same Timeout again within the window: the rate limit's 2.
            assert_eq!(
                ask(&mut client, server_peer, timeout_bytes.clone()).await,
                Some(RESULT_RATE_LIMITED)
            );
            server_task.abort();
        }
    }

    /// #159 review N3: the service hands the installed [`Committees`] to the
    /// receiver as they are, so a `Views` range is applied to the Timeout's
    /// view on the wire path too. A member whose range does not hold the
    /// view answers 2 and hands nothing up (a service that turned the range
    /// into a fixed set would check the signature and take the Timeout); a
    /// member whose range holds it takes the Timeout.
    ///
    /// The last row is the ruled order behind it (n42-52, 2026-12-09): a
    /// committee that does not have the sender's index answers 1 on the
    /// wire path even while every signature-check slot is taken, because
    /// the index is judged before a slot is asked for.
    ///
    /// [`Committees`]: crate::consensus_msg::Committees
    #[tokio::test]
    async fn a_views_committee_reaches_the_receiver_through_the_service() {
        use crate::consensus_msg::{
            Committees, ConsensusMsgRequest, RESULT_INVALID, RESULT_RATE_LIMITED, RESULT_TAKEN,
        };
        use libp2p::request_response::{Event, Message};

        let v13: serde_json::Value =
            serde_json::from_slice(include_bytes!("../testdata/am42/consensus_msg.json")).unwrap();
        let hex_of = |v: &serde_json::Value| {
            hex::decode(v.as_str().unwrap().trim_start_matches("0x")).unwrap()
        };
        let identity = H2V4ChainIdentity {
            chain_id: v13["chainId"].as_u64().unwrap(),
            genesis_hash: B256::from_slice(&hex_of(&v13["genesisHash"])),
        };
        let timeout = &v13["messages"]["timeout"];
        let timeout_bytes = hex_of(&timeout["envelope"]);
        let view = timeout["view"].as_u64().unwrap();
        let sender_key: [u8; 48] = hex_of(&v13["sender"]["blsPublicKey"]).try_into().unwrap();
        let keys: Arc<Vec<n42_primitives::BlsPublicKey>> = Arc::new(
            (0..4u8)
                .map(|i| {
                    if i == 1 {
                        n42_primitives::BlsPublicKey::from_bytes(&sender_key).unwrap()
                    } else {
                        n42_primitives::BlsSecretKey::key_gen(&[0x40 + i; 32])
                            .unwrap()
                            .public_key()
                    }
                })
                .collect(),
        );

        let range = |first, last| Committees::Views {
            first,
            last,
            keys: keys.clone(),
        };
        // The V13 sender is index 1: a one-member committee does not have it.
        let without_sender = Committees::Fixed(Arc::new(keys[..1].to_vec()));
        // The committee, whether every check slot is taken first, and the
        // answer.
        for (row, (committees, no_slot, expected)) in [
            (range(view + 1, view + 100), false, RESULT_RATE_LIMITED),
            (range(0, view - 1), false, RESULT_RATE_LIMITED),
            (range(view, view), false, RESULT_TAKEN),
            (without_sender, true, RESULT_INVALID),
        ]
        .into_iter()
        .enumerate()
        {
            let (mut server, server_handle, mut server_rx, _data, server_peer) =
                chain94_participant(identity, 2);
            server.set_consensus_msg_member(true);
            server_handle.set_consensus_msg_base_eff(Duration::from_secs(12));
            server_handle.set_consensus_msg_committees(committees);
            if no_slot {
                server
                    .consensus_msg_slots
                    .clone()
                    .try_acquire_many_owned(crate::consensus_msg::MAX_VERIFY_IN_FLIGHT as u32)
                    .expect("every slot")
                    .forget();
                assert_eq!(server.consensus_msg_slots.available_permits(), 0);
            }
            server
                .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
                .unwrap();
            let addr = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let SwarmEvent::NewListenAddr { address, .. } =
                        server.swarm.select_next_some().await
                    {
                        break address.with(libp2p::multiaddr::Protocol::P2p(server_peer));
                    }
                }
            })
            .await
            .expect("listener ready");
            let server_task = tokio::spawn(server.run());
            let (client, _c_handle, _c_rx, _c_data, _) = chain94_participant(identity, 1);
            let mut client = client.swarm;
            client.dial(addr).unwrap();
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let SwarmEvent::ConnectionEstablished { peer_id, .. } =
                        client.select_next_some().await
                        && peer_id == server_peer
                    {
                        break;
                    }
                }
            })
            .await
            .expect("connected");

            let id = client
                .behaviour_mut()
                .consensus_msg
                .send_request(&server_peer, ConsensusMsgRequest(timeout_bytes.clone()));
            let answer = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    match client.select_next_some().await {
                        SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusMsg(
                            Event::Message {
                                message:
                                    Message::Response {
                                        request_id,
                                        response,
                                    },
                                ..
                            },
                        )) if request_id == id => break Some(response),
                        SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusMsg(
                            Event::OutboundFailure { request_id, .. },
                        )) if request_id == id => break None,
                        _ => {}
                    }
                }
            })
            .await
            .expect("an answer or a failure");

            assert_eq!(answer, Some(expected), "row {row}");
            if expected == RESULT_TAKEN {
                let handed_up = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if let Some(NetworkEvent::ConsensusMsgTimeout { verified_key, .. }) =
                            server_rx.recv().await
                        {
                            break verified_key;
                        }
                    }
                })
                .await
                .expect("handed up");
                assert_eq!(handed_up, sender_key);
            } else {
                assert!(server_rx.try_recv().is_err(), "nothing handed up");
            }
            server_task.abort();
        }
    }

    #[tokio::test]
    async fn view_report_request_and_reply_over_libp2p_with_rate_limit() {
        let genesis = B256::repeat_byte(0x42);
        let (mut server, server_handle, mut server_rx, server_peer) = participant(genesis);
        let (client, client_handle, mut client_rx, _) = participant(genesis);
        server
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        let addr = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    server.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready");
        let server_task = tokio::spawn(server.run());
        let client_task = tokio::spawn(client.run());
        client_handle.dial(addr).unwrap();

        // Ask until the connection is up and the request reaches the server.
        let nonce = B256::repeat_byte(0x77);
        let body = vec![0xAB; 300];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        let reply = loop {
            tokio::select! {
                _ = tick.tick() => {
                    assert!(tokio::time::Instant::now() < deadline, "no view report exchange");
                    client_handle.request_view_report(server_peer, nonce).unwrap();
                }
                Some(event) = server_rx.recv() => {
                    if let NetworkEvent::ViewReportRequest { request_id, nonce: got, .. } = event {
                        assert_eq!(got, nonce);
                        server_handle.respond_view_report(request_id, Some(body.clone())).unwrap();
                    }
                }
                Some(event) = client_rx.recv() => {
                    if let NetworkEvent::ViewReportResponse { peer, nonce: got, outcome: Ok(reply) } = event {
                        assert_eq!((peer, got), (server_peer, nonce));
                        break reply;
                    }
                }
            }
        };
        assert_eq!(reply, body);

        // A second request within the second: no reply (the server never
        // sees it), and the client hears a no-reply.
        client_handle
            .request_view_report(server_peer, B256::repeat_byte(0x78))
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                tokio::select! {
                    Some(event) = server_rx.recv() => {
                        assert!(
                            !matches!(event, NetworkEvent::ViewReportRequest { .. }),
                            "rate limit: the request is not handed up"
                        );
                    }
                    Some(event) = client_rx.recv() => {
                        if let NetworkEvent::ViewReportResponse { nonce, outcome, .. } = event
                            && nonce == B256::repeat_byte(0x78)
                        {
                            break outcome;
                        }
                    }
                }
            }
        })
        .await
        .expect("the client hears the outcome");
        assert!(outcome.is_err(), "a rate-limited request gets no reply");
        server_task.abort();
        client_task.abort();
    }
}
