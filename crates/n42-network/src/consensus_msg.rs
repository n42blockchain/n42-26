//! AM42 transport: `/rpc/consensus_msg/1/ssz_snappy` (mixed production
//! standard, "AM42 transport", amended 2026-12-08 and ruled by n42-52; vector
//! V13).
//!
//! One consensus message straight to a peer, so a byte-identical AM42
//! re-broadcast of a Timeout is not held back by the gossip duplicate caches.
//!
//! - Request: one uncompressed v4 envelope, framed as the status request is:
//!   `varint(len) ‖ snappy-framed(envelope)`. The declared length is checked
//!   against the v4 decoder's bound (G5) before anything is decompressed. A
//!   reader takes either chunk type (0x00 compressed, 0x01 uncompressed).
//! - Response: one result byte, then the stream closes: [`RESULT_TAKEN`],
//!   [`RESULT_INVALID`] or [`RESULT_RATE_LIMITED`] (not accepted now:
//!   rate limit, no check slot, or a receiver that is not ready).
//!
//! Receiver order (fixed by the standard; n42-52, 2026-12-09): rate limit by
//! transport peer id, decode with the AM36 verdict gossip gives the same
//! bytes (fail: 1), the committee that governs the Timeout's view (absent:
//! 2), the sender's index against that committee (out of range: 1), the
//! Timeout's HighQC signer-bitmap width against that committee's size
//! (mismatch: 1), a signature-check slot (none free: 2),
//! BLS check of the sender's signature,
//! the delivered-to-engine set, engine. Another kind than a Timeout is
//! answered 0 after the decode and takes none of the later steps.
//! - The rate-limit key is `(peer, message kind, view)`, for a Timeout with
//!   its signer as well (a peer passes on what others signed), read from the
//!   envelope before the decode. A signer outside the committee is answered 1
//!   and leaves no entry. The window is `base_eff / 2` from the live timer.
//!   The entry is recorded before decoding, so a request that fails decode or
//!   the signature check still consumes the peer's budget.
//! - Each transport peer holds at most [`per_peer_keys`] live keys; a full
//!   peer is answered 2 and nothing of its own is evicted. A cap over all
//!   peers is only a backstop; under pressure it evicts departed peers'
//!   entries, never a connected peer's. There is no future-view bound: a
//!   restarted joiner must take Timeouts far above its own view.
//! - At most [`MAX_VERIFY_IN_FLIGHT`] signature checks run at once, off the
//!   consensus loop; a request that finds none free is answered 2 and its
//!   budget entry stays consumed.
//! - The delivered set ([`DeliveredSet`]) is the node's, kept apart from
//!   gossip's duplicate handling: delivery over rpc never suppresses gossip
//!   forwarding. Entries live `base_eff / 2`, so a re-send after the engine
//!   discarded the first copy reaches the engine again.
//! - Nothing received here is republished on gossip.
//!
//! Sender: a node sends its own Timeout to each connected peer, and passes on
//! an unchanged Timeout of another member that is repeated
//! (`message_checks`). A peer that
//! does not list the protocol is skipped until it reconnects; only a result
//! 0 marks a peer as taking it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::time::{Duration, Instant};

use alloy_primitives::{B256, keccak256};
use futures::prelude::*;
use libp2p::{PeerId, StreamProtocol, request_response};
use n42_consensus::protocol::quorum::ConsensusSigningProfile;
use n42_primitives::BlsPublicKey;
use n42_primitives::consensus::H2V4ChainIdentity;

use crate::gov5_rpc::{encode_framed_payload, read_framed_payload_within};
use crate::h2_v4::{ENVELOPE_HEADER_LEN, H2V4Envelope, MAX_ENVELOPE_LEN, decode_envelope};
use crate::h2_wire::{H2Message, H2MessageKind, MAX_QC, encode_message};

