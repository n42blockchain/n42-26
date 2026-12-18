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
    collections::HashMap,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

/// How many leading bytes of an inbound substream are inspected for the
/// multistream-select protocol line before it is classed as not gossip.
const SNIFF_BYTES: usize = 256;
const MESHSUB: &[u8] = b"/meshsub/";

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
    /// Inbound, protocol not known yet: the leading bytes read so far.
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

    fn sniff(&mut self, read: &[u8]) {
        if let Mode::Sniffing(seen) = &mut self.mode {
            seen.extend_from_slice(&read[..read.len().min(SNIFF_BYTES)]);
            if seen.windows(MESHSUB.len()).any(|w| w == MESHSUB) {
                self.mode = Mode::Gossip;
            } else if seen.len() >= SNIFF_BYTES {
                self.mode = Mode::Plain;
            }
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
            Mode::Sniffing(_) => this.sniff(&buf[..read]),
            Mode::Plain => {}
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
        Pin::new(&mut self.inner).poll_write(cx, buf)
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

type Overflow = Arc<Mutex<std::collections::VecDeque<(PeerId, gossipsub::Message)>>>;

/// Reads the signer index of a message from its body (no signature check);
/// `None` when the message has no single signer.
pub type SignerOf = Arc<dyn Fn(&gossipsub::TopicHash, &[u8]) -> Option<u32> + Send + Sync>;

/// The own-signed lane (coordinator ruling 2026-12-17): a message whose
/// signer index equals the index mapped to the sending peer is charged to a
/// small bucket of its own, sized for one member's own output, and never
/// competes with the relayed traffic in the relay bucket. When the own
/// bucket is empty the message falls back to the relay bucket. A wrong
/// peer -> index mapping only costs that member the preference.
#[derive(Clone)]
pub struct OwnLane {
    pub signer_of: SignerOf,
    pub index_of: HashMap<PeerId, u32>,
    pub budget: Budget,
}

#[derive(Clone)]
struct OwnLaneState {
    signer_of: SignerOf,
    index_of: HashMap<PeerId, u32>,
    buckets: Buckets,
}

/// The gossipsub inbound transform with the per-peer message budget.
#[derive(Clone)]
pub struct BudgetTransform {
    current: Arc<Mutex<Option<PeerId>>>,
    budget: Option<Buckets>,
    own: Arc<Mutex<Option<OwnLaneState>>>,
    overflow: Overflow,
}

impl BudgetTransform {
    pub fn new(budget: Option<Budget>) -> Self {
        Self {
            current: Arc::default(),
            budget: budget.map(|b| Buckets::with_metric(b, "n42_gossip_msg_budget_gap_ms")),
            own: Arc::default(),
            overflow: Arc::default(),
        }
    }

    pub fn is_on(&self) -> bool {
        self.budget.is_some()
    }

    /// Installs (or replaces) the own-signed lane.
    pub fn set_own_lane(&self, lane: OwnLane) {
        *self.own.lock().unwrap_or_else(|p| p.into_inner()) = Some(OwnLaneState {
            signer_of: lane.signer_of,
            index_of: lane.index_of,
            buckets: Buckets::with_metric(lane.budget, "n42_gossip_own_lane_gap_ms"),
        });
    }

    /// Charges one message from `peer` to its own-signed lane if it is one
    /// of the peer's own messages and the lane has room.
    fn own_lane_takes(&self, peer: &PeerId, message: &gossipsub::Message, now: Instant) -> bool {
        let own = self.own.lock().unwrap_or_else(|p| p.into_inner());
        let Some(lane) = own.as_ref() else {
            return false;
        };
        let Some(index) = lane.index_of.get(peer) else {
            return false;
        };
        if (lane.signer_of)(&message.topic, &message.data) != Some(*index) {
            return false;
        }
        if lane.buckets.grant(peer, 1, now).is_ok() {
            lane.buckets.debit(peer, 1);
            metrics::counter!("n42_gossip_own_lane_total").increment(1);
            return true;
        }
        metrics::counter!("n42_gossip_own_lane_full_total").increment(1);
        false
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
        let now = Instant::now();
        if self.own_lane_takes(&peer, &message, now) {
            return Ok(message);
        }
        if buckets.grant(&peer, 1, now).is_ok() {
            buckets.debit(&peer, 1);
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
    local_ids: u64,
    /// The router's message-id function, to recognise copies already seen.
    config: gossipsub::Config,
    /// Ids this node published or has seen delivered (bounded, FIFO): the
    /// local over-budget path skips them, because it runs before the
    /// router's own seen check and would otherwise hand back duplicates and
    /// this node's own messages.
    seen: std::collections::HashSet<gossipsub::MessageId>,
    seen_order: std::collections::VecDeque<gossipsub::MessageId>,
}

/// How many recent ids the local over-budget path remembers.
const SEEN_CAP: usize = 1 << 16;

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
            local_ids: 0,
            config,
            seen: Default::default(),
            seen_order: Default::default(),
        })
    }

    /// Installs the own-signed lane (see [`OwnLane`]); a no-op for the
    /// router while the message budget is off.
    pub fn set_own_lane(&self, lane: OwnLane) {
        self.transform.set_own_lane(lane);
    }

    /// `gossipsub::Behaviour::publish`, remembering the id so a copy handed
    /// back by an over-budget peer is not delivered locally.
    pub fn publish(
        &mut self,
        topic: impl Into<gossipsub::TopicHash>,
        data: impl Into<Vec<u8>>,
    ) -> Result<gossipsub::MessageId, gossipsub::PublishError> {
        let id = self.inner.publish(topic, data)?;
        self.remember(id.clone());
        Ok(id)
    }

    /// Records `id`; false if it was already known.
    fn remember(&mut self, id: gossipsub::MessageId) -> bool {
        if !self.seen.insert(id.clone()) {
            return false;
        }
        self.seen_order.push_back(id);
        if self.seen_order.len() > SEEN_CAP
            && let Some(old) = self.seen_order.pop_front()
        {
            self.seen.remove(&old);
        }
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
        loop {
            let next = self
                .overflow
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front();
            let Some((peer, message)) = next else { break };
            if !self.remember(self.config.message_id(&message)) {
                metrics::counter!("n42_gossip_over_budget_local_known_total").increment(1);
                continue;
            }
            self.local_ids += 1;
            metrics::counter!("n42_gossip_over_budget_local_delivered_total").increment(1);
            return Poll::Ready(ToSwarm::GenerateEvent(gossipsub::Event::Message {
                propagation_source: peer,
                message_id: gossipsub::MessageId::from(format!(
                    "n42-local-over-budget/{}",
                    self.local_ids
                )),
                message,
            }));
        }
        let polled = self.inner.poll(cx);
        if let Poll::Ready(ToSwarm::GenerateEvent(gossipsub::Event::Message {
            message_id, ..
        })) = &polled
        {
            self.remember(message_id.clone());
        }
        polled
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

    fn negotiated(protocol: &str, payload: usize) -> Vec<u8> {
        let mut bytes = b"\x13/multistream/1.0.0\n".to_vec();
        bytes.push(protocol.len() as u8 + 1);
        bytes.extend_from_slice(protocol.as_bytes());
        bytes.push(b'\n');
        bytes.extend(std::iter::repeat_n(7u8, payload));
        bytes
    }

    #[tokio::test]
    async fn an_inbound_meshsub_substream_is_read_at_the_budget_rate() {
        let buckets = budget(10_000.0, 1_000.0);
        let peer = PeerId::random();
        let data = negotiated("/meshsub/1.1.0", 20_000);
        let total = data.len();
        let mut stream = Throttled::new(Cursor::new(data), Some((peer, buckets.clone())));
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        assert_eq!(out.len(), total, "nothing dropped");
        let took = start.elapsed();
        // About (20,000 - 1,000 burst) / 10,000 per second.
        assert!(
            took >= Duration::from_millis(1_800) && took <= Duration::from_millis(2_600),
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn other_protocols_and_outbound_substreams_are_not_throttled() {
        let buckets = budget(10.0, 10.0);
        let peer = PeerId::random();
        let data = negotiated("/n42/block-direct/1", 50_000);
        let mut inbound = Throttled::new(Cursor::new(data.clone()), Some((peer, buckets.clone())));
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        inbound.read_to_end(&mut out).await.unwrap();
        assert_eq!(out.len(), data.len());
        assert!(start.elapsed() < Duration::from_millis(5));
        let mut outbound = Throttled::new(Cursor::new(negotiated("/meshsub/1.1.0", 50_000)), None);
        let mut out = Vec::new();
        outbound.read_to_end(&mut out).await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(5));
    }

    /// The coordinator's pass item: an honest burst of 3n + 4 consensus
    /// messages (n = 7: 25 messages of ~330 bytes on the wire) under the
    /// prototype's default budget is read with no wait at all.
    #[tokio::test]
    async fn an_honest_burst_of_3n_plus_4_messages_never_waits() {
        let buckets = budget(256.0 * 1024.0, 1024.0 * 1024.0);
        let peer = PeerId::random();
        let data = negotiated("/meshsub/1.1.0", 25 * 330);
        let mut stream = Throttled::new(Cursor::new(data), Some((peer, buckets.clone())));
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(5));
        assert_eq!(buckets.longest_wait(&peer), Duration::ZERO);
    }
}
