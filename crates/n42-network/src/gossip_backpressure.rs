//! PROTOTYPE (proto/gossip-backpressure, not for merge; coordinator ruling
//! 2026-12-17, G1 Option A): per-peer backpressure on the gossipsub inbound
//! substream, below gossipsub.
//!
//! gossipsub (rust-libp2p 6348a0be) sends IDONTWANT and marks a message seen
//! before the application sees it (behaviour.rs:1952, :1984), so a budget in
//! the application would be a drop after the seen mark. Here the budget sits
//! under gossipsub instead: every inbound substream of a connection is
//! wrapped; the one that negotiates `/meshsub/` is read through a token
//! bucket keyed by the remote's `PeerId` (shared by all its connections and
//! substreams, so a new substream gets no fresh bucket). Over budget, a read
//! returns `Pending` and wakes when tokens are back: nothing is dropped,
//! nothing is marked seen early, the peer's bytes wait in the muxer and its
//! sender feels flow control. Other substreams (block fetch, status, direct
//! consensus streams, request-response) are never throttled.
//!
//! The budget is in bytes: the substream carries length-prefixed gossipsub
//! RPCs and the wrapper does not parse them. Off unless
//! `N42_GOSSIP_BACKPRESSURE=<bytes per second>:<burst bytes>` is set.