/// The protocol id.
pub const CONSENSUS_MSG_PROTOCOL: &str = "/rpc/consensus_msg/1/ssz_snappy";
/// How long a sender waits for the result byte.
pub const CONSENSUS_MSG_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Taken or ignored (a duplicate, a stale view, another kind).
pub const RESULT_TAKEN: u8 = 0;
/// Invalid: decode, AM36 validation or the signature check failed, or
/// (judged before a signature-check slot is asked for) the Timeout's sender
/// index or its HighQC's signer-bitmap width does not fit the committee that
/// governs its view.
pub const RESULT_INVALID: u8 = 1;
/// Not accepted now; the sender backs off and may retry (n42-52,
/// 2026-12-09): rate-limited, no signature-check slot free, or a receiver
/// that is not ready ([`Serving::NotReady`]). Dropped without validation.
pub const RESULT_RATE_LIMITED: u8 = 2;

/// The members' keys by the view they govern: what a Timeout's signature
/// is checked against, chosen by the Timeout's view.
#[derive(Clone, Debug)]
pub enum Committees {
    /// One set for every view: a Profile-1 chain (AM5, the genesis set in
    /// every epoch). The only variant the node installs.
    Fixed(std::sync::Arc<Vec<BlsPublicKey>>),
    /// A set known for the views `first..=last` only. No line that serves
    /// this protocol has one (it is served on Profile 1 alone); it states
    /// the rule for a receiver whose set can change, and the vector case
    /// `view_in_an_epoch_without_committee` runs through it.
    Views {
        first: u64,
        last: u64,
        keys: std::sync::Arc<Vec<BlsPublicKey>>,
    },
}

impl Committees {
    /// The keys that govern `view`; `None` when this receiver does not have
    /// that view's committee. The answer is then 2
    /// ([`ConsensusMsgReceiver::no_committee`]), never 1: a 1 is given only
    /// after a check against the committee that governs the view.
    pub fn for_view(&self, view: u64) -> Option<&std::sync::Arc<Vec<BlsPublicKey>>> {
        match self {
            Self::Fixed(keys) => Some(keys),
            Self::Views { first, last, keys } => (*first..=*last).contains(&view).then_some(keys),
        }
    }
}

/// The view of a Timeout envelope; `None` for another kind.
pub const fn timeout_view(envelope: &H2V4Envelope) -> Option<u64> {
    match &envelope.message {
        H2Message::Timeout(timeout) => Some(timeout.view),
        _ => None,
    }
}

/// The width of an H2 signer bitmap: the count field, 0 for the empty field.
/// The decoder has already checked the shape (exact length, zero padding),
/// so this is the length the engine's bitmap gets (`h2_bridge`), which the
/// engine compares with the set size (`collect_signer_keys`).
fn signer_bitmap_width(bitmap: &[u8]) -> usize {
    match bitmap {
        [lo, hi, ..] => usize::from(u16::from_le_bytes([*lo, *hi])),
        _ => 0,
    }
}

/// Whether a QC's signer bitmap is `committee_size` wide. A QC for view 0 is
/// not judged: the engine takes a genesis QC whatever its bitmap
/// (`verify_embedded_qc`), and the receiver must not refuse what the engine
/// would accept.
fn qc_width_fits(qc: &crate::h2_wire::H2QuorumCertificate, committee_size: usize) -> bool {
    qc.view == 0 || signer_bitmap_width(&qc.signers_bitmap) == committee_size
}

/// Whether a Timeout envelope's HighQC fits the committee that governs its
/// view: its signer bitmap is `keys.len()` wide (n42-52, 2026-12-09: a check
/// against the committee, so only after the committee lookup and only for a
/// Timeout). A piggybacked HighTC, and the HighQC inside it, is not judged
/// by width: an honest node forwards a higher TC it has not verified (gov5's
/// rule, as n42-rs follows), and its views were already checked with the
/// decode (AM36). `true` for another kind.
pub fn certificates_fit_committee(envelope: &H2V4Envelope, keys: &[BlsPublicKey]) -> bool {
    match &envelope.message {
        H2Message::Timeout(timeout) => qc_width_fits(&timeout.high_qc, keys.len()),
        _ => true,
    }
}

/// How this node answers `/rpc/consensus_msg/1` requests right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Serving {
    /// Not a node that takes consensus messages over rpc (no Profile-1
    /// participant service, or a keyless follower): no reply, as a peer
    /// without the protocol.
    Unsupported,
    /// A member whose node layer has not handed over the live settings yet
    /// (the consensus loop has not started): answer
    /// [`RESULT_RATE_LIMITED`] before any decode or signature check, with
    /// no rate-limit entry.
    NotReady,
    /// The ruled receiver order.
    Ready,
}

/// The serving state from the service's gate (`serving`: a Profile-1
/// participant service with its chain identity), the node's role (`member`:
/// it holds a validator key and will run the consensus loop) and whether the
/// node layer has set the window and the keys (`settings`).
pub const fn serving_state(serving: bool, member: bool, settings: bool) -> Serving {
    match (serving, settings, member) {
        (false, _, _) => Serving::Unsupported,
        (true, true, _) => Serving::Ready,
        (true, false, true) => Serving::NotReady,
        (true, false, false) => Serving::Unsupported,
    }
}
/// Live rate-limit keys one transport peer may hold within a window. An
/// honest member needs its own Timeout and those of the other members that it
/// passes on, for the view and perhaps the next: [`per_peer_keys`] is this or
/// more.
pub const PER_PEER_KEYS: usize = 16;

/// Live rate-limit keys of one peer, for a committee of `members`.
pub const fn per_peer_keys(members: usize) -> usize {
    let keys = members.saturating_mul(4);
    if keys > PER_PEER_KEYS {
        keys
    } else {
        PER_PEER_KEYS
    }
}
/// Signature checks of this path in flight at once (ruled by n42-52).
pub const MAX_VERIFY_IN_FLIGHT: usize = 32;
/// Consecutive sends left unanswered after which a peer is skipped until it
/// reconnects or `retry_after` passes.
pub const MAX_SEND_FAILURES: u32 = 3;
/// Delivered-set entries held at most (oldest dropped first).
pub const DELIVERED_CAP: usize = 8192;

/// Compressed bytes a frame of `decoded` bytes may take on the wire.
const fn wire_cap(decoded: usize) -> usize {
    decoded + decoded / 6 + 64
}

/// The rate limit's window: half the live effective base timeout.
pub fn rate_limit_window(base_eff: Duration) -> Duration {
    base_eff / 2
}

/// What the rate limit of one peer counts by: kind, view, and a Timeout's
/// signer.
type LimitKey = (u8, u64, Option<u32>);

/// The rate limit's key, read without decoding anything else. `None` when the
/// bytes do not hold it.
fn peek_limit_key(envelope: &[u8]) -> Option<LimitKey> {
    let (kind, view) = peek_kind_and_view(envelope)?;
    if kind != H2MessageKind::Timeout as u8 {
        return Some((kind, view, None));
    }
    // view(8) ‖ high_qc_len(4) ‖ high_qc ‖ sender(4) ‖ ...
    let rest = envelope.get(ENVELOPE_HEADER_LEN + 1 + 4 + 8..)?;
    let (len, rest) = rest.split_first_chunk::<4>()?;
    let len = usize::try_from(u32::from_le_bytes(*len)).ok()?;
    if len > MAX_QC {
        return None;
    }
    let signer = rest.get(len..)?.first_chunk::<4>()?;
    Some((kind, view, Some(u32::from_le_bytes(*signer))))
}

/// The message kind byte and view of an envelope, read from its header and
/// the first payload field without decoding anything else (every H2 payload
/// starts with its view). `None` when the bytes are too short to hold them.
pub fn peek_kind_and_view(envelope: &[u8]) -> Option<(u8, u64)> {
    // header ‖ kind(1) ‖ payload_len(4) ‖ view(8) ‖ ...
    let kind = *envelope.get(ENVELOPE_HEADER_LEN)?;
    let at = ENVELOPE_HEADER_LEN + 1 + 4;
    let view = envelope.get(at..at + 8)?;
    Some((kind, u64::from_le_bytes(view.try_into().ok()?)))
}

/// One request: an uncompressed v4 envelope, exactly as it would be published
/// on the consensus topic before compression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsensusMsgRequest(pub Vec<u8>);