use futures::{AsyncRead, AsyncWrite};
use libp2p::{
    Multiaddr, PeerId,
    core::{
        Endpoint,
        muxing::{StreamMuxer, StreamMuxerEvent},
        transport::PortUse,
    },
    gossipsub,
    swarm::{
        ConnectionDenied, ConnectionId, FromSwarm, NetworkBehaviour, THandler, THandlerInEvent,
        THandlerOutEvent, ToSwarm,
    },
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

const MESHSUB: &[u8] = b"/meshsub/";
const MULTISTREAM: &[u8] = b"/multistream/1.0.0";

/// An unsigned LEB128 length prefix (multistream-select framing): the value
/// and the bytes it took, or `None` when incomplete or malformed.
fn read_uvarint(data: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0usize;
    for (i, byte) in data.iter().take(9).enumerate() {
        value |= usize::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// The budget: refill rate and bucket size, in bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    pub bytes_per_sec: f64,
    pub burst_bytes: f64,
}

impl Budget {
    /// `N42_GOSSIP_BACKPRESSURE=<bytes per second>:<burst bytes>`; `None`
    /// (off) when unset or malformed.
    pub fn from_env() -> Option<Self> {
        Self::parse(&std::env::var("N42_GOSSIP_BACKPRESSURE").ok()?)
    }

    /// `N42_GOSSIP_OWN_BUDGET=<messages per second>:<burst messages>`: the
    /// own-signed lane per peer. Off when unset.
    pub fn own_from_env() -> Option<Self> {
        Self::parse(&std::env::var("N42_GOSSIP_OWN_BUDGET").ok()?)
    }

    /// `N42_GOSSIP_MSG_BUDGET=<messages per second>:<burst messages>`: the
    /// per-message budget in the gossipsub inbound transform. Off when unset.
    pub fn messages_from_env() -> Option<Self> {
        Self::parse(&std::env::var("N42_GOSSIP_MSG_BUDGET").ok()?)
    }

    fn parse(raw: &str) -> Option<Self> {
        let (rate, burst) = raw.split_once(':')?;
        let budget = Self {
            bytes_per_sec: rate.trim().parse().ok()?,
            burst_bytes: burst.trim().parse().ok()?,
        };
        (budget.bytes_per_sec > 0.0 && budget.burst_bytes >= 1.0).then_some(budget)
    }
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    at: Instant,
    /// Longest single wait this peer's reads saw (metric and test hook).
    longest_wait: Duration,
    waiting_since: Option<Instant>,
}

/// The token buckets of all peers, shared by every connection.
#[derive(Debug, Clone)]
pub struct Buckets {
    budget: Budget,
    wait_metric: &'static str,
    peers: Arc<Mutex<HashMap<PeerId, Bucket>>>,
}

impl Buckets {
    pub fn new(budget: Budget) -> Self {
        Self::with_metric(budget, "n42_gossip_backpressure_wait_ms")
    }

    fn with_metric(budget: Budget, wait_metric: &'static str) -> Self {
        Self {
            budget,
            wait_metric,
            peers: Arc::default(),
        }
    }

    /// How many bytes `peer` may read now (at most `want`), or how long until
    /// one byte is available.
    fn grant(&self, peer: &PeerId, want: usize, now: Instant) -> Result<usize, Duration> {
        let mut peers = self.peers.lock().unwrap_or_else(|p| p.into_inner());
        let bucket = peers.entry(*peer).or_insert(Bucket {
            tokens: self.budget.burst_bytes,
            at: now,
            longest_wait: Duration::ZERO,
            waiting_since: None,
        });
        let elapsed = now.saturating_duration_since(bucket.at).as_secs_f64();
        bucket.tokens =
            (bucket.tokens + elapsed * self.budget.bytes_per_sec).min(self.budget.burst_bytes);
        bucket.at = now;
        if bucket.tokens >= 1.0 {
            if let Some(since) = bucket.waiting_since.take() {
                let waited = now.saturating_duration_since(since);
                bucket.longest_wait = bucket.longest_wait.max(waited);
                metrics::histogram!(self.wait_metric).record(waited.as_secs_f64() * 1000.0);
            }
            Ok(want.min(bucket.tokens as usize).max(1))
        } else {
            bucket.waiting_since.get_or_insert(now);
            let missing = 1.0 - bucket.tokens;
            Err(Duration::from_secs_f64(missing / self.budget.bytes_per_sec)
                .max(Duration::from_millis(1)))
        }
    }

    fn debit(&self, peer: &PeerId, read: usize) {
        if let Some(bucket) = self
            .peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(peer)
        {
            bucket.tokens -= read as f64;
        }
    }

    /// The longest single read wait `peer` has seen.
    pub fn longest_wait(&self, peer: &PeerId) -> Duration {
        self.peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(peer)
            .map_or(Duration::ZERO, |b| b.longest_wait)
    }
}

/// A connection's muxer whose inbound gossipsub substream is throttled.
pub struct ThrottledMuxer<M> {
    inner: M,
    peer: PeerId,
    buckets: Buckets,
}

impl<M> ThrottledMuxer<M> {
    pub fn new(inner: M, peer: PeerId, buckets: Buckets) -> Self {
        Self {
            inner,
            peer,
            buckets,
        }
    }
}

impl<M> StreamMuxer for ThrottledMuxer<M>
where
    M: StreamMuxer + Unpin,
    M::Substream: Unpin,
{
    type Substream = Throttled<M::Substream>;
    type Error = M::Error;

    fn poll_inbound(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::Substream, Self::Error>> {
        let this = &mut *self;
        Pin::new(&mut this.inner)
            .poll_inbound(cx)
            .map_ok(|inner| Throttled::new(inner, Some((this.peer, this.buckets.clone()))))
    }

    fn poll_outbound(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::Substream, Self::Error>> {
        Pin::new(&mut self.inner)
            .poll_outbound(cx)
            .map_ok(|inner| Throttled::new(inner, None))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<StreamMuxerEvent, Self::Error>> {
        Pin::new(&mut self.inner).poll(cx)
    }
}

enum Mode {
    /// Inbound, protocol not negotiated yet: the bytes this side has written
    /// and not yet parsed (multistream-select replies).
    Sniffing(Vec<u8>),
    /// Inbound gossipsub: every read goes through the peer's bucket.
    Gossip,
    /// Outbound, or inbound of another protocol: untouched.
    Plain,
}

/// A substream; reads of an inbound gossipsub substream are throttled.
pub struct Throttled<S> {
    inner: S,
    mode: Mode,
    owner: Option<(PeerId, Buckets)>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> Throttled<S> {
    fn new(inner: S, owner: Option<(PeerId, Buckets)>) -> Self {
        let mode = if owner.is_some() {
            Mode::Sniffing(Vec::new())
        } else {
            Mode::Plain
        };
        Self {
            inner,
            mode,
            owner,
            sleep: None,
        }
    }

    /// Classifies the substream by what THIS side (the listener) wrote
    /// during multistream-select: the listener echoes the one protocol it
    /// accepts and answers `na` to every refused proposal, so the first
    /// echoed line other than the multistream header and `na` is the
    /// negotiated protocol. The dialer's proposals cannot steer this (any
    /// number of refused ones first only produce `na` lines).
    fn sniff_written(&mut self, wrote: &[u8]) {
        let Mode::Sniffing(pending) = &mut self.mode else {
            return;
        };
        pending.extend_from_slice(wrote);
        loop {
            let Some((len, prefix)) = read_uvarint(pending) else {
                return;
            };
            let Some(line) = pending.get(prefix..prefix + len) else {
                return;
            };
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            // Only an echoed single protocol line decides (rs re-review B3):
            // the header, `na`, an `ls` reply (a nested list, which does not
            // start with '/' and holds inner newlines) or anything else
            // keeps the stream unclassified.
            if line == MULTISTREAM || !line.starts_with(b"/") || line.contains(&b'\n') {
                pending.drain(..prefix + len);
                continue;
            }
            self.mode = if line.starts_with(MESHSUB) {
                Mode::Gossip
            } else {
                Mode::Plain
            };
            return;
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Throttled<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let mut limit = buf.len();
        if let (Mode::Gossip, Some((peer, buckets))) = (&this.mode, &this.owner) {
            if let Some(sleep) = this.sleep.as_mut() {
                if sleep.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                this.sleep = None;
            }
            match buckets.grant(peer, buf.len(), Instant::now()) {
                Ok(granted) => limit = granted,
                Err(wait) => {
                    let mut sleep = Box::pin(tokio::time::sleep(wait));
                    // Registers the waker; the read resumes when it fires.
                    let _ = sleep.as_mut().poll(cx);
                    this.sleep = Some(sleep);
                    return Poll::Pending;
                }
            }
        }
        let read = match Pin::new(&mut this.inner).poll_read(cx, &mut buf[..limit]) {
            Poll::Ready(Ok(read)) => read,
            other => return other,
        };
        match &this.mode {
            Mode::Gossip => {
                if let Some((peer, buckets)) = &this.owner {
                    buckets.debit(peer, read);
                }
            }
            Mode::Sniffing(_) | Mode::Plain => {}
        }
        Poll::Ready(Ok(read))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Throttled<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let (Poll::Ready(Ok(wrote)), Mode::Sniffing(_)) = (&polled, &this.mode) {
            this.sniff_written(&buf[..*wrote]);
        }
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

// ---------------------------------------------------------------------------
// Layer 2: an exact per-message budget before the seen mark.
//
// gossipsub runs `DataTransform::inbound_transform` (behaviour.rs:1931)
// before IDONTWANT (:1952) and the seen mark (:1984); an `Err` there goes to
// `handle_invalid_message(.., TransformFailed)`: no seen mark, no IDONTWANT,
// no forward, so the same message from an honest peer is still taken. The
// transform is not told the sender, so `PeerTagged` (an outer behaviour)
// records the peer of each handler event - one event is one RPC from one
// peer - before it delegates. An over-budget message is still delivered to
// the local node (`PeerTagged::poll` emits it as a gossipsub message with a
// local id), so only the forward is refused. The Err counts as an invalid
// delivery in gossipsub's peer score; release 1 makes that score-neutral by
// setting the invalid-message weight to 0 on the scored topics while the
// budget is on (coordinator ruling 2026-12-17), see `transport.rs`.
// ---------------------------------------------------------------------------

/// Over-budget messages held for local delivery; beyond this they are left
/// to the honest copies from other members (counted).
const LOCAL_DELIVERY_CAP: usize = 4096;

/// Prefix of the id under which an over-budget message is delivered locally;
/// the router's id follows it.
const LOCAL_PREFIX: &[u8] = b"n42-local-over-budget/";

type Overflow = Arc<Mutex<std::collections::VecDeque<(PeerId, gossipsub::Message)>>>;

/// Reads `(kind, view, signer index)` from a message body without decoding
/// its signature or certificates (rs review M: the budget is checked first,
/// this runs only once the relay bucket is empty); `None` when the message
/// has no single signer.
pub type SignerOf =
    Arc<dyn Fn(&gossipsub::TopicHash, &[u8]) -> Option<(u8, u64, u32)> + Send + Sync>;

/// The own-signed lane (coordinator ruling 2026-12-17): when a peer's relay
/// bucket is empty, a message whose signer index equals the index mapped to
/// that peer is charged to a small bucket of its own, sized for one member's
/// own output, at most one copy per (kind, view) per peer (rs review), so
/// relayed traffic never crowds out a member's own messages. A wrong
/// peer -> index mapping only costs that member the preference.
#[derive(Clone)]
pub struct OwnLane {
    pub signer_of: SignerOf,
    pub index_of: HashMap<PeerId, u32>,
    pub budget: Budget,
}

/// (kind, view) pairs already charged to a peer's own lane, bounded FIFO.
const OWN_CHARGED_CAP: usize = 256;

/// Per peer: the (kind, view) pairs charged, as a set and in FIFO order.
type Charged = (HashSet<(u8, u64)>, VecDeque<(u8, u64)>);

struct OwnLaneState {
    signer_of: SignerOf,
    index_of: HashMap<PeerId, u32>,
    buckets: Buckets,
    charged: HashMap<PeerId, Charged>,
}

/// The gossipsub inbound transform with the per-peer message budget.
#[derive(Clone)]
pub struct BudgetTransform {
    current: Arc<Mutex<Option<PeerId>>>,
    budget: Option<Buckets>,
    /// The topics the budget applies to (rs review B2: consensus only);
    /// empty = none.
    topics: Arc<Mutex<HashSet<gossipsub::TopicHash>>>,
    own: Arc<Mutex<Option<OwnLaneState>>>,
    overflow: Overflow,
}

impl BudgetTransform {
    pub fn new(budget: Option<Budget>) -> Self {
        Self {
            current: Arc::default(),
            budget: budget.map(|b| Buckets::with_metric(b, "n42_gossip_msg_budget_gap_ms")),
            topics: Arc::default(),
            own: Arc::default(),
            overflow: Arc::default(),
        }
    }

    pub fn is_on(&self) -> bool {
        self.budget.is_some()
    }

    /// Sets the topics the budget applies to; every other topic is never
    /// budgeted (blocks, transactions and blobs keep flowing).
    pub fn set_budget_topics(&self, topics: impl IntoIterator<Item = gossipsub::TopicHash>) {
        *self.topics.lock().unwrap_or_else(|p| p.into_inner()) = topics.into_iter().collect();
    }

    /// Installs (or replaces) the own-signed lane.
    pub fn set_own_lane(&self, lane: OwnLane) {
        *self.own.lock().unwrap_or_else(|p| p.into_inner()) = Some(OwnLaneState {
            signer_of: lane.signer_of,
            index_of: lane.index_of,
            buckets: Buckets::with_metric(lane.budget, "n42_gossip_own_lane_gap_ms"),
            charged: HashMap::new(),
        });
    }

    /// Charges one message from `peer` to its own-signed lane if it is one
    /// of the peer's own messages, the first of its (kind, view), and the
    /// lane has room.
    fn own_lane_takes(&self, peer: &PeerId, message: &gossipsub::Message, now: Instant) -> bool {
        let mut own = self.own.lock().unwrap_or_else(|p| p.into_inner());
        let Some(lane) = own.as_mut() else {
            return false;
        };
        let Some(index) = lane.index_of.get(peer).copied() else {
            return false;
        };
        let Some((kind, view, signer)) = (lane.signer_of)(&message.topic, &message.data) else {
            return false;
        };
        if signer != index {
            return false;
        }
        let (set, order) = lane.charged.entry(*peer).or_default();
        if set.contains(&(kind, view)) {
            metrics::counter!("n42_gossip_own_lane_repeat_total").increment(1);
            return false;
        }
        if lane.buckets.grant(peer, 1, now).is_err() {
            metrics::counter!("n42_gossip_own_lane_full_total").increment(1);
            return false;
        }
        lane.buckets.debit(peer, 1);
        set.insert((kind, view));
        order.push_back((kind, view));
        if order.len() > OWN_CHARGED_CAP
            && let Some(old) = order.pop_front()
        {
            set.remove(&old);
        }
        metrics::counter!("n42_gossip_own_lane_total").increment(1);
        true
    }
}

impl gossipsub::DataTransform for BudgetTransform {
    fn inbound_transform(
        &self,
        raw: gossipsub::RawMessage,
    ) -> Result<gossipsub::Message, io::Error> {
        let message = gossipsub::Message {
            source: raw.source,
            data: raw.data,
            sequence_number: raw.sequence_number,
            topic: raw.topic,
        };
        let Some(buckets) = &self.budget else {
            return Ok(message);
        };
        let Some(peer) = *self.current.lock().unwrap_or_else(|p| p.into_inner()) else {
            return Ok(message);
        };
        if !self
            .topics
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&message.topic)
        {
            return Ok(message);
        }
        // The relay bucket first: no decode at all while it has room.
        let now = Instant::now();
        if buckets.grant(&peer, 1, now).is_ok() {
            buckets.debit(&peer, 1);
            return Ok(message);
        }
        if self.own_lane_takes(&peer, &message, now) {
            return Ok(message);
        }
        // Distinct from verification failures (n42_profile1_gossip_validation_total).
        metrics::counter!("n42_gossip_over_budget_total").increment(1);
        let mut overflow = self.overflow.lock().unwrap_or_else(|p| p.into_inner());
        if overflow.len() < LOCAL_DELIVERY_CAP {
            overflow.push_back((peer, message));
        } else {
            metrics::counter!("n42_gossip_over_budget_local_full_total").increment(1);
        }
        Err(io::Error::other("n42 per-peer gossip budget exceeded"))
    }

    fn outbound_transform(
        &self,
        _topic: &gossipsub::TopicHash,
        data: Vec<u8>,
    ) -> Result<Vec<u8>, io::Error> {
        Ok(data)
    }
}

type Inner = gossipsub::Behaviour<BudgetTransform>;

/// gossipsub, told the sender of each RPC before it handles it.
pub struct PeerTagged {
    inner: Inner,
    transform: BudgetTransform,
    current: Arc<Mutex<Option<PeerId>>>,
    overflow: Overflow,
    /// The router's message-id function and seen TTL.
    config: gossipsub::Config,
    /// Ids this node published or has had delivered, for the router's seen
    /// TTL (`duplicate_cache_time`): the local over-budget path skips them,
    /// because it runs before the router's own seen check.
    seen: HashSet<gossipsub::MessageId>,
    /// Ids delivered on the local over-budget path, with the node's verdict
    /// once reported (rs review B1): when the router later delivers the same
    /// message from another peer, the wrapper reports that verdict itself
    /// (so the router forwards or drops it) and the node does not see it
    /// twice.
    local: HashMap<gossipsub::MessageId, Option<gossipsub::MessageAcceptance>>,
    /// Router copies of locally delivered messages whose verdict has not
    /// been reported yet (rs re-review): held until it is, then settled
    /// with it, so the node never sees the message twice.
    parked: HashMap<gossipsub::MessageId, PeerId>,
    /// Expiry order of `seen`, `local` and `parked`.
    order: VecDeque<(Instant, gossipsub::MessageId)>,
}

/// Hard cap on remembered ids, whatever the TTL.
const SEEN_CAP: usize = 1 << 20;

impl PeerTagged {
    pub fn new(
        authenticity: gossipsub::MessageAuthenticity,
        config: gossipsub::Config,
        transform: BudgetTransform,
    ) -> Result<Self, &'static str> {
        let current = transform.current.clone();
        let overflow = transform.overflow.clone();
        let handle = transform.clone();
        Ok(Self {
            transform: handle,
            inner: gossipsub::Behaviour::new_with_transform(
                authenticity,
                config.clone(),
                transform,
            )?,
            current,
            overflow,
            config,
            seen: HashSet::new(),
            local: HashMap::new(),
            parked: HashMap::new(),
            order: VecDeque::new(),
        })
    }

    /// Installs the own-signed lane (see [`OwnLane`]); a no-op for the
    /// router while the message budget is off.
    pub fn set_own_lane(&self, lane: OwnLane) {
        self.transform.set_own_lane(lane);
    }

    /// The topics the message budget applies to.
    pub fn set_budget_topics(&self, topics: impl IntoIterator<Item = gossipsub::TopicHash>) {
        self.transform.set_budget_topics(topics);
    }

    /// `gossipsub::Behaviour::publish`, remembering the id so a copy handed
    /// back by an over-budget peer is not delivered locally.
    pub fn publish(
        &mut self,
        topic: impl Into<gossipsub::TopicHash>,
        data: impl Into<Vec<u8>>,
    ) -> Result<gossipsub::MessageId, gossipsub::PublishError> {
        let id = self.inner.publish(topic, data)?;
        self.remember(id.clone(), Instant::now());
        Ok(id)
    }

    /// `gossipsub::Behaviour::report_message_validation_result`; for a
    /// locally delivered over-budget message it records the verdict instead
    /// (the router does not hold that message).
    pub fn report_message_validation_result(
        &mut self,
        msg_id: &gossipsub::MessageId,
        propagation_source: &PeerId,
        acceptance: gossipsub::MessageAcceptance,
    ) -> bool {
        if let Some(real) = msg_id.0.strip_prefix(LOCAL_PREFIX) {
            let real = gossipsub::MessageId::new(real);
            if let Some(verdict) = self.local.get_mut(&real) {
                *verdict = Some(acceptance);
            }
            if let Some(source) = self.parked.remove(&real) {
                metrics::counter!("n42_gossip_over_budget_router_copy_settled_total").increment(1);
                return self
                    .inner
                    .report_message_validation_result(&real, &source, acceptance);
            }
            return false;
        }
        self.inner
            .report_message_validation_result(msg_id, propagation_source, acceptance)
    }

    /// Records `id`; false if it was already known.
    fn remember(&mut self, id: gossipsub::MessageId, now: Instant) -> bool {
        let ttl = self.config.duplicate_cache_time();
        while let Some((at, _)) = self.order.front() {
            if now.saturating_duration_since(*at) <= ttl && self.order.len() < SEEN_CAP {
                break;
            }
            if let Some((_, old)) = self.order.pop_front() {
                self.seen.remove(&old);
                self.local.remove(&old);
                // A parked router copy whose verdict never came: close the
                // router's pending entry explicitly (rs re-check).
                if let Some(source) = self.parked.remove(&old) {
                    self.inner.report_message_validation_result(
                        &old,
                        &source,
                        gossipsub::MessageAcceptance::Ignore,
                    );
                    metrics::counter!("n42_gossip_over_budget_parked_expired_total").increment(1);
                }
            }
        }
        if !self.seen.insert(id.clone()) {
            return false;
        }
        self.order.push_back((now, id));
        true
    }
}

impl std::ops::Deref for PeerTagged {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.inner
    }
}

impl std::ops::DerefMut for PeerTagged {
    fn deref_mut(&mut self) -> &mut Inner {
        &mut self.inner
    }
}

impl NetworkBehaviour for PeerTagged {
    type ConnectionHandler = <Inner as NetworkBehaviour>::ConnectionHandler;
    type ToSwarm = gossipsub::Event;

    fn handle_pending_inbound_connection(
        &mut self,
        id: ConnectionId,
        local: &Multiaddr,
        remote: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        self.inner
            .handle_pending_inbound_connection(id, local, remote)
    }

    fn handle_established_inbound_connection(
        &mut self,
        id: ConnectionId,
        peer: PeerId,
        local: &Multiaddr,
        remote: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner
            .handle_established_inbound_connection(id, peer, local, remote)
    }

    fn handle_pending_outbound_connection(
        &mut self,
        id: ConnectionId,
        peer: Option<PeerId>,
        addresses: &[Multiaddr],
        role: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        self.inner
            .handle_pending_outbound_connection(id, peer, addresses, role)
    }

    fn handle_established_outbound_connection(
        &mut self,
        id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        role: Endpoint,
        port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner
            .handle_established_outbound_connection(id, peer, addr, role, port_use)
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        self.inner.on_swarm_event(event)
    }

    fn on_connection_handler_event(
        &mut self,
        peer: PeerId,
        id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        *self.current.lock().unwrap_or_else(|p| p.into_inner()) = Some(peer);
        self.inner.on_connection_handler_event(peer, id, event);
        *self.current.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        let now = Instant::now();
        loop {
            let next = self
                .overflow
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front();
            let Some((peer, message)) = next else { break };
            let real = self.config.message_id(&message);
            if !self.remember(real.clone(), now) {
                metrics::counter!("n42_gossip_over_budget_local_known_total").increment(1);
                continue;
            }
            self.local.insert(real.clone(), None);
            metrics::counter!("n42_gossip_over_budget_local_delivered_total").increment(1);
            let mut local_id = LOCAL_PREFIX.to_vec();
            local_id.extend_from_slice(&real.0);
            return Poll::Ready(ToSwarm::GenerateEvent(gossipsub::Event::Message {
                propagation_source: peer,
                message_id: gossipsub::MessageId(local_id),
                message,
            }));
        }
        loop {
            let polled = self.inner.poll(cx);
            if let Poll::Ready(ToSwarm::GenerateEvent(gossipsub::Event::Message {
                propagation_source,
                message_id,
                ..
            })) = &polled
            {
                self.remember(message_id.clone(), now);
                match self.local.get(message_id) {
                    // Already delivered on the local path and judged: settle
                    // the router's copy with that verdict, do not deliver it
                    // again.
                    Some(Some(verdict)) => {
                        let (id, source, verdict) =
                            (message_id.clone(), *propagation_source, *verdict);
                        self.inner
                            .report_message_validation_result(&id, &source, verdict);
                        metrics::counter!("n42_gossip_over_budget_router_copy_settled_total")
                            .increment(1);
                        continue;
                    }
                    // Without validation the router forwarded already.
                    Some(None) if !self.config.validate_messages() => {
                        metrics::counter!("n42_gossip_over_budget_router_copy_settled_total")
                            .increment(1);
                        continue;
                    }
                    // Verdict still pending: park the router's copy until it
                    // is reported.
                    Some(None) => {
                        self.parked.insert(message_id.clone(), *propagation_source);
                        continue;
                    }
                    _ => {}
                }
            }
            return polled;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{AsyncReadExt, io::Cursor};

    fn budget(rate: f64, burst: f64) -> Buckets {
        Buckets::new(Budget {
            bytes_per_sec: rate,
            burst_bytes: burst,
        })
    }

    #[test]
    fn the_budget_parses_and_is_off_when_malformed() {
        assert_eq!(
            Budget::parse("262144:1048576"),
            Some(Budget {
                bytes_per_sec: 262144.0,
                burst_bytes: 1048576.0
            })
        );
        assert_eq!(Budget::parse("0:10"), None);
        assert_eq!(Budget::parse("10"), None);
        assert_eq!(Budget::parse("x:y"), None);
    }

    #[test]
    fn a_bucket_grants_its_burst_then_waits_for_refill() {
        let buckets = budget(1000.0, 100.0);
        let peer = PeerId::random();
        let t0 = Instant::now();
        assert_eq!(buckets.grant(&peer, 500, t0), Ok(100));
        buckets.debit(&peer, 100);
        let wait = buckets.grant(&peer, 10, t0).unwrap_err();
        assert!(wait <= Duration::from_millis(2), "{wait:?}");
        // 50 ms later: 50 bytes refilled.
        assert_eq!(
            buckets.grant(&peer, 500, t0 + Duration::from_millis(50)),
            Ok(50)
        );
    }

    #[test]
    fn the_bucket_is_per_peer_not_per_substream() {
        let buckets = budget(1000.0, 100.0);
        let peer = PeerId::random();
        let t0 = Instant::now();
        buckets.grant(&peer, 100, t0).unwrap();
        buckets.debit(&peer, 100);
        // A second substream of the same peer finds the same empty bucket.
        assert!(buckets.clone().grant(&peer, 1, t0).is_err());
        // Another peer is untouched.
        assert_eq!(buckets.grant(&PeerId::random(), 100, t0), Ok(100));
    }

    /// A substream as the listener sees it: the dialer's bytes to read, and
    /// what this side writes.
    struct TestIo {
        read: Cursor<Vec<u8>>,
        written: Vec<u8>,
    }

    impl AsyncRead for TestIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.read).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for TestIo {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.written.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn line(text: &str) -> Vec<u8> {
        let mut bytes = vec![text.len() as u8 + 1];
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(b'\n');
        bytes
    }

    /// An inbound substream after multistream-select in which this side
    /// (the listener) wrote `replies`; `payload` dialer bytes remain to read.
    async fn listener(
        replies: &[&str],
        payload: Vec<u8>,
        owner: Option<(PeerId, Buckets)>,
    ) -> Throttled<TestIo> {
        use futures::AsyncWriteExt;
        let mut stream = Throttled::new(
            TestIo {
                read: Cursor::new(payload),
                written: Vec::new(),
            },
            owner,
        );
        for reply in replies {
            stream.write_all(&line(reply)).await.unwrap();
        }
        stream
    }

    const ACCEPT_MESHSUB: &[&str] = &["/multistream/1.0.0", "/meshsub/1.1.0"];

    #[tokio::test]
    async fn an_inbound_meshsub_substream_is_read_at_the_budget_rate() {
        let buckets = budget(10_000.0, 1_000.0);
        let peer = PeerId::random();
        let mut stream = listener(
            ACCEPT_MESHSUB,
            vec![7; 20_000],
            Some((peer, buckets.clone())),
        )
        .await;
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        assert_eq!(out.len(), 20_000, "nothing dropped");
        let took = start.elapsed();
        // About (20,000 - 1,000 burst) / 10,000 per second.
        assert!(
            took >= Duration::from_millis(1_800) && took <= Duration::from_millis(2_600),
            "{took:?}"
        );
    }

    /// rs review B3: refused proposals before `/meshsub/` (any number) do
    /// not escape the throttle, and dialer bytes that merely contain
    /// `/meshsub/` do not make another protocol's stream throttled.
    #[tokio::test]
    async fn the_class_follows_the_listener_reply_not_the_dialer_bytes() {
        let buckets = budget(10.0, 10.0);
        let peer = PeerId::random();
        let mut replies = vec!["/multistream/1.0.0"];
        replies.extend(std::iter::repeat_n("na", 300));
        replies.push("/meshsub/1.1.0");
        let stream = listener(&replies, Vec::new(), Some((peer, buckets.clone()))).await;
        assert!(matches!(stream.mode, Mode::Gossip));
        let mut data = b"/meshsub/1.1.0\n".repeat(10);
        data.extend(vec![7; 50_000]);
        let mut other = listener(
            &["/multistream/1.0.0", "/n42/block-direct/1"],
            data.clone(),
            Some((peer, buckets.clone())),
        )
        .await;
        assert!(matches!(other.mode, Mode::Plain));
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        other.read_to_end(&mut out).await.unwrap();
        assert_eq!(out.len(), data.len());
        assert!(start.elapsed() < Duration::from_millis(5));
    }

    /// rs re-review B3: an `ls` reply (a nested protocol list) before the
    /// accepted `/meshsub/` does not settle the class as Plain.
    #[tokio::test]
    async fn an_ls_reply_keeps_the_stream_unclassified() {
        use futures::AsyncWriteExt;
        let buckets = budget(10.0, 10.0);
        let peer = PeerId::random();
        let mut stream = listener(&["/multistream/1.0.0"], Vec::new(), Some((peer, buckets))).await;
        let mut inner = line("/meshsub/1.1.0");
        inner.extend(line("/ipfs/id/1.0.0"));
        let mut list = vec![inner.len() as u8 + 1];
        list.extend(inner);
        list.push(b'\n');
        stream.write_all(&list).await.unwrap();
        assert!(matches!(stream.mode, Mode::Sniffing(_)));
        stream.write_all(&line("/meshsub/1.1.0")).await.unwrap();
        assert!(matches!(stream.mode, Mode::Gossip));
    }

    #[tokio::test]
    async fn outbound_substreams_are_not_throttled() {
        let buckets = budget(10.0, 10.0);
        let mut outbound = Throttled::new(
            TestIo {
                read: Cursor::new(vec![7; 50_000]),
                written: Vec::new(),
            },
            None,
        );
        let _ = buckets;
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        outbound.read_to_end(&mut out).await.unwrap();
        assert_eq!(out.len(), 50_000);
        assert!(start.elapsed() < Duration::from_millis(5));
    }

    /// The coordinator's pass item: an honest burst of 3n + 4 consensus
    /// messages (n = 7: 25 messages of ~330 bytes on the wire) under the
    /// prototype's default budget is read with no wait at all.
    #[tokio::test]
    async fn an_honest_burst_of_3n_plus_4_messages_never_waits() {
        let buckets = budget(256.0 * 1024.0, 1024.0 * 1024.0);
        let peer = PeerId::random();
        let mut stream = listener(
            ACCEPT_MESHSUB,
            vec![7; 25 * 330],
            Some((peer, buckets.clone())),
        )
        .await;
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(5));
        assert_eq!(buckets.longest_wait(&peer), Duration::ZERO);
    }

    fn raw(topic: &gossipsub::TopicHash, data: Vec<u8>) -> gossipsub::RawMessage {
        gossipsub::RawMessage {
            source: None,
            data,
            sequence_number: None,
            topic: topic.clone(),
            signature: None,
            key: None,
            validated: false,
        }
    }

    fn transform_from(peer: PeerId, rate: f64, burst: f64) -> BudgetTransform {
        let transform = BudgetTransform::new(Some(Budget {
            bytes_per_sec: rate,
            burst_bytes: burst,
        }));
        *transform.current.lock().unwrap() = Some(peer);
        transform
    }

    /// rs review B2: only the configured (consensus) topics are budgeted.
    #[test]
    fn only_the_budget_topics_are_charged() {
        use gossipsub::DataTransform;
        let peer = PeerId::random();
        let consensus = gossipsub::TopicHash::from_raw("consensus");
        let blocks = gossipsub::TopicHash::from_raw("blocks");
        let transform = transform_from(peer, 0.001, 2.0);
        transform.set_budget_topics([consensus.clone()]);
        for _ in 0..50 {
            assert!(transform.inbound_transform(raw(&blocks, vec![1])).is_ok());
        }
        assert!(
            transform
                .inbound_transform(raw(&consensus, vec![1]))
                .is_ok()
        );
        assert!(
            transform
                .inbound_transform(raw(&consensus, vec![1]))
                .is_ok()
        );
        assert!(
            transform
                .inbound_transform(raw(&consensus, vec![1]))
                .is_err()
        );
        assert!(transform.inbound_transform(raw(&blocks, vec![1])).is_ok());
    }

    /// Ruling 2026-12-17 + rs review: once the relay bucket is empty a
    /// peer's own messages take its own lane, one copy per (kind, view);
    /// a relayed message (another signer) and a repeat do not.
    #[test]
    fn the_own_lane_takes_one_copy_per_kind_and_view_of_the_peers_own_messages() {
        use gossipsub::DataTransform;
        let peer = PeerId::random();
        let topic = gossipsub::TopicHash::from_raw("consensus");
        let transform = transform_from(peer, 0.001, 1.0);
        transform.set_budget_topics([topic.clone()]);
        transform.set_own_lane(OwnLane {
            // data = [kind, view, signer]
            signer_of: Arc::new(|_, d: &[u8]| Some((d[0], u64::from(d[1]), u32::from(d[2])))),
            index_of: HashMap::from([(peer, 4)]),
            budget: Budget {
                bytes_per_sec: 0.001,
                burst_bytes: 10.0,
            },
        });
        // Relay bucket: one message.
        assert!(
            transform
                .inbound_transform(raw(&topic, vec![2, 1, 9]))
                .is_ok()
        );
        // Relayed (signer 9): over budget.
        assert!(
            transform
                .inbound_transform(raw(&topic, vec![2, 1, 9]))
                .is_err()
        );
        // Own (signer 4): own lane, once per (kind, view).
        assert!(
            transform
                .inbound_transform(raw(&topic, vec![2, 1, 4]))
                .is_ok()
        );
        assert!(
            transform
                .inbound_transform(raw(&topic, vec![2, 1, 4]))
                .is_err()
        );
        assert!(
            transform
                .inbound_transform(raw(&topic, vec![3, 1, 4]))
                .is_ok()
        );
        assert!(
            transform
                .inbound_transform(raw(&topic, vec![2, 2, 4]))
                .is_ok()
        );
        // Over budget messages wait for local delivery, none dropped.
        assert_eq!(transform.overflow.lock().unwrap().len(), 2);
    }
}