/// Codec of the protocol. The response is the result byte.
#[derive(Clone, Debug, Default)]
pub struct ConsensusMsgCodec;

impl request_response::Codec for ConsensusMsgCodec {
    type Protocol = StreamProtocol;
    type Request = ConsensusMsgRequest;
    type Response = u8;

    async fn read_request<T>(&mut self, _: &StreamProtocol, io: &mut T) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_framed_payload_within(io, wire_cap(MAX_ENVELOPE_LEN), 0, MAX_ENVELOPE_LEN)
            .await
            .map(ConsensusMsgRequest)
    }

    async fn read_response<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut code = [0u8; 1];
        io.read_exact(&mut code).await?;
        Ok(code[0])
    }

    async fn write_request<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
        request: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let framed = encode_framed_payload(&request.0, MAX_ENVELOPE_LEN)?;
        io.write_all(&framed).await?;
        io.close().await
    }

    async fn write_response<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
        code: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(&[code]).await?;
        io.close().await
    }
}

/// What the service does with one request.
#[derive(Debug)]
pub enum Received {
    /// Answer now with this result byte.
    Answer(u8),
    /// Check the sender's signature against these keys (the committee that
    /// governs the Timeout's view) off the consensus loop, holding the slot
    /// until the check is done.
    Verify(
        Box<H2V4Envelope>,
        std::sync::Arc<Vec<BlsPublicKey>>,
        tokio::sync::OwnedSemaphorePermit,
    ),
}

/// The signature-check slots of the rpc path.
pub fn verify_slots() -> std::sync::Arc<tokio::sync::Semaphore> {
    std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_VERIFY_IN_FLIGHT))
}

/// What the receiver needs of the node for one request.
#[derive(Clone, Copy, Debug)]
pub struct ReceiveContext {
    /// This chain's identity.
    pub identity: H2V4ChainIdentity,
    /// The rate limit's window, `base_eff / 2` from the live timer.
    pub window: Duration,
}

/// What happens next with a request after the rate limit, decode and AM36.
#[derive(Debug, PartialEq, Eq)]
pub enum Admitted {
    /// Answer now: nothing more to check, nothing for the engine.
    Answer(u8),
    /// A Timeout whose sender signature is to be checked off the consensus
    /// loop; a valid one goes to the node.
    Verify(Box<H2V4Envelope>),
}

/// The receiver's rate limit (per transport peer and [`LimitKey`]) and its
/// result counters. Pure: the caller passes the clock.
#[derive(Debug)]
pub struct ConsensusMsgReceiver {
    /// The peers the backstop over all peers has room for, twice.
    max_peers: usize,
    /// Rate-limit entries one peer may hold.
    per_peer: usize,
    /// Per transport peer: when a key was taken.
    limits: HashMap<PeerId, HashMap<LimitKey, Instant>>,
    /// Entries in `limits`, over every peer.
    entries: usize,
    /// Peers that disconnected while holding entries, and when. Their
    /// entries stay until they expire (a reconnect inherits the spent
    /// budget) and are the first evicted when the backstop is full.
    departed: HashMap<PeerId, Instant>,
    /// When every peer's expired entries were last dropped.
    pruned_at: Option<Instant>,
    /// Requests answered, by result byte.
    pub answered: [u64; 3],
    /// Requests that went on to decode: what peers can make this node spend.
    pub decoded: u64,
}

impl ConsensusMsgReceiver {
    /// A receiver whose backstop holds twice the keys of a peer for each of
    /// `max_peers` peers (the swarm's connection limit), so the peers one
    /// node can be connected to cannot fill it.
    pub fn with_peer_limit(max_peers: usize) -> Self {
        Self {
            max_peers: max_peers.max(1),
            per_peer: PER_PEER_KEYS,
            limits: HashMap::new(),
            entries: 0,
            departed: HashMap::new(),
            pruned_at: None,
            answered: [0; 3],
            decoded: 0,
        }
    }

    /// Rate-limit entries held at most over all peers.
    pub const fn rate_limit_cap(&self) -> usize {
        self.per_peer
            .saturating_mul(self.max_peers)
            .saturating_mul(2)
    }

    /// Rate-limit entries held now.
    pub const fn rate_limit_entries(&self) -> usize {
        self.entries
    }

    /// The first half of the ruled order: rate limit, decode, AM36. An
    /// answer given here is counted; a [`Admitted::Verify`] is counted by
    /// [`Self::finish`] or [`Self::busy`].
    fn admit_and_decode(
        &mut self,
        peer: PeerId,
        key: Option<LimitKey>,
        bytes: &[u8],
        now: Instant,
        ctx: ReceiveContext,
    ) -> Admitted {
        let admitted = self.judge(peer, key, bytes, now, ctx);
        if let Admitted::Answer(code) = admitted {
            self.count(code);
        }
        admitted
    }

    /// One request in the ruled order up to the signature check: a
    /// Timeout's sender index against the committee that governs its view,
    /// rate limit, decode, AM36, that committee, then a signature-check
    /// slot. Without that committee the answer is 2 and no slot is taken
    /// ([`Self::no_committee`]); a sender index that committee does not
    /// have, or a HighQC whose signer bitmap is not that committee's width,
    /// is answered 1, before a slot is asked for
    /// ([`Self::not_a_member`], [`Self::certificate_width_mismatch`]); with
    /// no slot free the answer is 2. The budget entry stays consumed; only a
    /// sender index outside the committee makes none.
    pub fn receive(
        &mut self,
        peer: PeerId,
        bytes: &[u8],
        now: Instant,
        ctx: ReceiveContext,
        committees: &Committees,
        slots: &std::sync::Arc<tokio::sync::Semaphore>,
    ) -> Received {
        match self.admit_timeout(peer, bytes, now, ctx, committees) {
            Err(code) => Received::Answer(code),
            Ok((envelope, keys)) => match slots.clone().try_acquire_owned() {
                Ok(permit) => Received::Verify(envelope, keys, permit),
                Err(_) => Received::Answer(self.busy()),
            },
        }
    }

    /// [`Self::receive`] up to the signature-check slot: a Timeout and the
    /// committee that governs its view, or the answer.
    pub fn admit_timeout(
        &mut self,
        peer: PeerId,
        bytes: &[u8],
        now: Instant,
        ctx: ReceiveContext,
        committees: &Committees,
    ) -> Result<(Box<H2V4Envelope>, std::sync::Arc<Vec<BlsPublicKey>>), u8> {
        let mut key = peek_limit_key(bytes);
        if let Some((_, view, signer)) = &mut key {
            match (committees.for_view(*view), &signer) {
                (Some(keys), Some(claimed)) => {
                    self.per_peer = per_peer_keys(keys.len());
                    if usize::try_from(*claimed).map_or(true, |claimed| claimed >= keys.len()) {
                        return Err(self.not_a_member());
                    }
                }
                // Nobody can say who is a member: all signers share one entry.
                (None, _) => *signer = None,
                (Some(_), None) => {}
            }
        }
        match self.admit_and_decode(peer, key, bytes, now, ctx) {
            Admitted::Answer(code) => Err(code),
            Admitted::Verify(envelope) => {
                let Some(keys) = timeout_view(&envelope).and_then(|view| committees.for_view(view))
                else {
                    return Err(self.no_committee());
                };
                if !certificates_fit_committee(&envelope, keys) {
                    return Err(self.certificate_width_mismatch());
                }
                Ok((envelope, keys.clone()))
            }
        }
    }

    /// A request that found no signature-check slot free, or whose check could
    /// not be made: answered 2, its rate-limit entry kept (ruled by n42-52).
    pub fn busy(&mut self) -> u8 {
        self.count(RESULT_RATE_LIMITED);
        RESULT_RATE_LIMITED
    }

    /// A Timeout whose view's committee this receiver does not have
    /// ([`Committees::for_view`]): answered 2 before any signature check
    /// and before a slot is taken, its rate-limit entry kept (n42-52,
    /// 2026-12-09, case (ii)).
    fn no_committee(&mut self) -> u8 {
        self.count(RESULT_RATE_LIMITED);
        RESULT_RATE_LIMITED
    }

    /// A Timeout whose sender index the committee that governs its view
    /// does not have: answered 1 before anything else and without a
    /// rate-limit entry, so made-up signers fill no peer's cap.
    fn not_a_member(&mut self) -> u8 {
        self.count(RESULT_INVALID);
        RESULT_INVALID
    }

    /// A Timeout whose HighQC signer bitmap is not the width of the committee
    /// that governs its view: answered 1 once that committee
    /// is known, before a slot is asked for and with no signature check,
    /// its rate-limit entry kept and nothing more held against the peer:
    /// the HighQC is not covered by the Timeout's signature (n42-52,
    /// 2026-12-09).
    fn certificate_width_mismatch(&mut self) -> u8 {
        self.count(RESULT_INVALID);
        RESULT_INVALID
    }

    /// The answer once the signature was checked: 0 when valid (whether or
    /// not the engine already has the Timeout), 1 otherwise.
    pub fn finish(&mut self, signature_valid: bool) -> u8 {
        let code = if signature_valid {
            RESULT_TAKEN
        } else {
            RESULT_INVALID
        };
        self.count(code);
        code
    }

    /// A disconnected peer: its entries stay until they expire, marked as a
    /// departed peer's, so a reconnect under the same id inherits the spent
    /// budget; under pressure they are evicted first.
    pub fn forget_peer_at(&mut self, peer: &PeerId, now: Instant) {
        if self.limits.contains_key(peer) {
            self.departed.insert(*peer, now);
        }
    }

    /// A peer connected again: its entries (if any are left) are a
    /// connected peer's budget from here on, never evicted for another
    /// peer, even while it is refused for a full budget.
    pub fn peer_connected(&mut self, peer: &PeerId) {
        self.departed.remove(peer);
    }

    fn count(&mut self, code: u8) {
        if let Some(count) = self.answered.get_mut(usize::from(code)) {
            *count += 1;
        }
    }

    fn judge(
        &mut self,
        peer: PeerId,
        key: Option<LimitKey>,
        bytes: &[u8],
        now: Instant,
        ctx: ReceiveContext,
    ) -> Admitted {
        if self
            .pruned_at
            .is_none_or(|at| now.saturating_duration_since(at) >= ctx.window)
        {
            self.prune(now, ctx.window);
        }
        // 1. Rate limit, before the decode. Bytes that do not hold the key
        // are not an envelope.
        let Some(key) = key else {
            return Admitted::Answer(RESULT_INVALID);
        };
        if !self.admit(peer, key, now, ctx.window) {
            return Admitted::Answer(RESULT_RATE_LIMITED);
        }
        self.decoded += 1;
        // 2. Decode and AM36, as the gossip topic judges the same bytes: a
        // decode failure (identity included) and a field out of range are
        // Reject there, so 1 here. A stale view is Ignore there and still
        // reaches the engine (AM36 rule 3), so it goes on here too.
        let envelope = match decode_envelope(bytes, ctx.identity) {
            Ok(envelope) => envelope,
            Err(_) => return Admitted::Answer(RESULT_INVALID),
        };
        if envelope.changes_hash != B256::ZERO
            || crate::gossipsub::profile1::h2_fields_in_range(&envelope.message).is_err()
        {
            return Admitted::Answer(RESULT_INVALID);
        }
        // Only a Timeout goes on: the sender side carries nothing else. Any
        // other kind that passed AM36 is answered 0 and dropped.
        if envelope.message.kind() != H2MessageKind::Timeout {
            return Admitted::Answer(RESULT_TAKEN);
        }
        // 3. The sender's signature, before any state change: the caller's,
        // off the consensus loop.
        Admitted::Verify(Box::new(envelope))
    }

    /// Whether `key` may be taken from `peer` at `now`; records the entry
    /// when it may. Nothing live is evicted to make room inside a peer, so a
    /// peer cannot cycle views to buy more decodes and signature checks.
    fn admit(&mut self, peer: PeerId, key: LimitKey, now: Instant, window: Duration) -> bool {
        let live = |at: &Instant| now.saturating_duration_since(*at) < window;
        // The departed mark is cleared only by a new connection
        // ([`Self::peer_connected`]), never by a request: a request the
        // swarm hands over after the peer's last connection closed must not
        // turn a departed peer's entries back into a connected peer's.
        if let Some(keys) = self.limits.get_mut(&peer) {
            // One of no known signer (its committee was unknown then) stands for
            // every signer of the view.
            let of_any_signer = (key.0, key.1, None);
            if keys.get(&key).is_some_and(live) || keys.get(&of_any_signer).is_some_and(live) {
                return false;
            }
            let before = keys.len();
            keys.retain(|_, at| live(at));
            self.entries -= before - keys.len();
            if keys.len() >= self.per_peer {
                return false;
            }
        }
        if self.entries >= self.rate_limit_cap() {
            self.prune(now, window);
            self.evict_departed();
            if self.entries >= self.rate_limit_cap() {
                return false;
            }
        }
        if self
            .limits
            .entry(peer)
            .or_default()
            .insert(key, now)
            .is_none()
        {
            self.entries += 1;
        }
        true
    }

    fn prune(&mut self, now: Instant, window: Duration) {
        for keys in self.limits.values_mut() {
            keys.retain(|_, at| now.saturating_duration_since(*at) < window);
        }
        self.limits.retain(|_, keys| !keys.is_empty());
        self.entries = self.limits.values().map(HashMap::len).sum();
        let limits = &self.limits;
        self.departed.retain(|peer, _| limits.contains_key(peer));
        self.pruned_at = Some(now);
    }

    /// Under pressure, after expired entries: departed peers' entries,
    /// oldest departure first, until one entry fits. A connected peer's
    /// entries are never evicted.
    fn evict_departed(&mut self) {
        let mut order: Vec<(Instant, PeerId)> = self
            .departed
            .iter()
            .map(|(peer, at)| (*at, *peer))
            .collect();
        order.sort_unstable_by_key(|(at, _)| *at);
        for (_, peer) in order {
            if self.entries < self.rate_limit_cap() {
                break;
            }
            self.departed.remove(&peer);
            if let Some(keys) = self.limits.remove(&peer) {
                self.entries -= keys.len();
            }
        }
    }
}

/// The sender's signature on a Timeout, checked as the engine checks it
/// (H2-v4 timeout domain, the set's key at the sender's index). Returns the
/// key that verified, so the engine can skip a second check only while that
/// key is still the sender's. Meant for a blocking thread.
///
/// `keys` must be the committee that governs the Timeout's view
/// ([`Committees::for_view`]): a result 1 is a verdict against that
/// committee. On Profile 1, the only line that serves the protocol, it is
/// the genesis set for every view (AM5).
pub fn verify_timeout_signature(
    identity: H2V4ChainIdentity,
    keys: &[BlsPublicKey],
    envelope: &H2V4Envelope,
) -> Option<[u8; 48]> {
    let H2Message::Timeout(timeout) = &envelope.message else {
        return None;
    };
    let key = keys.get(usize::try_from(timeout.sender).ok()?)?;
    let profile = ConsensusSigningProfile::H2V4(identity);
    profile
        .verify_single(
            key,
            &profile.timeout_message(timeout.view),
            &timeout.signature,
        )
        .then(|| key.to_bytes())
}

/// The delivered-set key of an H2 message: the hash of its canonical
/// encoding, so a copy from either gossip topic and one from rpc agree.
pub fn delivered_key(message: &H2Message) -> Option<B256> {
    encode_message(message).ok().map(keccak256)
}

/// Timeouts handed to the engine by any path, and when. Kept apart from
/// gossip's duplicate handling. An entry lives `ttl` (`base_eff / 2`): the
/// engine may have discarded the copy (a future view outside its buffer),
/// so the next re-send, one `base_eff` later, is handed over again.
#[derive(Debug)]
pub struct DeliveredSet {
    ttl: Duration,
    at: HashMap<B256, Instant>,
    order: VecDeque<(B256, Instant)>,
}

impl DeliveredSet {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            at: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Follows the live `base_eff / 2`.
    pub fn set_ttl(&mut self, ttl: Duration) {
        self.ttl = ttl;
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Records `id` as delivered at `now`; true when it was not (or its
    /// entry expired), i.e. the caller hands the message to the engine.
    pub fn note(&mut self, id: B256, now: Instant) -> bool {
        while let Some((old, at)) = self.order.front().copied() {
            if now.saturating_duration_since(at) < self.ttl && self.order.len() < DELIVERED_CAP {
                break;
            }
            self.order.pop_front();
            if self.at.get(&old) == Some(&at) {
                self.at.remove(&old);
            }
        }
        let fresh = self
            .at
            .get(&id)
            .is_none_or(|at| now.saturating_duration_since(*at) >= self.ttl);
        if fresh {
            self.at.insert(id, now);
            self.order.push_back((id, now));
        }
        fresh
    }

    /// Whether `id` is delivered at `now`.
    pub fn contains(&self, id: &B256, now: Instant) -> bool {
        self.at
            .get(id)
            .is_some_and(|at| now.saturating_duration_since(*at) < self.ttl)
    }

    pub fn len(&self) -> usize {
        self.at.len()
    }

    pub fn is_empty(&self) -> bool {
        self.at.is_empty()
    }
}

/// The sender's view of its peers.
#[derive(Debug, Default)]
pub struct ConsensusMsgSender {
    /// Peers skipped: `None` until they reconnect (no protocol), `Some(t)`
    /// until `t` as well (sends left unanswered).
    unsupported: HashMap<PeerId, Option<Instant>>,
    /// Peers that answered 0: they take the protocol.
    supported: HashSet<PeerId>,
    /// Sends without a reply in a row, and when the last one was counted.
    failures: HashMap<PeerId, (u32, Instant)>,
    /// Requests sent.
    pub sent: u64,
}

impl ConsensusMsgSender {
    /// A send's outcome. `unsupported`: the peer does not list the protocol.
    /// `answer`: the result byte, `None` for no reply. Only an answer 0
    /// marks a peer as taking it; 1 and 2 do not.
    pub fn on_sent(
        &mut self,
        peer: PeerId,
        answer: Option<u8>,
        unsupported: bool,
        now: Instant,
        retry_after: Duration,
    ) {
        if unsupported {
            self.mark_unsupported(peer, None);
            return;
        }
        match answer {
            Some(code) => {
                self.failures.remove(&peer);
                if code == RESULT_TAKEN {
                    self.supported.insert(peer);
                }
            }
            None => {
                // The Timeouts of a whole committee may be open at once: one
                // pause of the peer fails them all and counts once.
                let (failures, counted_at) = self.failures.entry(peer).or_insert((0, now));
                if *failures > 0 && now.duration_since(*counted_at) < CONSENSUS_MSG_REPLY_TIMEOUT {
                    return;
                }
                *failures += 1;
                *counted_at = now;
                if *failures >= MAX_SEND_FAILURES {
                    self.mark_unsupported(peer, Some(now + retry_after));
                }
            }
        }
    }

    fn mark_unsupported(&mut self, peer: PeerId, until: Option<Instant>) {
        self.supported.remove(&peer);
        self.failures.remove(&peer);
        self.unsupported.insert(peer, until);
    }

    /// Forgets what a disconnected peer was known to speak.
    pub fn forget_peer(&mut self, peer: &PeerId) {
        self.unsupported.remove(peer);
        self.supported.remove(peer);
        self.failures.remove(peer);
    }

    /// The peers of `peers` a message goes to.
    pub fn targets(
        &mut self,
        peers: impl IntoIterator<Item = PeerId>,
        now: Instant,
    ) -> Vec<PeerId> {
        self.unsupported
            .retain(|_, until| until.is_none_or(|until| now < until));
        peers
            .into_iter()
            .filter(|peer| !self.unsupported.contains_key(peer))
            .collect()
    }

    /// Whether `peer` answered 0 since it connected.
    pub fn supports(&self, peer: &PeerId) -> bool {
        self.supported.contains(peer)
    }

    pub fn supported_peers(&self) -> usize {
        self.supported.len()
    }
}

#[cfg(test)]
mod tests;
