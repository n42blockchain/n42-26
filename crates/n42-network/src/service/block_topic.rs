//! A block of the gov5 topic on Profile 1: what its header must show before
//! its body is read, and whether it is passed on. With the message checks on
//! it waits in its deliverer's own queue for blocks and is judged on a worker.
//!
//! Beyond a peer's bound the block gives way, never the peer: it is ignored, and
//! nothing of it is kept or noted. Gossip gives no copy of it a second time; it
//! is fetched by hash as soon as a proposal or a certificate names it.
//!
//! The bodies that come by hash are decoded on the same workers, before the
//! blocks of the topic and one at a time for each hash. So are the unchecked
//! bodies held here that a peer asks for; it is answered afterwards.

use super::checks::WORKERS;
use super::*;
use crate::gossipsub::profile1 as limits;
use crate::message_checks::{BlockSealVerifier, Checked, PeerQueues, QueueCaps};
use libp2p::gossipsub::MessageAcceptance::{self, Accept, Ignore, Reject};
use libp2p::request_response::{OutboundRequestId, ResponseChannel};
use n42_chainspec::profile1::Profile1Header;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::{Mutex, PoisonError};

/// Refused blocks are named in a line at most this often.
const REFUSAL_LINE_EVERY: Duration = Duration::from_secs(1);
/// Workers that blocks may take at a time: the others are left to consensus
/// messages.
const BLOCK_WORKERS: usize = WORKERS / 2;
/// Blocks, and their bytes as received, that may wait of one listed peer, and of
/// all unlisted ones together.
const PEER_BLOCKS: usize = 256;
const PEER_BYTES: usize = 128 << 20;
/// Bytes of a block in which its header is looked for before it has a place.
const HEADER_PREFIX: usize = 8 << 10;
/// Bytes of bodies by hash that may wait for a worker. The first always fits.
const FETCHED_BYTES: usize = 256 << 20;
/// Requests by hash of one peer that may wait for the check of a body held here.
/// The connections are bounded, and with them all that wait.
const PEER_ASKS: usize = 8;
/// Checks of a held body that such a request waits for at most.
const ASK_CHECKS: usize = 2;
/// How long a fetch by hash waits for a block that came and is not judged yet.
const HOLD_FETCH: Duration = Duration::from_millis(50);
/// Headers whose seal's verdict is remembered.
const VERDICTS: usize = 4096;
/// How far under the highest view committed here the view of a header may be: two
/// tenures. A block proposed again, by the same leader or a later one, keeps its
/// first view, which is above that of the certificate it was built on.
const VIEWS_BELOW: u64 = 16;
/// Different blocks of one header view that are passed on.
const VIEW_BLOCKS: usize = 2;

struct BlockRule {
    /// The gas limit of every header of the chain (A23).
    gas_limit: u64,
    seals: Arc<dyn BlockSealVerifier>,
    verdicts: Mutex<Verdicts>,
    /// Held during the check of a seal, not to look one up.
    checking: Mutex<()>,
}

/// What the seals of the last [`VERDICTS`] headers were found to be, by the
/// hash of the whole header with its seal.
#[derive(Default)]
struct Verdicts {
    known: HashMap<B256, Checked>,
    order: VecDeque<B256>,
}

impl BlockRule {
    fn known(&self, hash: &B256) -> Option<Checked> {
        let verdicts = self.verdicts.lock();
        let verdicts = verdicts.unwrap_or_else(PoisonError::into_inner);
        verdicts.known.get(hash).copied()
    }

    /// Checks one seal at a time, and each header's once.
    fn seal(&self, hash: B256, header: &Profile1Header) -> Checked {
        let _turn = self.checking.lock();
        if let Some(checked) = self.known(&hash) {
            return checked;
        }
        let checked = self.seals.block_seal(header);
        if checked != Checked::NotYet {
            let verdicts = self.verdicts.lock();
            let mut verdicts = verdicts.unwrap_or_else(PoisonError::into_inner);
            if verdicts.order.len() >= VERDICTS
                && let Some(oldest) = verdicts.order.pop_front()
            {
                verdicts.known.remove(&oldest);
            }
            verdicts.order.push_back(hash);
            verdicts.known.insert(hash, checked);
        }
        checked
    }

    /// What costs no signature check: the gas limit, the address of the leader
    /// of the header's own view, whether that view is in the window, a seal known
    /// to be wrong. `None` when nothing speaks against the header so far.
    fn at_a_glance(
        &self,
        header: &Profile1Header,
        hash: &B256,
        window: &RangeInclusive<u64>,
    ) -> Option<Judged> {
        if header.header.gas_limit != self.gas_limit {
            let error = header.header.gas_limit.to_string();
            return Some(Judged::Refused("gas_limit", error));
        }
        let outside = || {
            let view = view_of(header);
            (!window.contains(&view)).then_some(Judged::Leave)
        };
        not_good("beneficiary", self.seals.names_leader(header))
            .or_else(outside)
            .or_else(|| not_good("seal", self.known(hash)?))
    }
}

/// The view a header names; the highest one when it names none.
fn view_of(header: &Profile1Header) -> u64 {
    header.extra().map_or(u64::MAX, |extra| extra.view)
}

fn not_good(reason: &'static str, checked: Checked) -> Option<Judged> {
    match checked {
        Checked::Good => None,
        Checked::NotYet => Some(Judged::Leave),
        Checked::BadSender | Checked::BadCertificate => {
            let error = "not that of the leader of the header's view";
            Some(Judged::Refused(reason, error.to_owned()))
        }
    }
}

/// What became of a block of the topic; the bytes are its RLP.
pub(super) enum Judged {
    PassOn {
        rlp: Vec<u8>,
        hash: B256,
        view: u64,
        leader: alloy_primitives::Address,
    },
    /// Handed up, not passed on: this node has no member sets.
    KeepHere(Vec<u8>),
    /// Neither: the member set of its view is not known, the view is outside the
    /// window, it is ahead of the clock, it came before, two others of its view
    /// were passed on, or its deliverer has no place left. It can still be fetched.
    Leave,
    /// Of a view that is void on this chain: as [`Self::Leave`], and counted.
    Void(u64),
    Refused(&'static str, String),
}

/// A block that waits for a worker.
struct Waiting {
    id: gossipsub::MessageId,
    data: Vec<u8>,
    /// Its own hash, when its header was found in its first bytes.
    hash: Option<B256>,
}

/// A body that came by hash and waits for a worker.
pub(super) struct Fetched {
    peer: PeerId,
    request: OutboundRequestId,
    hash: B256,
    rlp: Vec<u8>,
}

/// A request by hash that waits for the check of the body held here.
struct Ask {
    peer: PeerId,
    hash: B256,
    channel: ResponseChannel<Gov5BlockByHashResponse>,
    /// Checks it still waits for.
    checks: usize,
}

/// The blocks of one header view that were passed on.
#[derive(Default)]
struct PassedOn {
    /// [`VIEW_BLOCKS`] at most.
    hashes: Vec<B256>,
    /// One more came, was found good and was named in a line.
    beyond: bool,
}

pub(super) struct BlockChecks {
    rule: Arc<BlockRule>,
    queues: PeerQueues<Waiting>,
    /// Blocks and bytes that wait: of a listed peer, or of all others (`None`).
    places: HashMap<Option<PeerId>, (usize, usize)>,
    /// How many blocks of a hash wait or are judged now.
    coming: HashMap<B256, usize>,
    /// Fetches by hash that wait for one of these, until when, and from whom.
    held: HashMap<B256, (Instant, PeerId)>,
    /// Bodies by hash that wait, and the hashes of those a worker has.
    fetched: VecDeque<Fetched>,
    decoding: HashSet<B256>,
    /// Requests that wait for a check, the hashes of which two bodies came, and
    /// the hashes whose held body a worker has.
    asks: VecDeque<Ask>,
    disputed: HashSet<B256>,
    settling: HashSet<B256>,
    /// By header view, for the views of the window.
    passed_on: BTreeMap<u64, PassedOn>,
    running: usize,
    done_tx: mpsc::UnboundedSender<Done>,
    done_rx: mpsc::UnboundedReceiver<Done>,
}

pub(super) enum Done {
    Topic(PeerId, gossipsub::MessageId, Option<B256>, Judged),
    /// With a copy to serve when it is the block's own body.
    Fetched(Fetched, Result<Vec<u8>, Gov5BlockError>),
    /// A body held here to serve, and whether it is the block's own.
    Served(B256, Arc<Vec<u8>>, bool),
}

impl BlockChecks {
    pub(super) const fn running(&self) -> usize {
        self.running
    }

    /// Whether a body of `hash` waits or is being decoded.
    fn has_fetched(&self, hash: &B256) -> bool {
        self.decoding.contains(hash) || self.fetched.iter().any(|of| of.hash == *hash)
    }

    /// Takes a place for `bytes` more; returns whether there was one.
    fn take_place(&mut self, whose: Option<PeerId>, bytes: usize) -> bool {
        let (blocks, waiting) = self.places.get(&whose).copied().unwrap_or_default();
        let fits = blocks < PEER_BLOCKS && waiting + bytes <= PEER_BYTES;
        if fits {
            self.places.insert(whose, (blocks + 1, waiting + bytes));
        }
        fits
    }

    fn give_place_back(&mut self, whose: Option<PeerId>, bytes: usize) {
        if let Some(place) = self.places.get_mut(&whose) {
            *place = (place.0 - 1, place.1 - bytes);
            if place.0 == 0 {
                self.places.remove(&whose);
            }
        }
    }
}

/// The next judged block, or `None` when a held fetch is due; never ends when
/// there is neither.
pub(super) async fn judged(checks: &mut Option<BlockChecks>) -> Option<Done> {
    let Some(checks) = checks else {
        return std::future::pending().await;
    };
    let due = checks.held.values().map(|(due, _)| *due).min();
    let held = async {
        match due {
            Some(due) => tokio::time::sleep_until(due.into()).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        done = checks.done_rx.recv() => done,
        () = held => None,
    }
}

/// Decodes a body that came by hash; returns a copy of it to serve.
pub(super) fn decode_fetched(rlp: &[u8]) -> Result<Vec<u8>, Gov5BlockError> {
    decode_wire_block_rlp(rlp).map(|_| rlp.to_vec())
}

/// Judges a block, the cheap comparisons first: size, gas limit, the address of
/// the leader of the header's own view, then that leader's seal, then the body
/// under the header's roots.
fn judge(
    rule: Option<&BlockRule>,
    max_block_bytes: usize,
    window: &RangeInclusive<u64>,
    data: &[u8],
) -> Judged {
    let refused =
        |reason, error: &dyn std::fmt::Display| Judged::Refused(reason, error.to_string());
    if data.len() > limits::max_gossip_wire_size(max_block_bytes) {
        return refused("oversized", &data.len());
    }
    match snap::raw::decompress_len(data) {
        Ok(len) if limits::gov5_block_fits(max_block_bytes, len) => {}
        Ok(len) => return refused("oversized", &len),
        Err(error) => return refused("snappy", &error),
    }
    let rlp = match crate::snappy_pool::raw_decompress(data) {
        Ok(rlp) => rlp,
        Err(error) => return refused("snappy", &error),
    };
    metrics::counter!("n42_gov5_blocks_observed_total").increment(1);
    let (header, hash) = match crate::gov5_block::decode_profile1_wire_header(&rlp) {
        Ok(header) => header,
        Err(Gov5BlockError::VoidView { view }) => return Judged::Void(view),
        Err(error) => return refused("rlp", &error),
    };
    if let Some(rule) = rule {
        let judged = rule
            .at_a_glance(&header, &hash, window)
            .or_else(|| not_good("seal", rule.seal(hash, &header)));
        if let Some(judged) = judged {
            return judged;
        }
    }
    // AM36 rule 1: the whole block decodes in the chain's 24-element layout,
    // its lists under their roots, before it is forwarded.
    let block = match crate::gov5_block::decode_block_rlp_for(&rlp, true) {
        Ok(block) => block,
        Err(error) => return refused("rlp", &error),
    };
    // B4 live bound: a header more than 2 s ahead of this node's clock is
    // neither forwarded nor delivered. Not misbehaviour, so Ignore (no
    // penalty); catch-up still imports the block.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let time = block.header.timestamp;
    if limits::block_time_verdict(time, now) != Accept {
        metrics::counter!("n42_gov5_blocks_rejected_total", "reason" => "time_future").increment(1);
        tracing::info!(target: "n42::interop::block", hash = %block.block_hash, time, bound = limits::live_time_bound(now), "ignored profile-1 block gossip ahead of the local clock (B4)");
        return Judged::Leave;
    }
    if rule.is_none() {
        Judged::KeepHere(rlp)
    } else {
        Judged::PassOn {
            rlp,
            hash,
            view: view_of(&header),
            leader: header.header.beneficiary,
        }
    }
}

impl NetworkService {
    /// Sets what a block of the topic must show on a Profile-1 chain whose
    /// headers have `gas_limit`. Without it no block is passed on.
    pub fn judge_blocks(&mut self, gas_limit: u64, seals: Arc<dyn BlockSealVerifier>) {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        self.block_checks = Some(BlockChecks {
            rule: Arc::new(BlockRule {
                gas_limit,
                seals,
                verdicts: Default::default(),
                checking: Mutex::new(()),
            }),
            // The bounds are those of `places`.
            queues: PeerQueues::new(QueueCaps {
                member: usize::MAX,
                stranger: usize::MAX,
                strangers: usize::MAX,
            }),
            places: HashMap::new(),
            coming: HashMap::new(),
            held: HashMap::new(),
            fetched: VecDeque::new(),
            decoding: HashSet::new(),
            asks: VecDeque::new(),
            disputed: HashSet::new(),
            settling: HashSet::new(),
            passed_on: BTreeMap::new(),
            running: 0,
            done_tx,
            done_rx,
        });
    }

    /// Notes the view of a commit verified here, by this run or an earlier one:
    /// before [`Self::run`] that of the highest one stored.
    pub fn note_committed_view(&mut self, view: u64) {
        self.profile1_committed_view = self.profile1_committed_view.max(Some(view));
    }

    /// The views of the headers that are taken from the topic: from
    /// [`VIEWS_BELOW`] under the highest one committed here to the end of the
    /// engine's window.
    fn block_window(&self) -> RangeInclusive<u64> {
        let first = self.profile1_committed_view.unwrap_or(0);
        let last = self.message_checks.as_ref().map_or(u64::MAX, |checks| {
            let view = checks.engine().view;
            view.saturating_add(n42_consensus::FUTURE_VIEW_WINDOW)
        });
        first.saturating_sub(VIEWS_BELOW)..=last
    }

    /// Takes a block of the topic for the workers; gives any other message
    /// back, and a block too when the message checks are off. One whose header
    /// can't be right, or that came before, takes no place, and one without a
    /// place is ignored.
    pub(super) fn queue_block_check(
        &mut self,
        peer: PeerId,
        id: &gossipsub::MessageId,
        message: gossipsub::Message,
    ) -> Option<gossipsub::Message> {
        let window = self.block_window();
        let (Some(checks), Some(blocks)) = (&self.message_checks, &self.block_checks) else {
            return Some(message);
        };
        if self.gov5_block_topic_hash.as_ref() != Some(&message.topic) {
            return Some(message);
        }
        let whose = checks.is_member(&peer).then_some(peer);
        let data = message.data;
        let prefix = crate::snappy_pool::raw_decompress_prefix(&data, HEADER_PREFIX);
        let (hash, judged) = match crate::gov5_block::decode_profile1_header_prefix(&prefix) {
            None => (None, None),
            Some(Err(error)) => (None, Some(Judged::Refused("rlp", error.to_string()))),
            Some(Ok((header, hash))) => {
                let passed_on = blocks.passed_on.get(&view_of(&header));
                let came = passed_on.is_some_and(|of| of.beyond || of.hashes.contains(&hash));
                let judged = blocks.rule.at_a_glance(&header, &hash, &window);
                (Some(hash), judged.or(came.then_some(Judged::Leave)))
            }
        };
        if let Some(judged) = judged {
            self.answer_block(peer, id, judged);
            return None;
        }
        let blocks = self.block_checks.as_mut()?;
        if !blocks.take_place(whose, data.len()) {
            metrics::counter!("n42_block_checks_dropped_total").increment(1);
            tracing::debug!(target: "n42::interop::block", source = %peer, ?hash,
                "a block of the topic is ignored: too many of this peer wait");
            self.answer_block(peer, id, Judged::Leave);
        } else {
            if let Some(hash) = hash {
                *blocks.coming.entry(hash).or_default() += 1;
            }
            let id = id.clone();
            let block = Waiting { id, data, hash };
            let _ = blocks.queues.push(peer, whose.is_some(), block, false);
            self.run_block_checks();
        }
        None
    }

    /// Whether a body of `hash` came and is not decoded yet: until then no other
    /// request for it goes out.
    pub(super) fn is_decoding(&self, hash: &B256) -> bool {
        let blocks = self.block_checks.as_ref();
        blocks.is_some_and(|blocks| blocks.has_fetched(hash))
    }

    /// Takes the answer to a fetch by hash. Only its header's hash and the number
    /// of its entries are checked here, the rest on a worker; without the message
    /// checks all of it here. The request stays open until then.
    pub(super) fn take_fetched_block(
        &mut self,
        peer: PeerId,
        request: OutboundRequestId,
        rlp: Vec<u8>,
    ) {
        let Some(pending) = self.pending_gov5_block_requests.get_mut(&request) else {
            tracing::debug!(%peer, "received redundant gov5 block response after another fan-out peer succeeded");
            return;
        };
        // The time for the transfer does not run on.
        pending.2 = Instant::now();
        let hash = pending.0;
        let fetched = Fetched {
            peer,
            request,
            hash,
            rlp,
        };
        if let Err(error) = crate::gov5_block::glance_at_block(&fetched.rlp, hash) {
            return self.end_fetched_block(fetched, Err(error));
        }
        let (Some(_), Some(blocks)) = (&self.message_checks, self.block_checks.as_mut()) else {
            let decoded = decode_fetched(&fetched.rlp);
            return self.end_fetched_block(fetched, decoded);
        };
        let waiting: usize = blocks.fetched.iter().map(|of| of.rlp.len()).sum();
        if waiting > 0 && waiting + fetched.rlp.len() > FETCHED_BYTES {
            metrics::counter!("n42_block_checks_dropped_total").increment(1);
            return self.fail_gov5_block_fetch(&fetched, "no room for its check", false, false);
        }
        blocks.fetched.push_back(fetched);
        self.run_block_checks();
    }

    fn run_fetched_checks(&mut self) {
        while let (Some(checks), Some(blocks)) = (&self.message_checks, self.block_checks.as_mut())
            && blocks.running < BLOCK_WORKERS
            && blocks.running + checks.running < WORKERS
        {
            // Another body of the hash was good, or nobody wants it any more.
            let open = &self.pending_gov5_block_requests;
            blocks.fetched.retain(|of| open.contains_key(&of.request));
            let decoding = &blocks.decoding;
            let next = blocks
                .fetched
                .iter()
                .position(|of| !decoding.contains(&of.hash));
            let Some(fetched) = next.and_then(|at| blocks.fetched.remove(at)) else {
                break;
            };
            blocks.running += 1;
            blocks.decoding.insert(fetched.hash);
            let done = blocks.done_tx.clone();
            self.check_threads.run(move || {
                let check = || decode_fetched(&fetched.rlp);
                // A panic must not keep the place of this check for ever.
                let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check))
                    .unwrap_or(Err(Gov5BlockError::InvalidRlp));
                let _ = done.send(Done::Fetched(fetched, decoded));
            });
        }
    }

    /// Ends the fetch of a body that was looked at: it is handed up, or the
    /// engine is told that the fetch failed.
    fn end_fetched_block(&mut self, of: Fetched, decoded: Result<Vec<u8>, Gov5BlockError>) {
        if !self.pending_gov5_block_requests.contains_key(&of.request) {
            return;
        }
        let served = match decoded {
            Ok(served) => served,
            Err(error) => {
                // Only an invalid matching header rules out the hash. An empty
                // response or a corrupt body attached to an honest header must
                // remain retryable through another peer.
                if let Gov5BlockError::VoidView { view } = error {
                    n42_consensus::void_views::note_refused(view, &of.peer);
                }
                let permanent = error.is_permanent() && attributable_hash(&of.rlp) == Some(of.hash);
                let wrong_body = !permanent && !of.rlp.is_empty();
                let error = format!("the response is refused: {error}");
                return self.fail_gov5_block_fetch(&of, &error, permanent, wrong_body);
            }
        };
        insert_served_gov5_block(
            &mut self.gov5_served_blocks,
            &mut self.gov5_served_block_order,
            of.hash,
            ServedGov5Block {
                rlp: served.into(),
                verified: true,
                ..Default::default()
            },
        );
        self.pending_gov5_block_requests
            .retain(|_, (hash, ..)| *hash != of.hash);
        // This entry only guards an in-flight attempt and its short retry
        // cooldown. Keeping every successful historical hash makes the overflow
        // cleanup scan thousands of entries on every step of a long reverse
        // ancestry.
        self.recent_gov5_block_requests.remove(&of.hash);
        remember_gov5_block_fulfilled(
            &mut self.recent_gov5_block_fulfilled,
            of.hash,
            Instant::now(),
        );
        metrics::counter!("n42_gov5_block_fetch_succeeded_total").increment(1);
        self.emit_event(NetworkEvent::Gov5BlockFetched {
            source: of.peer,
            requested_hash: of.hash,
            rlp: of.rlp.into(),
        });
    }

    fn fail_gov5_block_fetch(
        &mut self,
        of: &Fetched,
        error: &str,
        permanent: bool,
        wrong_body: bool,
    ) {
        self.pending_gov5_block_requests.remove(&of.request);
        metrics::counter!("n42_gov5_block_fetch_failed_total").increment(1);
        // Others may be open; the next peer is asked all the same.
        self.recent_gov5_block_requests.remove(&of.hash);
        self.emit_event(NetworkEvent::Gov5BlockFetchFailed {
            source: of.peer,
            block_hash: of.hash,
            error: error.to_owned(),
            permanent,
            wrong_body,
        });
    }

    /// Answers a request by hash. An unchecked body is decoded on a worker first;
    /// without a place to wait for it the request is answered as if there was
    /// none. Without the message checks it is decoded here.
    pub(super) fn serve_gov5_block(
        &mut self,
        peer: PeerId,
        hash: B256,
        channel: ResponseChannel<Gov5BlockByHashResponse>,
    ) {
        let held = self.gov5_served_blocks.get(&hash);
        let unchecked = held.is_some_and(|held| !held.verified);
        if unchecked
            && self.message_checks.is_some()
            && let Some(blocks) = self.block_checks.as_mut()
        {
            blocks.asks.retain(|ask| ask.channel.is_open());
            let own = blocks.asks.iter().filter(|ask| ask.peer == peer).count();
            if own >= PEER_ASKS {
                metrics::counter!("n42_block_checks_dropped_total").increment(1);
                return self.answer_by_hash(peer, hash, channel, None);
            }
            blocks.asks.push_back(Ask {
                peer,
                hash,
                channel,
                checks: ASK_CHECKS,
            });
            return self.run_block_checks();
        }
        let body = servable_gov5_block(
            &mut self.gov5_served_blocks,
            &mut self.gov5_served_block_order,
            &hash,
        );
        self.answer_by_hash(peer, hash, channel, body);
    }

    /// Two bodies came for `hash`: the held one is decoded.
    pub(super) fn settle_two_bodies(&mut self, hash: B256) {
        if self.message_checks.is_some()
            && let Some(blocks) = self.block_checks.as_mut()
        {
            blocks.disputed.insert(hash);
            return self.run_block_checks();
        }
        servable_gov5_block(
            &mut self.gov5_served_blocks,
            &mut self.gov5_served_block_order,
            &hash,
        );
    }

    /// Starts the checks of held bodies that peers ask for or that are disputed,
    /// one at a time for each hash.
    fn run_served_checks(&mut self) {
        while let (Some(checks), Some(blocks)) = (&self.message_checks, self.block_checks.as_mut())
            && blocks.running < BLOCK_WORKERS
            && blocks.running + checks.running < WORKERS
        {
            // Those that are no longer waited for don't count.
            blocks.asks.retain(|ask| ask.channel.is_open());
            let served = &self.gov5_served_blocks;
            let unchecked = |hash: &B256| served.get(hash).filter(|held| !held.verified);
            blocks.disputed.retain(|hash| unchecked(hash).is_some());
            let asked = blocks.asks.iter().map(|ask| &ask.hash);
            let next = asked.chain(&blocks.disputed).find_map(|hash| {
                let held = unchecked(hash).filter(|_| !blocks.settling.contains(hash))?;
                Some((*hash, held.rlp.clone()))
            });
            let Some((hash, body)) = next else {
                break;
            };
            blocks.running += 1;
            blocks.disputed.remove(&hash);
            blocks.settling.insert(hash);
            let done = blocks.done_tx.clone();
            self.check_threads.run(move || {
                let check = || decode_wire_block_rlp(&body).is_ok();
                // A panic must not keep the place of this check for ever.
                let good = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check))
                    .unwrap_or_default();
                let _ = done.send(Done::Served(hash, body, good));
            });
        }
    }

    /// Answers the requests that wait for a body that is checked now, or gone, and
    /// those that waited for [`ASK_CHECKS`] wrong ones.
    fn answer_asks(&mut self) {
        let Some(blocks) = self.block_checks.as_mut() else {
            return;
        };
        let served = &self.gov5_served_blocks;
        let unchecked = |hash: &B256| served.get(hash).is_some_and(|held| !held.verified);
        let waits = |ask: &Ask| ask.checks > 0 && unchecked(&ask.hash);
        let asks = std::mem::take(&mut blocks.asks);
        let (waiting, ready): (VecDeque<_>, VecDeque<_>) = asks.into_iter().partition(waits);
        blocks.asks = waiting;
        for Ask {
            peer,
            hash,
            channel,
            ..
        } in ready
        {
            let held = self.gov5_served_blocks.get(&hash);
            let body = held.filter(|held| held.verified);
            let body = body.map(|held| held.rlp.clone());
            self.answer_by_hash(peer, hash, channel, body);
        }
    }

    /// Answers with `body`; without one the canonical blocks are read for it, off
    /// this task.
    fn answer_by_hash(
        &mut self,
        peer: PeerId,
        block_hash: B256,
        channel: ResponseChannel<Gov5BlockByHashResponse>,
        body: Option<Arc<Vec<u8>>>,
    ) {
        let reader = self.gov5_canonical_blocks.clone();
        let checks = self.message_checks.as_ref();
        let listed = checks.is_none_or(|checks| checks.is_member(&peer));
        let fallback = reader.filter(|_| body.is_none()).map(|r| (r, block_hash));
        let result = match (&body, &fallback) {
            (Some(_), _) => "found",
            (None, Some(_)) => "storage",
            (None, None) => "missing",
        };
        let digest = |s: Gov5Status| s.genesis_hash[..4].try_into().expect("four bytes");
        let response = Gov5BlockByHashResponse {
            rlp: body.unwrap_or_default(),
            fork_digest: self.gov5_status.map(digest).unwrap_or_default(),
            whose: listed.then_some(peer),
            fallback,
        };
        let by_hash = &mut self.swarm.behaviour_mut().gov5_block_by_hash;
        if by_hash.send_response(channel, response).is_err() {
            tracing::warn!(%peer, %block_hash, "failed to answer Gov5 block-by-hash request");
            return;
        }
        metrics::counter!("n42_gov5_block_fetch_responses_total", "result" => result).increment(1);
        tracing::debug!(%peer, %block_hash, result, "answered Gov5 block-by-hash request");
    }

    /// Starts blocks, those by hash first, then one of each peer in turn, up to
    /// [`BLOCK_WORKERS`].
    fn run_block_checks(&mut self) {
        self.run_fetched_checks();
        self.answer_asks();
        self.run_served_checks();
        let max_block_bytes = self.profile1.as_ref().map_or(0, |p| p.max_block_bytes);
        let window = self.block_window();
        while let (Some(checks), Some(blocks)) = (&self.message_checks, self.block_checks.as_mut())
            && blocks.running < BLOCK_WORKERS
            && blocks.running + checks.running < WORKERS
            && let Some((peer, listed, block)) = blocks.queues.pop(|_| false)
        {
            let Waiting { id, data, hash } = block;
            blocks.give_place_back(listed.then_some(peer), data.len());
            blocks.running += 1;
            let (rule, done) = (blocks.rule.clone(), blocks.done_tx.clone());
            let window = window.clone();
            self.check_threads.run(move || {
                let check = || judge(Some(&rule), max_block_bytes, &window, &data);
                // A panic must not keep the place of this check for ever.
                let judged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check))
                    .unwrap_or_else(|_| {
                        metrics::counter!("n42_message_checks_panicked_total").increment(1);
                        tracing::error!(target: "n42::net::checks", %peer,
                            "the check of a block panicked; the block is not used");
                        Judged::Leave
                    });
                let _ = done.send(Done::Topic(peer, id, hash, judged));
            });
        }
        if let Some(blocks) = &self.block_checks {
            metrics::gauge!("n42_block_checks_waiting").set(blocks.queues.len() as f64);
        }
    }

    /// Finishes the blocks the workers are done with and sends the held fetches
    /// that are due.
    pub(super) fn keep_blocks_going(&mut self) {
        while let Some(done) = self
            .block_checks
            .as_mut()
            .and_then(|blocks| blocks.done_rx.try_recv().ok())
        {
            self.finish_block(done);
        }
        let now = Instant::now();
        let due: Vec<_> = self
            .block_checks
            .iter()
            .flat_map(|blocks| &blocks.held)
            .filter(|(_, (due, _))| *due <= now)
            .map(|(hash, (_, peer))| (*peer, *hash))
            .collect();
        for (peer, block_hash) in due {
            self.handle_command(NetworkCommand::RequestGov5BlockByHash { peer, block_hash });
        }
        self.run_block_checks();
    }

    pub(super) fn finish_block(&mut self, done: Done) {
        let (peer, id, hash, judged) = match done {
            Done::Topic(peer, id, hash, judged) => (peer, id, hash, judged),
            Done::Fetched(fetched, decoded) => {
                if let Some(blocks) = self.block_checks.as_mut() {
                    blocks.running -= 1;
                    blocks.decoding.remove(&fetched.hash);
                }
                return self.end_fetched_block(fetched, decoded);
            }
            Done::Served(hash, body, good) => {
                if let Some(blocks) = self.block_checks.as_mut() {
                    blocks.running -= 1;
                    blocks.settling.remove(&hash);
                    for ask in blocks.asks.iter_mut().filter(|ask| ask.hash == hash) {
                        ask.checks -= 1;
                    }
                }
                settle_served_gov5_block(
                    &mut self.gov5_served_blocks,
                    &mut self.gov5_served_block_order,
                    &hash,
                    &body,
                    good,
                );
                return self.answer_asks();
            }
        };
        let mut held = None;
        if let Some(blocks) = self.block_checks.as_mut() {
            blocks.running -= 1;
            if let Some(hash) = hash
                && let Some(coming) = blocks.coming.get_mut(&hash)
            {
                *coming -= 1;
                if *coming == 0 {
                    blocks.coming.remove(&hash);
                }
                held = blocks.held.get(&hash).map(|(_, from)| (*from, hash));
            }
        }
        let handed_up = self.answer_block(peer, &id, judged);
        if let Some((peer, block_hash)) = held {
            if handed_up {
                self.forget_held_fetch(&block_hash);
            } else {
                self.handle_command(NetworkCommand::RequestGov5BlockByHash { peer, block_hash });
            }
        }
    }

    /// Whether a fetch by hash waits: the block came and is not judged yet. At
    /// most [`HOLD_FETCH`] from the first request on.
    pub(super) fn hold_fetch(&mut self, peer: PeerId, block_hash: B256) -> bool {
        let Some(blocks) = self.block_checks.as_mut() else {
            return false;
        };
        let now = Instant::now();
        let held = blocks.held.remove(&block_hash);
        let due = held.map_or(now + HOLD_FETCH, |(due, _)| due);
        let waits = now < due && blocks.coming.contains_key(&block_hash);
        if waits {
            blocks.held.insert(block_hash, (due, peer));
        }
        waits
    }

    pub(super) fn forget_held_fetch(&mut self, block_hash: &B256) {
        if let Some(blocks) = self.block_checks.as_mut() {
            blocks.held.remove(block_hash);
        }
    }

    /// Gives gossip the verdict on a block; returns whether it was handed up.
    fn answer_block(&mut self, peer: PeerId, id: &gossipsub::MessageId, judged: Judged) -> bool {
        let (verdict, event) = self.block_verdict(peer, judged);
        let topic = self
            .gov5_block_topic_hash
            .as_ref()
            .map_or_else(String::new, ToString::to_string);
        self.report_gossip(peer, id, topic, verdict, event)
    }

    /// Judges a block on this task: for a node without the message checks.
    pub(super) fn judge_block_here(
        &mut self,
        source: PeerId,
        data: &[u8],
    ) -> (MessageAcceptance, Option<NetworkEvent>) {
        let max_block_bytes = self.profile1.as_ref().map_or(0, |p| p.max_block_bytes);
        let rule = self.block_checks.as_ref().map(|blocks| &*blocks.rule);
        let judged = judge(rule, max_block_bytes, &self.block_window(), data);
        self.block_verdict(source, judged)
    }

    /// Notes a block that was found good; returns whether it is passed on: each
    /// once, and [`VIEW_BLOCKS`] of a header view.
    fn note_passed_on(&mut self, hash: B256, view: u64, leader: alloy_primitives::Address) -> bool {
        let window = self.block_window();
        let Some(blocks) = self.block_checks.as_mut() else {
            return false;
        };
        blocks.passed_on = blocks.passed_on.split_off(window.start());
        // The window may have moved during the check.
        if !window.contains(&view) {
            return false;
        }
        let of_view = blocks.passed_on.entry(view).or_default();
        if of_view.hashes.contains(&hash) {
            return false;
        }
        if of_view.hashes.len() < VIEW_BLOCKS {
            of_view.hashes.push(hash);
            return true;
        }
        if !std::mem::replace(&mut of_view.beyond, true) {
            tracing::warn!(target: "n42::interop::block", view, %leader, %hash,
                "a leader sealed more than two blocks of one view; the topic passes on two (said once a view)");
        }
        false
    }

    fn block_verdict(
        &mut self,
        source: PeerId,
        judged: Judged,
    ) -> (MessageAcceptance, Option<NetworkEvent>) {
        let (verdict, rlp) = match judged {
            // The same block in another encoding is another message to gossip. One
            // that is stored here by another way still goes on once.
            Judged::PassOn {
                rlp,
                hash,
                view,
                leader,
            } => {
                if !self.note_passed_on(hash, view, leader) {
                    return (Ignore, None);
                }
                (Accept, rlp)
            }
            Judged::KeepHere(rlp) => (Ignore, rlp),
            Judged::Leave => return (Ignore, None),
            Judged::Void(view) => {
                n42_consensus::void_views::note_refused(view, &source);
                return (Ignore, None);
            }
            Judged::Refused(reason, error) => {
                self.note_block_refused(source, reason, &error);
                return (Reject, None);
            }
        };
        if let Err(error) = self.retain_checked_gov5_served_block(&rlp) {
            self.note_block_refused(source, "rlp", &error.to_string());
            return (Reject, None);
        }
        let rlp = rlp.into();
        (verdict, Some(NetworkEvent::Gov5Block { source, rlp }))
    }

    /// Counts a refused block and names its deliverer. Nothing else is done to
    /// the peer: the block topic has no score parameters.
    fn note_block_refused(&mut self, peer: PeerId, reason: &'static str, error: &str) {
        metrics::counter!("n42_gov5_blocks_rejected_total", "reason" => reason).increment(1);
        let now = Instant::now();
        if self
            .block_refusal_logged
            .is_none_or(|at| now.duration_since(at) >= REFUSAL_LINE_EVERY)
        {
            self.block_refusal_logged = Some(now);
            tracing::warn!(target: "n42::interop::block", source = %peer, reason, error,
                "a block of the topic is refused; the peer that delivers it need not have made it (at most one line a second)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message_checks::{EngineMarks, MessageVerifier, QueueCaps};
    use crate::service::lane_blocks::{ASKED, IN_ALL, PER_PEER};
    use alloy_eips::Decodable2718;
    use n42_chainspec::profile1::profile1_extra;
    use n42_primitives::BlsSecretKey;
    use n42_tx_types::N42TxEnvelope;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const GAS_LIMIT: u64 = 480_000_000;
    const LEADER: alloy_primitives::Address = alloy_primitives::Address::repeat_byte(0x11);
    /// The sets of the views from here on are not known.
    const NO_SET_FROM: u64 = 1_000_000;
    const PASSED_ON: (&str, bool) = ("accept", true);
    const KEPT_HERE: (&str, bool) = ("ignore", true);
    const LEFT: (&str, bool) = ("ignore", false);
    const REFUSED: (&str, bool) = ("reject", false);

    fn key(seed: u8) -> BlsSecretKey {
        BlsSecretKey::key_gen(&[seed; 32]).unwrap()
    }

    /// Member 1 leads every view. Counts the seals it checks.
    #[derive(Default)]
    struct Seals(std::sync::atomic::AtomicUsize);
    impl BlockSealVerifier for Seals {
        fn names_leader(&self, header: &Profile1Header) -> Checked {
            if header.extra().unwrap().view >= NO_SET_FROM {
                Checked::NotYet
            } else if header.header.beneficiary == LEADER {
                Checked::Good
            } else {
                Checked::BadSender
            }
        }
        fn block_seal(&self, header: &Profile1Header) -> Checked {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if header.extra().unwrap().view >= NO_SET_FROM {
                Checked::NotYet
            } else if header.verify_seal(&key(1).public_key()).is_ok() {
                Checked::Good
            } else {
                Checked::BadSender
            }
        }
    }

    struct Messages;
    impl MessageVerifier for Messages {
        fn sender(&self, _: &H2V4Envelope) -> Checked {
            Checked::Good
        }
        fn certificates(&self, _: &H2V4Envelope) -> Checked {
            Checked::Good
        }
    }

    struct AnySeal;
    impl BlockSealVerifier for AnySeal {
        fn names_leader(&self, _: &Profile1Header) -> Checked {
            Checked::Good
        }
        fn block_seal(&self, _: &Profile1Header) -> Checked {
            Checked::Good
        }
    }

    /// The set of no view is known.
    struct NoSets;
    impl BlockSealVerifier for NoSets {
        fn names_leader(&self, _: &Profile1Header) -> Checked {
            Checked::NotYet
        }
        fn block_seal(&self, _: &Profile1Header) -> Checked {
            Checked::NotYet
        }
    }

    fn member(view: u64) -> NetworkService {
        member_with_events(view).0
    }

    /// A member whose engine is at `view`, and the events of its consensus lane.
    fn member_with_events(
        view: u64,
    ) -> (NetworkService, NetworkHandle, mpsc::Receiver<NetworkEvent>) {
        let genesis = B256::repeat_byte(0x5A);
        let mut config = crate::transport::TransportConfig::for_network_size(4);
        config.profile1_max_block_bytes = Some(64 << 20);
        let swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            config,
            0,
            genesis,
        )
        .unwrap();
        let (mut service, handle, events, _) = NetworkService::new_profile1_participant(
            swarm,
            HashMap::new(),
            false,
            1143,
            genesis,
            64 << 20,
        )
        .unwrap();
        let marks = Arc::new(EngineMarks::default());
        marks.set(view, 0);
        service
            .check_messages(Arc::new(Messages), marks, [], QueueCaps::default())
            .unwrap();
        service.judge_blocks(GAS_LIMIT, Arc::new(Seals::default()));
        (service, handle, events)
    }

    fn sealed(view: u64, gas_limit: u64, sealer: u8) -> Profile1Header {
        let v1: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let raw = alloy_primitives::hex::decode(v1["headers"][0]["rlp"].as_str().unwrap()).unwrap();
        let mut header = Profile1Header::decode(&raw).unwrap();
        header.header.transactions_root = alloy_consensus::EMPTY_ROOT_HASH;
        header.header.withdrawals_root = Some(n42_consensus::gov5_native_rewards_root(&[]));
        header.header.gas_limit = gas_limit;
        header.header.beneficiary = LEADER;
        header.header.extra_data = profile1_extra(view, &[]);
        header.seal(&key(sealer)).unwrap();
        header
    }

    /// The verdict on a block of the topic, and whether it is handed up.
    fn judged(
        service: &mut NetworkService,
        header: &Profile1Header,
        transactions: &[N42TxEnvelope],
        rewards: &[n42_consensus::Gov5Reward],
    ) -> (&'static str, bool) {
        let rlp = crate::gov5_block::encode_profile1_block_rlp(header, transactions, rewards);
        let message = gossipsub::Message {
            source: None,
            data: crate::snappy_pool::raw_compress(&rlp).unwrap(),
            sequence_number: None,
            topic: service.gov5_block_topic_hash.clone().unwrap(),
        };
        let (verdict, event) = service.classify_gossipsub_message(PeerId::random(), message);
        let verdict = match verdict {
            MessageAcceptance::Accept => "accept",
            MessageAcceptance::Ignore => "ignore",
            MessageAcceptance::Reject => "reject",
        };
        (verdict, event.is_some())
    }

    /// A header of the void views' tests: number, view, the QC inside.
    fn void_header(number: u64, view: u64, qc: Option<(u64, B256)>) -> Profile1Header {
        let mut header = sealed(view, GAS_LIMIT, 1);
        header.header.number = number;
        if let Some((_, parent)) = qc {
            header.header.parent_hash = parent;
        }
        let qc = qc.map(|(view, block_hash)| {
            crate::h2_wire::encode_h2_qc(&crate::h2_wire::H2QuorumCertificate {
                view,
                block_hash,
                aggregate_signature: vec![1; 96],
                signers_bitmap: vec![4, 0, 0x0f],
            })
            .unwrap()
        });
        header.header.extra_data = profile1_extra(view, &qc.unwrap_or_default());
        header.seal(&key(1)).unwrap();
        header
    }

    /// Every way a block is decoded refuses one of a void view, one with a void QC, another
    /// one at the height of the start head and a child of a refused one, always the same way.
    #[tokio::test]
    async fn a_void_block_is_refused_wherever_it_is_decoded() {
        use crate::gov5_block::{
            decode_block_rlp_for, decode_profile1_block_rlp, decode_wire_block_rlp,
            encode_profile1_block_rlp,
        };
        let range = n42_consensus::void_views::TEST_RANGE;
        n42_consensus::void_views::set(range).unwrap();
        let (h, l, f) = (range.number, range.after, range.through);
        let other = B256::repeat_byte(3);
        let refused = void_header(h + 9, f, None);
        let mut child = void_header(h + 10, f + 9, Some((l, other)));
        child.header.parent_hash = refused.hash();
        child.seal(&key(1)).unwrap();
        let headers = [
            ("L", void_header(h - 1, l, None), None),
            ("L + 1", void_header(h + 1, l + 1, None), Some(l + 1)),
            ("F", refused, Some(f)),
            (
                "F + 1",
                void_header(h + 1, f + 1, Some((l, range.hash))),
                None,
            ),
            (
                "wrong parent",
                void_header(h + 1, f + 1, Some((l, other))),
                Some(f + 1),
            ),
            (
                "QC of L + 1",
                void_header(h + 1, f + 2, Some((l + 1, other))),
                Some(l + 1),
            ),
            (
                "QC of F",
                void_header(h + 1, f + 2, Some((f, other))),
                Some(f),
            ),
            (
                "QC of F + 1",
                void_header(h + 2, f + 3, Some((f + 1, other))),
                None,
            ),
            ("at the start head", void_header(h, l, None), Some(l)),
            ("child", child, Some(f + 9)),
            // The import verifies this QC: it speaks against the setting.
            (
                "QC of the head",
                void_header(h + 1, l + 2, Some((l + 1, range.hash))),
                None,
            ),
        ];
        for (name, header, void) in headers {
            let rlp = encode_profile1_block_rlp(&header, &[], &[]);
            let expected = void.map(|view| Gov5BlockError::VoidView { view }.to_string());
            let said = [
                decode_profile1_block_rlp(&rlp).err(),
                decode_block_rlp_for(&rlp, true).err(),
                decode_wire_block_rlp(&rlp).err(),
                crate::gov5_block::decode_profile1_wire_header(&rlp).err(),
                decode_fetched(&rlp).err(),
            ];
            for error in said {
                assert_eq!(error.as_ref().map(ToString::to_string), expected, "{name}");
                assert!(error.is_none_or(|error| error.is_permanent()));
            }
            // The topic: neither passed on nor held against the peer.
            let mut service = member(f + 2);
            let verdict = judged(&mut service, &header, &[], &[]);
            if void.is_some() {
                assert_eq!(verdict, LEFT, "{name}");
                assert!(service.block_refusal_logged.is_none(), "{name}");
            }
        }
    }

    #[tokio::test]
    async fn a_block_is_judged_by_its_header_first() {
        let mut service = member(20);
        let mut judge = |view, gas_limit, sealer| {
            judged(&mut service, &sealed(view, gas_limit, sealer), &[], &[])
        };
        assert_eq!(judge(20, GAS_LIMIT, 1), PASSED_ON);
        assert_eq!(judge(20, GAS_LIMIT, 2), REFUSED);
        assert_eq!(judge(20, GAS_LIMIT + 1, 1), REFUSED);
        assert_eq!(judge(20, u64::MAX, 1), REFUSED);
        assert_eq!(judge(NO_SET_FROM, GAS_LIMIT, 1), LEFT);
        // Proposed again in view 20, it keeps the header and the seal of view 7.
        assert_eq!(judge(7, GAS_LIMIT, 1), PASSED_ON);
        let last = 20 + n42_consensus::FUTURE_VIEW_WINDOW;
        assert_eq!(judge(last, GAS_LIMIT, 1), PASSED_ON);
        assert_eq!(judge(last + 1, GAS_LIMIT, 1), LEFT);

        service.block_checks = None;
        let block = sealed(20, GAS_LIMIT, 1);
        assert_eq!(judged(&mut service, &block, &[], &[]), KEPT_HERE);
    }

    /// Another body under a right header is not passed on and leaves nothing
    /// behind: the block itself is, and is the one served.
    #[tokio::test]
    async fn another_body_under_a_right_header_is_refused() {
        let mut service = member(20);
        let block = sealed(20, GAS_LIMIT, 1);
        let raw = [0xc9, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x1b, 0x01, 0x01];
        let transaction = N42TxEnvelope::decode_2718(&mut raw.as_slice()).unwrap();
        let reward = n42_consensus::Gov5Reward {
            address: alloy_primitives::Address::repeat_byte(1),
            amount: alloy_primitives::U256::from(1),
        };
        assert_eq!(judged(&mut service, &block, &[transaction], &[]), REFUSED);
        assert_eq!(judged(&mut service, &block, &[], &[reward]), REFUSED);
        assert!(service.gov5_served_blocks.is_empty());
        assert_eq!(judged(&mut service, &block, &[], &[]), PASSED_ON);
        assert_eq!(service.gov5_served_blocks.len(), 1);
    }

    /// A sealed block of 64 MiB in `count` transactions, as it comes by hash. No
    /// part of it can be compressed.
    fn largest_block(count: usize) -> (Profile1Header, Vec<u8>) {
        // Without its data a transaction and its list entry take 14 bytes, or up to
        // 20 with much data.
        let size = ((64 << 20) - 4096) / count - if count > 100_000 { 15 } else { 20 };
        let mut state = 1_u64;
        let mut transaction = |_| {
            let data: Vec<u8> = std::iter::repeat_with(|| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()
            })
            .take(size.div_ceil(8))
            .flatten()
            .take(size)
            .collect();
            let mut payload = vec![0x80; 5];
            alloy_rlp::Encodable::encode(&alloy_primitives::Bytes::from(data), &mut payload);
            payload.extend([0x1b, 0x01, 0x01]);
            let mut raw = Vec::new();
            alloy_rlp::Header {
                list: true,
                payload_length: payload.len(),
            }
            .encode(&mut raw);
            raw.extend(payload);
            N42TxEnvelope::decode_2718(&mut raw.as_slice()).unwrap()
        };
        let transactions: Vec<_> = (0..count).map(&mut transaction).collect();
        let mut header = sealed(20, GAS_LIMIT, 1);
        header.header.transactions_root =
            alloy_consensus::proofs::calculate_transaction_root(&transactions);
        header.seal(&key(1)).unwrap();
        let rlp = crate::gov5_block::encode_profile1_block_rlp(&header, &transactions, &[]);
        assert!((63 << 20..=64 << 20).contains(&rlp.len()), "{}", rlp.len());
        (header, rlp)
    }

    /// A block of the topic of exactly the chain's 64 MiB is passed on, one of a
    /// byte more is refused; both are right in all else and cannot be compressed.
    #[tokio::test]
    async fn a_block_of_max_block_bytes_is_passed_on_and_one_of_a_byte_more_refused() {
        let block = |data: usize| {
            let mut state = 1_u64;
            let words = std::iter::repeat_with(|| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()
            });
            let noise: Vec<u8> = words.take(data.div_ceil(8)).flatten().take(data).collect();
            let mut payload = vec![0x80; 5];
            alloy_rlp::Encodable::encode(&alloy_primitives::Bytes::from(noise), &mut payload);
            payload.extend([0x1b, 0x01, 0x01]);
            let mut raw = Vec::new();
            let list = alloy_rlp::Header {
                list: true,
                payload_length: payload.len(),
            };
            list.encode(&mut raw);
            raw.extend(payload);
            let transactions = [N42TxEnvelope::decode_2718(&mut raw.as_slice()).unwrap()];
            let mut header = sealed(20, GAS_LIMIT, 1);
            header.header.transactions_root =
                alloy_consensus::proofs::calculate_transaction_root(&transactions);
            header.seal(&key(1)).unwrap();
            (header, transactions)
        };
        let size = |(header, transactions): &(Profile1Header, [N42TxEnvelope; 1])| {
            crate::gov5_block::encode_profile1_block_rlp(header, transactions, &[]).len()
        };
        let bound = 67_108_864;
        let mut service = member(20);
        let data = bound - 4096;
        let data = data + bound - size(&block(data));
        for (more, verdict) in [(0, PASSED_ON), (1, REFUSED)] {
            let block = block(data + more);
            assert_eq!(size(&block), bound + more);
            let (header, transactions) = &block;
            assert_eq!(judged(&mut service, header, transactions, &[]), verdict);
        }
    }

    /// While a body of 64 MiB comes by hash, from its first bytes to its event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    #[ignore = "a measurement; run in release"]
    async fn a_largest_body_by_hash_holds_up_nothing() {
        measure_a_largest_body(false).await;
    }

    /// While two peers ask at once for an unchecked body of 64 MiB, until both have
    /// it, and a second body under the same hash.
    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    #[ignore = "a measurement; run in release"]
    async fn a_largest_unchecked_body_served_holds_up_nothing() {
        measure_a_largest_body(true).await;
    }

    /// Asks `member` for the block on the word; tells when it came.
    fn asking(
        mut peer: Swarm<N42Behaviour>,
        member: PeerId,
        block_hash: B256,
        word: tokio::sync::oneshot::Receiver<()>,
        came: mpsc::UnboundedSender<()>,
    ) {
        use libp2p::request_response::{Event, Message};
        tokio::spawn(async move {
            let mut word = Box::pin(word);
            let mut asked = false;
            loop {
                tokio::select! {
                    _ = &mut word, if !asked => {
                        asked = true;
                        let by_hash = &mut peer.behaviour_mut().gov5_block_by_hash;
                        by_hash.send_request(&member, Gov5BlockByHashRequest { block_hash });
                    }
                    event = peer.select_next_some() => match event {
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gov5BlockByHash(
                            Event::Message { message: Message::Response { .. }, .. },
                        )) => came.send(()).unwrap(),
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gov5BlockByHash(
                            Event::OutboundFailure { error, .. },
                        )) => panic!("{error}"),
                        _ => {}
                    }
                }
            }
        });
    }

    /// The longest single turn of the network's task, and the longest way of a
    /// vote and of a Timeout of another peer, without the body and with it.
    async fn measure_a_largest_body(serving: bool) {
        use std::sync::atomic::AtomicU64;
        const EVERY: Duration = Duration::from_millis(5);
        for count in [1_usize, 30_000, 480_000] {
            let (block, rlp) = largest_block(count);
            let (mut client, handle, mut events) = member_with_events(20);
            let address = listening(&mut client).await;
            let genesis = client.h2_v4_identity.unwrap().genesis_hash;
            let [vote, timeout] = vote_and_timeout();
            let (H2Message::Vote(vote), H2Message::Timeout(timeout)) = (vote, timeout) else {
                unreachable!()
            };
            // Signer 4 to 9 at views 21 to 70: each is counted once.
            let say = |n: usize, votes: bool| {
                let (view, signer) = (21 + n as u64 % 50, 4 + (n / 50) as u32);
                let message = if votes {
                    let mut vote = vote.clone();
                    (vote.view, vote.voter) = (view, signer);
                    H2Message::Vote(vote)
                } else {
                    let mut timeout = timeout.clone();
                    (timeout.view, timeout.sender) = (view, signer);
                    H2Message::Timeout(timeout)
                };
                ((votes, view, signer), message)
            };
            let said: Vec<_> = (0..600)
                .map(|n| {
                    let (id, message) = say(n / 2, n % 2 == 0);
                    (id, on_the_wire(&client, message))
                })
                .collect();
            if serving {
                let mut second = rlp.clone();
                *second.last_mut().unwrap() ^= 1;
                let mut service = member(20);
                service.retain_gov5_served_block_unverified(&rlp).unwrap();
                let start = Instant::now();
                service
                    .retain_gov5_served_block_unverified(&second)
                    .unwrap();
                println!("{count} transactions, a second body: {:?}", start.elapsed());
                client.retain_gov5_served_block_unverified(&rlp).unwrap();
            }
            let hash = hash_of(&block);
            let member = *client.swarm.local_peer_id();
            let longest = Arc::new(AtomicU64::new(0));
            let turns = longest.clone();
            let mut service = Box::pin(client.run());
            tokio::spawn(std::future::poll_fn(move |cx| {
                let start = Instant::now();
                let polled = service.as_mut().poll(cx);
                turns.fetch_max(start.elapsed().as_micros() as u64, Ordering::Relaxed);
                polled
            }));
            let (server, seen) =
                answering(raw_peer(genesis, &address), Some((Duration::ZERO, rlp)));
            let mut other = raw_peer(genesis, &address);
            let (came_tx, mut came) = mpsc::unbounded_channel();
            let mut words = Vec::new();
            for _ in 0..usize::from(serving) * 2 {
                let (word, heard) = tokio::sync::oneshot::channel();
                words.push(word);
                asking(
                    raw_peer(genesis, &address),
                    member,
                    hash,
                    heard,
                    came_tx.clone(),
                );
            }
            let mut to_come = words.len();
            // The connections and the meshes.
            let ready = Instant::now() + Duration::from_secs(4);
            while Instant::now() < ready {
                let _ = tokio::time::timeout(EVERY, other.select_next_some()).await;
            }
            assert!(seen[0].load(Ordering::Relaxed) > 0);

            for with_body in [false, true] {
                longest.store(0, Ordering::Relaxed);
                let mut open = HashMap::new();
                let mut delays: [Vec<Duration>; 2] = Default::default();
                let mut said = said.iter().skip(usize::from(with_body) * 300).take(300);
                let started = Instant::now();
                let mut fetched = None;
                if with_body && serving {
                    words.drain(..).for_each(|word| word.send(()).unwrap());
                } else if with_body {
                    handle.request_gov5_block_by_hash(server, hash).unwrap();
                }
                let mut tick = tokio::time::interval(EVERY);
                tokio::time::timeout(Duration::from_secs(40), async {
                    loop {
                        tokio::select! {
                            _ = other.select_next_some() => {}
                            _ = tick.tick() => match said.next() {
                                Some((id, data)) => {
                                    open.insert(*id, Instant::now());
                                    let gossip = &mut other.behaviour_mut().gossipsub;
                                    gossip.publish(h2_v4_topic(), data.clone()).unwrap();
                                }
                                None if open.is_empty() && (fetched.is_some() || !with_body) => break,
                                None => {}
                            },
                            Some(()) = came.recv() => {
                                to_come -= 1;
                                if to_come == 0 {
                                    fetched = Some(started.elapsed());
                                }
                            }
                            event = events.recv() => match event.expect("the member runs") {
                                NetworkEvent::H2V4Message { envelope, .. } => {
                                    let id = match &envelope.message {
                                        H2Message::Vote(vote) => (true, vote.view, vote.voter),
                                        H2Message::Timeout(said) => (false, said.view, said.sender),
                                        _ => continue,
                                    };
                                    if let Some(at) = open.remove(&id) {
                                        delays[usize::from(!id.0)].push(at.elapsed());
                                    }
                                }
                                NetworkEvent::Gov5BlockFetched { .. } => fetched = Some(started.elapsed()),
                                NetworkEvent::Gov5BlockFetchFailed { error, .. } => panic!("{error}"),
                                _ => {}
                            }
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{} messages did not come", open.len()));
                let [votes, timeouts] = delays.map(|mut of| {
                    of.sort();
                    (of.len(), of[of.len() / 2], of[of.len() - 1])
                });
                let held = Duration::from_micros(longest.load(Ordering::Relaxed));
                println!(
                    "{count} transactions, with the body: {with_body}: longest turn {held:?}; count, median, longest of votes {votes:?}, of Timeouts {timeouts:?}; body after {fetched:?}"
                );
                assert!(held < Duration::from_millis(50), "{held:?}");
            }
        }
    }

    /// The same over the workers: a refused body leaves the hash free for the
    /// right one.
    #[tokio::test]
    async fn the_right_body_after_a_wrong_one_is_passed_on() {
        let (mut service, _handle, mut events) = member_with_events(20);
        let block = sealed(20, GAS_LIMIT, 1);
        let reward = n42_consensus::Gov5Reward {
            address: alloy_primitives::Address::repeat_byte(1),
            amount: alloy_primitives::U256::from(1),
        };
        let topic = service.gov5_block_topic_hash.clone().unwrap();
        let stats = service.gossip_validation_stats();
        for (rewards, accepted) in [(vec![reward], 0), (Vec::new(), 1)] {
            let rlp = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &rewards);
            let data = crate::snappy_pool::raw_compress(&rlp).unwrap();
            gossip(&mut service, PeerId::random(), topic.clone(), data);
            let done = super::judged(&mut service.block_checks).await;
            service.finish_block(done.unwrap());
            assert_eq!((stats.accepted(), stats.rejected()), (accepted, 1));
            assert_eq!(events.try_recv().is_ok(), accepted == 1);
            assert_eq!(service.gov5_served_blocks.len() as u64, accepted);
        }
    }

    /// Each header's seal is checked once, whatever comes under it; one that
    /// names another beneficiary than the leader costs no check.
    #[tokio::test]
    async fn the_seal_of_a_header_is_checked_once() {
        let mut service = member(20);
        let seals = Arc::new(Seals::default());
        service.judge_blocks(GAS_LIMIT, seals.clone());
        let checked = || seals.0.load(std::sync::atomic::Ordering::Relaxed);
        let rewards = |amount: u64| {
            [n42_consensus::Gov5Reward {
                address: LEADER,
                amount: alloy_primitives::U256::from(amount),
            }]
        };
        let mut other = sealed(20, GAS_LIMIT, 1);
        other.header.beneficiary = alloy_primitives::Address::repeat_byte(0x12);
        other.seal(&key(1)).unwrap();
        assert_eq!(judged(&mut service, &other, &[], &[]), REFUSED);
        assert_eq!(checked(), 0);

        let (wrong, right) = (sealed(20, GAS_LIMIT, 2), sealed(20, GAS_LIMIT, 1));
        for amount in 1..=100 {
            let body = rewards(amount);
            assert_eq!(judged(&mut service, &wrong, &[], &body), REFUSED);
            assert_eq!(judged(&mut service, &right, &[], &body), REFUSED);
        }
        assert_eq!(checked(), 2);
        assert_eq!(judged(&mut service, &right, &[], &[]), PASSED_ON);
        assert_eq!(checked(), 2);

        // The oldest verdict gives way.
        service.judge_blocks(GAS_LIMIT, Arc::new(AnySeal));
        let rule = service.block_checks.as_ref().unwrap().rule.clone();
        let hash = |at: usize| B256::from(alloy_primitives::U256::from(at));
        for at in 0..=VERDICTS {
            assert_eq!(rule.seal(hash(at), &right), Checked::Good);
        }
        let verdicts = rule.verdicts.lock().unwrap();
        assert_eq!(verdicts.known.len(), VERDICTS);
        assert_eq!(verdicts.order.len(), VERDICTS);
        assert!(!verdicts.known.contains_key(&hash(0)));
        assert!(verdicts.known.contains_key(&hash(VERDICTS)));
    }

    /// Takes 2 ms for a seal; good ones are those of the blocks 7 and 8.
    struct SlowSeals;
    impl BlockSealVerifier for SlowSeals {
        fn names_leader(&self, header: &Profile1Header) -> Checked {
            Seals::default().names_leader(header)
        }
        fn block_seal(&self, header: &Profile1Header) -> Checked {
            std::thread::sleep(Duration::from_millis(2));
            if [7, 8].contains(&header.header.number) {
                Checked::Good
            } else {
                Checked::BadSender
            }
        }
    }

    fn any_reward() -> n42_consensus::Gov5Reward {
        n42_consensus::Gov5Reward {
            address: alloy_primitives::Address::repeat_byte(1),
            amount: alloy_primitives::U256::from(1),
        }
    }

    fn numbered(number: u64) -> Profile1Header {
        let mut header = sealed(20, GAS_LIMIT, 1);
        header.header.number = number;
        header
    }

    fn hash_of(header: &Profile1Header) -> B256 {
        keccak256(header.encode())
    }

    /// Gives the service a block of the topic, as gossip does.
    fn deliver(service: &mut NetworkService, peer: PeerId, header: &Profile1Header) {
        let rlp = crate::gov5_block::encode_profile1_block_rlp(header, &[], &[]);
        let topic = service.gov5_block_topic_hash.clone().unwrap();
        gossip(
            service,
            peer,
            topic,
            crate::snappy_pool::raw_compress(&rlp).unwrap(),
        );
    }

    fn gossip(
        service: &mut NetworkService,
        peer: PeerId,
        topic: gossipsub::TopicHash,
        data: Vec<u8>,
    ) {
        let id = gossipsub::MessageId::from(keccak256(&data).to_vec());
        let message = gossipsub::Message {
            source: None,
            data,
            sequence_number: None,
            topic,
        };
        service.handle_gossipsub_message(peer, id, message);
    }

    fn blocks(service: &mut NetworkService) -> &mut BlockChecks {
        service.block_checks.as_mut().unwrap()
    }

    /// A vote and a Timeout of member 2 for view 21.
    fn vote_and_timeout() -> [H2Message; 2] {
        use crate::h2_wire::{H2QuorumCertificate, H2Timeout, H2Vote};
        let signature = key(3).sign(b"any");
        [
            H2Message::Vote(H2Vote {
                view: 21,
                block_hash: B256::repeat_byte(1),
                voter: 2,
                signature: signature.clone(),
                high_tc: Default::default(),
            }),
            H2Message::Timeout(H2Timeout {
                view: 21,
                high_qc: H2QuorumCertificate {
                    view: 20,
                    block_hash: B256::repeat_byte(1),
                    aggregate_signature: vec![0xaa; 96],
                    signers_bitmap: vec![4, 0, 0x0f],
                },
                sender: 2,
                signature,
                high_tc: Default::default(),
            }),
        ]
    }

    fn envelope(service: &NetworkService, message: H2Message) -> H2V4Envelope {
        H2V4Envelope {
            identity: service.h2_v4_identity.unwrap(),
            changes_hash: B256::ZERO,
            message,
        }
    }

    fn on_the_wire(service: &NetworkService, message: H2Message) -> Vec<u8> {
        crate::h2_v4::encode_gossip(&envelope(service, message)).unwrap()
    }

    /// 400 different headers with the leader's address and a wrong seal, from
    /// one peer and from five, then an honest block from the first of them and one
    /// from another peer. A vote and a Timeout by gossip from that first peer are
    /// handed up while most blocks wait. The other peer's block is taken. The
    /// first peer's is too while it has a place; without one it is ignored, and
    /// a fetch of it goes out at once.
    #[tokio::test]
    async fn wrong_seals_hold_up_no_vote_and_no_other_peers_block() {
        const WRONG: u64 = 400;
        for flooders in [1, 5] {
            let (mut service, _handle, mut events) = member_with_events(20);
            service.judge_blocks(GAS_LIMIT, Arc::new(SlowSeals));
            let peers: Vec<_> = (0..flooders).map(|_| PeerId::random()).collect();
            let mut header = numbered(0);
            for at in 0..WRONG {
                header.header.number = 1_000 + at;
                deliver(&mut service, peers[at as usize % peers.len()], &header);
            }
            let honest = numbered(7);
            deliver(&mut service, peers[0], &honest);
            deliver(&mut service, PeerId::random(), &numbered(8));

            let full = flooders == 1;
            let coming = blocks(&mut service).coming.contains_key(&hash_of(&honest));
            assert_eq!(coming, !full);
            let hash = hash_of(&honest);
            assert_eq!(service.hold_fetch(peers[0], hash), !full);
            service.forget_held_fetch(&hash);
            // Nothing is noted of it that would keep a fetch from going out.
            assert!(!service.recent_gov5_block_fulfilled.contains_key(&hash));
            assert!(!service.recent_gov5_block_requests.contains_key(&hash));
            assert!(service.pending_gov5_block_requests.is_empty());
            assert!(!service.gov5_served_blocks.contains_key(&hash));

            for message in vote_and_timeout() {
                let data = on_the_wire(&service, message);
                let topic = service.h2_v4_topic_hash.clone().unwrap();
                gossip(&mut service, peers[0], topic, data);
            }
            let stats = service.gossip_validation_stats();
            let (mut messages, mut handed_up) = (0, 0);
            tokio::time::timeout(Duration::from_secs(60), async {
                while stats.received() < WRONG + 4 {
                    service.keep_checks_going();
                    assert!(blocks(&mut service).running <= BLOCK_WORKERS);
                    while let Ok(event) = events.try_recv() {
                        match event {
                            NetworkEvent::H2V4Message { .. } => {
                                messages += 1;
                                assert!(blocks(&mut service).queues.len() > 128);
                            }
                            NetworkEvent::Gov5Block { .. } => handed_up += 1,
                            other => panic!("not expected: {other:?}"),
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("every message gets its report");
            while let Ok(event) = events.try_recv() {
                assert!(matches!(event, NetworkEvent::Gov5Block { .. }));
                handed_up += 1;
            }
            // Two run and the rest of the bound waits.
            let placed = if full {
                (PEER_BLOCKS + BLOCK_WORKERS) as u64
            } else {
                WRONG
            };
            let taken = if full { 1 } else { 2 };
            assert_eq!((messages, handed_up), (2, taken));
            assert_eq!(stats.rejected(), placed);
            assert_eq!(stats.ignored(), if full { WRONG + 1 - placed } else { 0 });
            assert_eq!(stats.accepted(), 2 + taken);
            let blocks = blocks(&mut service);
            assert!(blocks.places.is_empty() && blocks.coming.is_empty());
        }
    }

    /// Counts the checks that began and those that ended, of messages and blocks.
    #[derive(Default)]
    struct Steps {
        messages: [AtomicUsize; 2],
        seals: [AtomicUsize; 2],
    }
    impl MessageVerifier for Steps {
        fn sender(&self, _: &H2V4Envelope) -> Checked {
            self.messages[0].fetch_add(1, Ordering::SeqCst);
            Checked::Good
        }
        fn certificates(&self, _: &H2V4Envelope) -> Checked {
            self.messages[1].fetch_add(1, Ordering::SeqCst);
            Checked::Good
        }
    }
    impl BlockSealVerifier for Steps {
        fn names_leader(&self, header: &Profile1Header) -> Checked {
            Seals::default().names_leader(header)
        }
        fn block_seal(&self, header: &Profile1Header) -> Checked {
            self.seals[0].fetch_add(1, Ordering::SeqCst);
            let checked = Seals::default().block_seal(header);
            self.seals[1].fetch_add(1, Ordering::SeqCst);
            checked
        }
    }

    /// Reads by hash that do not end have every turn and every thread of the
    /// blocking pool. A vote, a Timeout and a block of the topic are checked and
    /// handed up all the same.
    #[test]
    fn checks_have_threads_of_their_own() {
        use crate::gov5_rpc::STORE_READS;
        use libp2p::request_response::Codec;
        let gate = Arc::new(std::sync::RwLock::new(()));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(STORE_READS)
            .enable_all()
            .build()
            .unwrap();
        // Let go before the runtime waits for its threads, also on a failure.
        let held = gate.write().unwrap();
        let started = Arc::new(AtomicUsize::new(0));
        let (at, opened) = (Arc::clone(&started), Arc::clone(&gate));
        let reader =
            Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None)).with_hash_reader(move |_| {
                at.fetch_add(1, Ordering::SeqCst);
                drop(opened.read());
                Ok(None)
            });
        runtime.block_on(async {
            for _ in 0..STORE_READS {
                let response = Gov5BlockByHashResponse {
                    whose: Some(PeerId::random()),
                    fallback: Some((reader.clone(), B256::ZERO)),
                    ..Default::default()
                };
                tokio::spawn(async move {
                    let protocol = libp2p::StreamProtocol::new("/by-hash");
                    let mut wire = futures::io::Cursor::new(Vec::new());
                    let mut codec = crate::gov5_rpc::Gov5BlockByHashCodec::default();
                    let _ = codec.write_response(&protocol, &mut wire, response).await;
                });
            }
            tokio::time::timeout(Duration::from_secs(20), async {
                while started.load(Ordering::SeqCst) < STORE_READS {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("every thread of the pool has a read");

            let (mut service, _handle, mut events) = member_with_events(20);
            let steps = Arc::new(Steps::default());
            let marks = Arc::new(EngineMarks::default());
            marks.set(20, 0);
            service
                .check_messages(steps.clone(), marks, [], QueueCaps::default())
                .unwrap();
            service.judge_blocks(GAS_LIMIT, steps.clone());
            let peer = PeerId::random();
            let start = Instant::now();
            deliver(&mut service, peer, &sealed(20, GAS_LIMIT, 1));
            for message in vote_and_timeout() {
                let data = on_the_wire(&service, message);
                let topic = service.h2_v4_topic_hash.clone().unwrap();
                gossip(&mut service, peer, topic, data);
            }
            let (mut messages, mut handed_up) = (0, 0);
            let ended = tokio::time::timeout(Duration::from_secs(5), async {
                while (messages, handed_up) != (2, 1) {
                    service.keep_checks_going();
                    while let Ok(event) = events.try_recv() {
                        match event {
                            NetworkEvent::H2V4Message { .. } => messages += 1,
                            NetworkEvent::Gov5Block { .. } => handed_up += 1,
                            other => panic!("not expected: {other:?}"),
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await;
            let count = |of: &[AtomicUsize; 2]| of.each_ref().map(|n| n.load(Ordering::SeqCst));
            let seen = format!(
                "after {:?}: {messages} of 2 messages and {handed_up} of 1 block handed up, \
                 checks of messages begun and ended {:?}, of seals {:?}",
                start.elapsed(),
                count(&steps.messages),
                count(&steps.seals),
            );
            println!("{seen}");
            assert!(ended.is_ok(), "{seen}");
            assert_eq!(started.load(Ordering::SeqCst), STORE_READS);
        });
        drop(held);
    }

    /// The bytes that wait are bounded for each listed peer, and for all others
    /// together; what is beyond is ignored and nobody is cut or paused.
    #[tokio::test]
    async fn waiting_blocks_are_bounded_in_bytes() {
        let mut service = member(20);
        let peers: [_; 4] = std::array::from_fn(|_| PeerId::random());
        let marks = Arc::new(EngineMarks::default());
        let listed = [peers[0], peers[1]];
        service
            .check_messages(Arc::new(Messages), marks, listed, QueueCaps::default())
            .unwrap();
        // Nothing starts, so all that has a place waits.
        blocks(&mut service).running = BLOCK_WORKERS;
        let stats = service.gossip_validation_stats();
        let mut waits = |peer: usize, tag: u8| {
            // No header is found in it before it has a place.
            let mut data = vec![0xff; PEER_BYTES / 2];
            data[100] = tag;
            let topic = service.gov5_block_topic_hash.clone().unwrap();
            let ignored = stats.ignored();
            gossip(&mut service, peers[peer], topic, data);
            stats.ignored() == ignored
        };
        assert!(waits(0, 1) && waits(0, 2) && !waits(0, 3));
        assert!(waits(1, 4), "another listed peer");
        assert!(waits(2, 5) && waits(3, 6), "two that are not listed");
        assert!(!waits(2, 7) && !waits(3, 8));
        assert_eq!((stats.received(), stats.ignored()), (3, 3));
    }

    /// Another gas limit, another beneficiary and a seal known to be wrong are
    /// refused at once, with every worker busy.
    #[tokio::test]
    async fn a_header_that_cannot_be_right_takes_no_place() {
        let mut service = member(20);
        let wrong = sealed(20, GAS_LIMIT, 2);
        assert_eq!(judged(&mut service, &wrong, &[], &[]), REFUSED);
        let mut other = sealed(20, GAS_LIMIT, 1);
        other.header.beneficiary = alloy_primitives::Address::repeat_byte(0x12);
        blocks(&mut service).running = BLOCK_WORKERS;
        let peer = PeerId::random();
        for header in [&wrong, &other, &sealed(20, GAS_LIMIT + 1, 1)] {
            deliver(&mut service, peer, header);
        }
        deliver(&mut service, peer, &sealed(NO_SET_FROM, GAS_LIMIT, 1));
        let stats = service.gossip_validation_stats();
        assert_eq!((stats.rejected(), stats.ignored()), (3, 1));
        assert!(blocks(&mut service).places.is_empty());
        deliver(&mut service, peer, &sealed(20, GAS_LIMIT, 1));
        assert_eq!(blocks(&mut service).places[&Some(peer)].0, 1);
    }

    /// A fetch of a block that came and is not judged yet waits for it: it is
    /// not sent when the block is handed up, it is when the block is refused, and
    /// after 50 ms in any case.
    #[tokio::test]
    async fn a_fetch_waits_for_a_block_that_came() {
        let ask = |service: &mut NetworkService, peer, block_hash| {
            service.handle_command(NetworkCommand::RequestGov5BlockByHash { peer, block_hash });
            blocks(service).held.contains_key(&block_hash)
        };
        let peer = PeerId::random();
        for (number, handed_up) in [(7, true), (1_000, false)] {
            let (mut service, _handle, mut events) = member_with_events(20);
            service.judge_blocks(GAS_LIMIT, Arc::new(SlowSeals));
            let block = numbered(number);
            let hash = hash_of(&block);
            assert!(!ask(&mut service, peer, hash), "it has not come");
            deliver(&mut service, peer, &block);
            assert!(ask(&mut service, peer, hash));
            // Due when it is judged, not by the clock.
            blocks(&mut service).held.get_mut(&hash).unwrap().0 += Duration::from_secs(600);
            let done = tokio::time::timeout(
                Duration::from_secs(10),
                super::judged(&mut service.block_checks),
            );
            let done = done.await.expect("judged").expect("a block");
            service.finish_block(done);
            assert!(blocks(&mut service).held.is_empty());
            assert!(blocks(&mut service).coming.is_empty());
            assert_eq!(events.try_recv().is_ok(), handed_up);
        }

        let mut service = member(20);
        blocks(&mut service).running = BLOCK_WORKERS;
        let block = numbered(7);
        let hash = hash_of(&block);
        deliver(&mut service, peer, &block);
        assert!(ask(&mut service, peer, hash));
        let asked = Instant::now();
        assert!(super::judged(&mut service.block_checks).await.is_none());
        assert!(asked.elapsed() < Duration::from_secs(5));
        service.keep_blocks_going();
        assert!(blocks(&mut service).held.is_empty(), "sent");
        assert!(blocks(&mut service).coming.contains_key(&hash));
    }

    /// A block of a view outside the window takes no place and is not handed up;
    /// at both ends of the window it is taken. One proposed again in a later view
    /// and seen for the first time is passed on. The lower end counts from the
    /// stored commit, after a restart and before any commit of this run.
    #[tokio::test]
    async fn a_block_outside_the_window_is_left() {
        let mut service = member(39);
        service.note_committed_view(38);
        // An older certificate moves nothing.
        service.note_committed_view(7);
        let (first, last) = (22, 39 + n42_consensus::FUTURE_VIEW_WINDOW);
        blocks(&mut service).running = BLOCK_WORKERS;
        let peer = PeerId::random();
        for view in [first - 1, last + 1] {
            deliver(&mut service, peer, &sealed(view, GAS_LIMIT, 1));
        }
        assert_eq!(service.gossip_validation_stats().ignored(), 2);
        assert!(blocks(&mut service).places.is_empty());
        for view in [first, last] {
            deliver(&mut service, peer, &sealed(view, GAS_LIMIT, 1));
        }
        assert_eq!(blocks(&mut service).places[&Some(peer)].0, 2);

        let mut judge = |view| judged(&mut service, &sealed(view, GAS_LIMIT, 1), &[], &[]);
        assert_eq!((judge(first - 1), judge(last + 1)), (LEFT, LEFT));
        // Proposed again in view 39.
        assert_eq!(judge(32), PASSED_ON);
    }

    /// `rlp` in snappy's format without any compression.
    fn other_encoding(rlp: &[u8]) -> Vec<u8> {
        let (mut data, mut length) = (Vec::new(), rlp.len());
        while length >= 0x80 {
            data.push(length as u8 | 0x80);
            length >>= 7;
        }
        data.push(length as u8);
        for literal in rlp.chunks(60) {
            data.push(((literal.len() - 1) << 2) as u8);
            data.extend_from_slice(literal);
        }
        data
    }

    /// The same block in a second encoding is not passed on and not handed up
    /// again, whether it comes later or waits beside the first.
    #[tokio::test]
    async fn a_block_is_passed_on_once_whatever_its_encoding() {
        let block = sealed(20, GAS_LIMIT, 1);
        let rlp = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[]);
        let encodings = [
            crate::snappy_pool::raw_compress(&rlp).unwrap(),
            other_encoding(&rlp),
        ];
        assert_ne!(encodings[0], encodings[1]);
        for together in [false, true] {
            let (mut service, _handle, mut events) = member_with_events(20);
            let topic = service.gov5_block_topic_hash.clone().unwrap();
            for data in &encodings {
                gossip(&mut service, PeerId::random(), topic.clone(), data.clone());
                if !together {
                    while blocks(&mut service).running > 0 {
                        let done = super::judged(&mut service.block_checks).await;
                        service.finish_block(done.unwrap());
                    }
                }
            }
            let waits = usize::from(together) * 2;
            assert_eq!(blocks(&mut service).running, waits);
            for _ in 0..waits {
                let done = super::judged(&mut service.block_checks).await;
                service.finish_block(done.unwrap());
            }
            let stats = service.gossip_validation_stats();
            assert_eq!((stats.accepted(), stats.ignored()), (1, 1));
            assert!(events.try_recv().is_ok());
            assert!(events.try_recv().is_err());
        }

        // One that was pushed or fetched first is passed on once all the same.
        for fetched in [false, true] {
            let mut service = member(20);
            match fetched {
                false => service.retain_gov5_served_block_unverified(&rlp),
                true => service.retain_gov5_served_block(&rlp, None),
            }
            .unwrap();
            assert_eq!(judged(&mut service, &block, &[], &[]), PASSED_ON);
            assert_eq!(judged(&mut service, &block, &[], &[]), LEFT);
        }
    }

    /// A swarm on the topics that connects to `address` and is driven by the test.
    fn raw_peer(genesis: B256, address: &Multiaddr) -> Swarm<N42Behaviour> {
        let mut config = crate::transport::TransportConfig::for_network_size(4);
        config.profile1_max_block_bytes = Some(64 << 20);
        let mut swarm = crate::transport::build_interop_participant_swarm(
            libp2p::identity::Keypair::generate_ed25519(),
            config,
            0,
            genesis,
        )
        .unwrap();
        for topic in &crate::gossipsub::profile1::g2_topics(genesis, true) {
            swarm.behaviour_mut().gossipsub.subscribe(topic).unwrap();
        }
        swarm.dial(address.clone()).unwrap();
        swarm
    }

    /// With real routers: a peer without a place left delivers the block first
    /// and it is ignored; the copy of another peer is a repeat to gossip and never
    /// comes up. A vote by gossip from the first peer is handed up all the same,
    /// and the block is had by hash.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_block_without_a_place_is_had_by_hash() {
        let (mut client, handle, mut events) = member_with_events(20);
        let (mut server, _server_handle, mut server_events) = member_with_events(20);
        let block = sealed(20, GAS_LIMIT, 1);
        assert_eq!(judged(&mut server, &block, &[], &[]), PASSED_ON);
        let address = listening(&mut client).await;
        let genesis = client.h2_v4_identity.unwrap().genesis_hash;
        let raw_peer = || raw_peer(genesis, &address);
        let (mut first, mut second) = (raw_peer(), raw_peer());
        let full = (PEER_BLOCKS, 0);
        blocks(&mut client)
            .places
            .insert(Some(*first.local_peer_id()), full);

        let [vote, _] = vote_and_timeout();
        let vote = on_the_wire(&client, vote);
        let rlp = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[]);
        let wire = crate::snappy_pool::raw_compress(&rlp).unwrap();
        let hash = hash_of(&block);
        let stats = client.gossip_validation_stats();
        let server_peer = *server.swarm.local_peer_id();
        server.swarm.dial(address.clone()).unwrap();
        tokio::spawn(server.run());
        tokio::spawn(client.run());
        tokio::spawn(async move { while server_events.recv().await.is_some() {} });

        let (mut first_sent, mut vote_sent) = (false, false);
        let mut second_sent: Option<Instant> = None;
        let (mut votes, mut fetched) = (0, None);
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        tokio::time::timeout(Duration::from_secs(40), async {
            while votes == 0 || fetched.is_none() {
                tokio::select! {
                    _ = first.select_next_some() => {}
                    _ = second.select_next_some() => {}
                    _ = tick.tick() => {
                        let block_topic = gov5_block_topic(genesis);
                        if !first_sent {
                            let gossip = &mut first.behaviour_mut().gossipsub;
                            first_sent = gossip.publish(block_topic, wire.clone()).is_ok();
                        } else if stats.ignored() == 0 {
                        } else if !vote_sent {
                            let gossip = &mut first.behaviour_mut().gossipsub;
                            vote_sent = gossip.publish(h2_v4_topic(), vote.clone()).is_ok();
                        } else if let Some(at) = second_sent {
                            // Time enough for the copy to come up, if it did.
                            if at.elapsed() > Duration::from_secs(1) {
                                handle.request_gov5_block_by_hash(server_peer, hash).unwrap();
                            }
                        } else {
                            let gossip = &mut second.behaviour_mut().gossipsub;
                            second_sent = gossip
                                .publish(block_topic, wire.clone())
                                .is_ok()
                                .then(Instant::now);
                        }
                    }
                    event = events.recv() => match event.expect("the client runs") {
                        NetworkEvent::H2V4Message { .. } => votes += 1,
                        NetworkEvent::Gov5BlockFetched { rlp, .. } => fetched = Some(rlp.into_vec()),
                        NetworkEvent::Gov5Block { .. } => panic!("the block had no place"),
                        _ => {}
                    }
                }
            }
        })
        .await
        .expect("the vote and the block come");
        assert_eq!((votes, fetched), (1, Some(rlp)));
        // The block once and the vote: the second copy got no report.
        assert_eq!((stats.received(), stats.ignored()), (2, 1));
    }

    async fn listening(service: &mut NetworkService) -> Multiaddr {
        service
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } =
                    service.swarm.select_next_some().await
                {
                    break address;
                }
            }
        })
        .await
        .expect("listener ready")
    }

    /// What the client gets when it asks the server for `hash`, both over real
    /// routers.
    async fn fetched(
        (mut server, mut server_events): (NetworkService, mpsc::Receiver<NetworkEvent>),
        (mut client, handle, mut events): (
            NetworkService,
            NetworkHandle,
            mpsc::Receiver<NetworkEvent>,
        ),
        hash: B256,
    ) -> (B256, Vec<u8>) {
        let address = listening(&mut server).await;
        let server_peer = *server.swarm.local_peer_id();
        client.swarm.dial(address).unwrap();
        tokio::spawn(server.run());
        tokio::spawn(client.run());
        tokio::spawn(async move { while server_events.recv().await.is_some() {} });

        tokio::time::timeout(Duration::from_secs(30), async {
            let mut ask = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = ask.tick() => handle
                        .request_gov5_block_by_hash(server_peer, hash)
                        .unwrap(),
                    event = events.recv() => if let NetworkEvent::Gov5BlockFetched {
                        requested_hash,
                        rlp,
                        ..
                    } = event.expect("the client runs")
                    {
                        break (requested_hash, rlp.into_vec());
                    }
                }
            }
        })
        .await
        .expect("the block is served by hash")
    }

    /// A block the topic ignored, of a view beyond the window, under it or without
    /// a known set, is had by hash from a member that took it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_block_ignored_on_the_topic_is_fetched_by_hash() {
        let (mut server, _server_handle, server_events) = member_with_events(NO_SET_FROM - 1);
        let (mut client, handle, events) = member_with_events(20);
        let far = sealed(NO_SET_FROM - 1, GAS_LIMIT, 1);
        assert_eq!(judged(&mut server, &far, &[], &[]), PASSED_ON);
        assert_eq!(judged(&mut client, &far, &[], &[]), LEFT);
        client.note_committed_view(2 * NO_SET_FROM);
        assert_eq!(judged(&mut client, &far, &[], &[]), LEFT);
        client.profile1_committed_view = None;
        // The client does not know the set of that view.
        client.judge_blocks(GAS_LIMIT, Arc::new(NoSets));
        assert_eq!(judged(&mut client, &far, &[], &[]), LEFT);
        assert!(client.gov5_served_blocks.is_empty());

        let rlp = crate::gov5_block::encode_profile1_block_rlp(&far, &[], &[]);
        let hash = attributable_hash(&rlp).unwrap();
        let served = fetched((server, server_events), (client, handle, events), hash).await;
        assert_eq!(served, (hash, rlp));
    }

    /// At most two different blocks of one header view are passed on; a refused one
    /// does not count. The third is left, is not kept and is had by hash.
    #[tokio::test]
    async fn a_third_block_of_a_view_is_had_by_hash() {
        let (mut server, _server_handle, server_events) = member_with_events(20);
        let (mut client, handle, events) = member_with_events(20);
        let nth = |number: u64| {
            let mut header = sealed(20, GAS_LIMIT, 1);
            header.header.number = number;
            header.seal(&key(1)).unwrap();
            header
        };
        let [first, second, third, fourth] = std::array::from_fn(|n| nth(n as u64 + 1));
        let mut wrong = nth(5);
        wrong.seal(&key(2)).unwrap();
        assert_eq!(judged(&mut client, &wrong, &[], &[]), REFUSED);
        assert_eq!(judged(&mut client, &first, &[], &[]), PASSED_ON);
        assert_eq!(judged(&mut client, &first, &[], &[]), LEFT);
        assert_eq!(judged(&mut client, &second, &[], &[]), PASSED_ON);
        assert!(!blocks(&mut client).passed_on[&20].beyond);
        assert_eq!(judged(&mut client, &third, &[], &[]), LEFT);
        assert!(blocks(&mut client).passed_on[&20].beyond);
        let hash = hash_of(&third);
        assert!(!client.gov5_served_blocks.contains_key(&hash));
        // From here on another one of that view takes no place.
        deliver(&mut client, PeerId::random(), &fourth);
        assert!(blocks(&mut client).places.is_empty());
        assert_eq!(blocks(&mut client).running, 0);
        // Another view has its own two, and a view under the window is forgotten.
        assert_eq!(
            judged(&mut client, &sealed(40, GAS_LIMIT, 1), &[], &[]),
            PASSED_ON
        );
        client.note_committed_view(37);
        assert_eq!(
            judged(&mut client, &sealed(41, GAS_LIMIT, 1), &[], &[]),
            PASSED_ON
        );
        let views: Vec<_> = blocks(&mut client).passed_on.keys().copied().collect();
        assert_eq!(views, [40, 41]);

        let rlp = crate::gov5_block::encode_profile1_block_rlp(&third, &[], &[]);
        server.retain_gov5_served_block_unverified(&rlp).unwrap();
        let served = fetched((server, server_events), (client, handle, events), hash).await;
        assert_eq!(served, (hash, rlp));
    }

    /// Three members with real routers: the leader pushes the block to the second,
    /// then publishes it. The third is connected to the second alone, got no push,
    /// and has the block by the topic.
    #[tokio::test]
    async fn a_pushed_block_goes_on_to_a_member_that_got_no_push() {
        let (mut second, _second_handle, mut second_events) = member_with_events(20);
        second
            .trust_signed_messages_without_peer_bindings()
            .unwrap();
        let address = listening(&mut second).await;
        let second_peer = *second.swarm.local_peer_id();
        let stats = second.gossip_validation_stats();
        let genesis = second.h2_v4_identity.unwrap().genesis_hash;
        let mut leader = raw_peer(genesis, &address);
        let (mut third, _third_handle, mut third_events) = member_with_events(20);
        third.swarm.dial(address).unwrap();
        tokio::spawn(second.run());
        tokio::spawn(third.run());

        let block = sealed(20, GAS_LIMIT, 1);
        let rlp = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[]);
        let wire = crate::snappy_pool::raw_compress(&rlp).unwrap();
        let (mut pushed, mut published): (Option<Instant>, _) = (None, false);
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let came = tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                tokio::select! {
                    event = leader.select_next_some() => {
                        if let SwarmEvent::ConnectionEstablished { peer_id, .. } = event {
                            let request = Gov5BlockPushRequest {
                                rlp: rlp.clone(),
                                fork_digest: [0x5A; 4],
                            };
                            let push = &mut leader.behaviour_mut().gov5_block_push;
                            push.send_request(&peer_id, request);
                        }
                    }
                    // Time enough for the meshes, and for the block to come to the
                    // third without the topic, if it did.
                    _ = tick.tick() => if !published
                        && pushed.is_some_and(|at| at.elapsed() > Duration::from_secs(3))
                    {
                        let gossip = &mut leader.behaviour_mut().gossipsub;
                        published = gossip.publish(gov5_block_topic(genesis), wire.clone()).is_ok();
                    },
                    event = second_events.recv() => {
                        if let NetworkEvent::Gov5Block { .. } = event.expect("the second runs") {
                            pushed.get_or_insert_with(Instant::now);
                        }
                    }
                    event = third_events.recv() => {
                        if let NetworkEvent::Gov5Block { source, rlp } =
                            event.expect("the third runs")
                        {
                            assert!(published, "by the topic only");
                            break (source, rlp.into_vec());
                        }
                    }
                }
            }
        })
        .await
        .expect("the block comes to the third");
        assert_eq!(came, (second_peer, rlp));
        assert_eq!(stats.accepted(), 1);
    }

    /// Hands up a block of `bytes` that nobody asked for, or one that was asked
    /// for; returns whether it was kept.
    fn hand_up(service: &mut NetworkService, source: PeerId, asked: bool, bytes: usize) -> bool {
        let rlp = vec![0_u8; bytes].into();
        service.hand_up_event(match asked {
            false => NetworkEvent::Gov5Block { source, rlp },
            true => NetworkEvent::Gov5BlockFetched {
                source,
                requested_hash: B256::ZERO,
                rlp,
            },
        })
    }

    /// 3,000 blocks from one peer and from eight while the engine takes nothing:
    /// a vote and a Timeout from one of them and from another peer are kept,
    /// behind at most 64 blocks. A block the engine has taken makes room.
    #[tokio::test]
    async fn blocks_in_the_lane_leave_room_for_votes() {
        for (flooders, kept) in [(1, PER_PEER.0), (8, IN_ALL.0)] {
            let (mut service, _handle, mut events) = member_with_events(20);
            let peers: Vec<_> = (0..flooders).map(|_| PeerId::random()).collect();
            for at in 0..3_000 {
                hand_up(&mut service, peers[at % flooders], false, 1);
            }
            for source in [peers[0], PeerId::random()] {
                for message in vote_and_timeout() {
                    let envelope = Box::new(envelope(&service, message));
                    assert!(service.hand_up_event(NetworkEvent::H2V4Message { source, envelope }));
                }
            }
            assert!(hand_up(&mut service, peers[0], true, 1), "counted apart");

            // A block of the topic without room does not count as handed up.
            let id = gossipsub::MessageId::from(vec![1]);
            let rlp = crate::gov5_block::encode_profile1_block_rlp(&numbered(7), &[], &[]);
            let judged = Judged::PassOn {
                rlp,
                hash: hash_of(&numbered(7)),
                view: 20,
                leader: LEADER,
            };
            assert!(!service.answer_block(peers[0], &id, judged));

            for _ in 0..kept {
                let event = events.try_recv().unwrap();
                assert!(matches!(event, NetworkEvent::Gov5Block { .. }));
            }
            for _ in 0..4 {
                let event = events.try_recv().unwrap();
                assert!(matches!(event, NetworkEvent::H2V4Message { .. }));
            }
            assert!(hand_up(&mut service, peers[0], false, 1));
        }
    }

    /// Of 20 blocks of 64 MiB from five peers 512 MiB are kept, two a peer at
    /// most. The first block of a peer is kept though all room is used, also one
    /// larger than a peer's bound.
    #[tokio::test]
    async fn the_first_block_of_a_peer_always_has_room_in_the_lane() {
        const LARGEST: usize = 64 << 20;
        let (mut service, _handle, _events) = member_with_events(20);
        let peers: [_; 5] = std::array::from_fn(|_| PeerId::random());
        let mut kept = [0; 5];
        for at in 0..20 {
            kept[at % 5] += usize::from(hand_up(&mut service, peers[at % 5], false, LARGEST));
        }
        assert_eq!(kept.iter().sum::<usize>() * LARGEST, IN_ALL.1);
        assert!(kept.iter().all(|kept| (1..=2).contains(kept)));

        for bytes in [LARGEST, PER_PEER.1 + 1] {
            let other = PeerId::random();
            assert!(hand_up(&mut service, other, false, bytes));
            assert!(!hand_up(&mut service, other, false, LARGEST));
        }
        assert!(hand_up(&mut service, peers[0], true, LARGEST));
    }

    /// A fetched block for which the lane has no room is told of as a failed
    /// fetch; asked for again at once, it comes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fetched_block_without_room_in_the_lane_is_had_again_at_once() {
        let (mut server, _server_handle, mut server_events) = member_with_events(20);
        let (mut client, handle, mut events) = member_with_events(20);
        let block = sealed(20, GAS_LIMIT, 1);
        assert_eq!(judged(&mut server, &block, &[], &[]), PASSED_ON);
        let hash = hash_of(&block);
        let address = listening(&mut server).await;
        let server_peer = *server.swarm.local_peer_id();
        for _ in 0..ASKED.0 {
            assert!(hand_up(&mut client, server_peer, true, 1));
        }
        client.swarm.dial(address).unwrap();
        tokio::spawn(server.run());
        tokio::spawn(client.run());
        tokio::spawn(async move { while server_events.recv().await.is_some() {} });

        // What is not dropped keeps its room.
        let mut waiting = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut ask = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = ask.tick() => handle
                        .request_gov5_block_by_hash(server_peer, hash)
                        .unwrap(),
                    event = events.recv() => match event.expect("the client runs") {
                        NetworkEvent::Gov5BlockFetchFailed {
                            block_hash,
                            error,
                            permanent,
                            wrong_body,
                            ..
                        } if error == NO_LANE_ROOM => {
                            assert_eq!((block_hash, permanent, wrong_body), (hash, false, false));
                            break;
                        }
                        NetworkEvent::Gov5BlockFetched { requested_hash, .. }
                            if requested_hash == hash => panic!("there was no room"),
                        event => waiting.push(event),
                    }
                }
            }
        })
        .await
        .expect("the fetch fails for want of room");
        drop(waiting);
        handle
            .request_gov5_block_by_hash(server_peer, hash)
            .unwrap();
        // Well before the 30 s for which a delivered block is not fetched again.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let NetworkEvent::Gov5BlockFetched { requested_hash, .. } =
                    events.recv().await.expect("the client runs")
                {
                    assert_eq!(requested_hash, hash);
                    break;
                }
            }
        })
        .await
        .expect("the block comes");
    }

    /// The lane to the engine and the commands to the network are full at once:
    /// a command returns after its short wait, and both sides go on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_queues_both_ways_do_not_block_each_other() {
        let (mut service, handle, _) = member_with_events(20);
        let (events_tx, mut events) = mpsc::channel(16);
        service.consensus_event_tx = events_tx;
        let peers: [_; 8] = std::array::from_fn(|_| PeerId::random());
        for at in 0..1_000 {
            hand_up(&mut service, peers[at % 8], false, 1);
        }
        let [vote, _] = vote_and_timeout();
        let vote = envelope(&service, vote);
        assert!(service.hand_up_event(NetworkEvent::H2V4Message {
            source: peers[0],
            envelope: Box::new(vote.clone()),
        }));
        while handle
            .request_gov5_block_by_hash(peers[0], B256::ZERO)
            .is_ok()
        {}
        let asked = Instant::now();
        assert!(handle.broadcast_h2_v4_reliable(vote.clone()).await.is_err());
        assert!(asked.elapsed() < 10 * command_send_timeout());

        tokio::spawn(service.run());
        tokio::time::timeout(Duration::from_secs(10), async {
            while handle.broadcast_h2_v4_reliable(vote.clone()).await.is_err() {}
            loop {
                let event = events.recv().await.expect("the service runs");
                if matches!(event, NetworkEvent::H2V4Message { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("both sides go on");
    }

    /// Without Profile 1 the lane has no bound for blocks of its own.
    #[tokio::test]
    async fn the_bound_of_the_lane_holds_on_profile_1_only() {
        let (mut service, _handle, _events) = member_with_events(20);
        service.profile1 = None;
        let peer = PeerId::random();
        for _ in 0..1_000 {
            assert!(hand_up(&mut service, peer, false, 1));
        }
    }

    /// All unlisted deliverers have the room of one peer together. A block that
    /// was asked for and finds no room does not count as lost.
    #[tokio::test]
    async fn unlisted_peers_share_one_room_and_no_fetched_block_is_lost() {
        let (mut service, _handle, mut events) = member_with_events(20);
        let listed: [_; 2] = std::array::from_fn(|_| PeerId::random());
        let marks = Arc::new(EngineMarks::default());
        service
            .check_messages(Arc::new(Messages), marks, listed, QueueCaps::default())
            .unwrap();
        let mut kept = 0;
        for _ in 0..100 {
            kept += usize::from(hand_up(&mut service, PeerId::random(), false, 1));
        }
        assert_eq!(kept, PER_PEER.0);
        assert!(hand_up(&mut service, listed[0], false, 1));

        service.arrivals.mark(1);
        service.answer_tickets();
        for at in 0..ASKED.0 {
            assert!(hand_up(&mut service, listed[at % 2], true, 1));
        }
        assert!(!hand_up(&mut service, listed[0], true, 1));
        service.arrivals.mark(2);
        service.answer_tickets();
        let mut answered = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let NetworkEvent::ArrivalsHandedUp {
                ticket,
                all_checked,
                ..
            } = event
            {
                answered.push((ticket, all_checked));
            }
        }
        // The blocks nobody asked for were lost only to their peers' own bound.
        assert_eq!(answered, [(1, true), (2, true)]);
    }

    /// Runs a peer that answers each request by hash after a time with these
    /// bytes, or never. Gives its id and how often it was connected and asked.
    fn answering(
        mut peer: Swarm<N42Behaviour>,
        answer: Option<(Duration, Vec<u8>)>,
    ) -> (PeerId, Arc<[AtomicUsize; 2]>) {
        use libp2p::request_response::{Event, Message};
        let (id, seen) = (*peer.local_peer_id(), Arc::<[AtomicUsize; 2]>::default());
        let counts = seen.clone();
        tokio::spawn(async move {
            let mut open = VecDeque::new();
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            loop {
                tokio::select! {
                    event = peer.select_next_some() => match event {
                        SwarmEvent::ConnectionEstablished { .. } => {
                            counts[0].fetch_add(1, Ordering::Relaxed);
                        }
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gov5BlockByHash(
                            Event::Message { message: Message::Request { channel, .. }, .. },
                        )) => {
                            counts[1].fetch_add(1, Ordering::Relaxed);
                            open.push_back((Instant::now(), channel));
                        }
                        _ => {}
                    },
                    _ = tick.tick() => {
                        let Some((after, rlp)) = &answer else { continue };
                        while open.front().is_some_and(|(at, _)| at.elapsed() >= *after)
                            && let Some((_, channel)) = open.pop_front()
                        {
                            let rlp = rlp.clone().into();
                            let response = Gov5BlockByHashResponse { rlp, ..Default::default() };
                            let by_hash = &mut peer.behaviour_mut().gov5_block_by_hash;
                            let _ = by_hash.send_response(channel, response);
                        }
                    }
                }
            }
        });
        (id, seen)
    }

    /// A running member, a block, and three connected peers that answer a request
    /// for it so.
    struct Fetching {
        handle: NetworkHandle,
        events: mpsc::Receiver<NetworkEvent>,
        hash: B256,
        peers: Vec<(PeerId, Arc<[AtomicUsize; 2]>)>,
    }

    impl Fetching {
        /// `Some((after, true))` answers with the block, `false` with nothing.
        async fn start<const N: usize>(answers: [Option<(Duration, bool)>; N]) -> Self {
            let block = sealed(20, GAS_LIMIT, 1);
            let rlp = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[]);
            let bytes = |has: bool| if has { rlp.clone() } else { Vec::new() };
            let answers = answers.map(|answer| answer.map(|(after, has)| (after, bytes(has))));
            Self::with(member_with_events(20), &block, answers).await
        }

        async fn with<const N: usize>(
            (mut client, handle, events): (
                NetworkService,
                NetworkHandle,
                mpsc::Receiver<NetworkEvent>,
            ),
            block: &Profile1Header,
            answers: [Option<(Duration, Vec<u8>)>; N],
        ) -> Self {
            let address = listening(&mut client).await;
            let genesis = client.h2_v4_identity.unwrap().genesis_hash;
            tokio::spawn(client.run());
            let peers: Vec<_> = answers
                .into_iter()
                .map(|answer| answering(raw_peer(genesis, &address), answer))
                .collect();
            tokio::time::timeout(Duration::from_secs(30), async {
                while peers
                    .iter()
                    .any(|(_, seen)| seen[0].load(Ordering::Relaxed) == 0)
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the peers connect");
            // The member's side of the connections.
            tokio::time::sleep(Duration::from_millis(500)).await;
            Self {
                handle,
                events,
                hash: hash_of(block),
                peers,
            }
        }

        fn ask(&self, peer: usize) {
            let peer = self.peers[peer].0;
            self.handle
                .request_gov5_block_by_hash(peer, self.hash)
                .unwrap();
        }

        /// The next end of a fetch: from whom, and whether the block came.
        async fn ended(&mut self) -> (PeerId, bool) {
            loop {
                match self.events.recv().await.expect("the member runs") {
                    NetworkEvent::Gov5BlockFetched { source, .. } => return (source, true),
                    NetworkEvent::Gov5BlockFetchFailed { source, .. } => return (source, false),
                    _ => {}
                }
            }
        }

        fn asked(&self) -> Vec<usize> {
            let asked = self.peers.iter();
            asked
                .map(|(_, seen)| seen[1].load(Ordering::Relaxed))
                .collect()
        }
    }

    /// Five peers with the block, each of which needs as long for its answer, and
    /// the next one asked every 2 s, as the engine does: the first reply is taken,
    /// once, and at most four requests go out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_reply_by_hash_is_taken() {
        for (seconds, requests) in [(5, [1, 1, 1, 0, 0]), (9, [1, 1, 1, 1, 0])] {
            let answer = Some((Duration::from_secs(seconds), true));
            let mut fetching = Fetching::start([answer; 5]).await;
            let mut every = tokio::time::interval(Duration::from_secs(2));
            let mut next = 0..5;
            let started = Instant::now();
            let ended = tokio::time::timeout(Duration::from_secs(seconds + 5), async {
                loop {
                    // Asks before it takes an end, so that neither is lost.
                    every.tick().await;
                    if let Some(peer) = next.next() {
                        fetching.ask(peer);
                    }
                    let end = every.period();
                    if let Ok(ended) = tokio::time::timeout(end, fetching.ended()).await {
                        break ended;
                    }
                }
            })
            .await;
            assert_eq!(
                ended.expect("the block comes"),
                (fetching.peers[0].0, true),
                "{seconds} s"
            );
            assert!(started.elapsed() < Duration::from_secs(seconds + 1));
            // The last request went out at most 6 s after the first.
            let again = tokio::time::timeout(Duration::from_secs(7), fetching.ended()).await;
            assert!(again.is_err(), "it comes once");
            assert_eq!(fetching.asked(), requests, "{seconds} s");
        }
    }

    /// A wrong body under the right header is no answer: the engine is told so and
    /// the next peer's body is taken.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn after_a_wrong_body_by_hash_the_next_peers_is_taken() {
        let block = sealed(20, GAS_LIMIT, 1);
        let answers = [Some(any_reward()), None].map(|reward| {
            let rewards: Vec<_> = reward.into_iter().collect();
            let rlp = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &rewards);
            Some((Duration::ZERO, rlp))
        });
        let mut fetching = Fetching::with(member_with_events(20), &block, answers).await;
        for (peer, good) in [(0, false), (1, true)] {
            fetching.ask(peer);
            let ended = tokio::time::timeout(Duration::from_secs(5), fetching.ended()).await;
            assert_eq!(ended.expect("at once"), (fetching.peers[peer].0, good));
        }
        assert_eq!(fetching.asked(), [1, 1]);
    }

    /// A body that waits for a worker keeps its request open: no other peer is
    /// asked for the hash meanwhile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_other_peer_is_asked_while_a_body_waits_for_its_check() {
        let mut client = member_with_events(20);
        blocks(&mut client.0).running = BLOCK_WORKERS;
        let block = sealed(20, GAS_LIMIT, 1);
        let rlp = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[]);
        let good = Some((Duration::ZERO, rlp));
        let mut fetching = Fetching::with(client, &block, [good.clone(), good]).await;
        fetching.ask(0);
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            fetching.ask(1);
        }
        let ended = tokio::time::timeout(Duration::from_secs(1), fetching.ended()).await;
        assert!(ended.is_err(), "still in its check");
        assert_eq!(fetching.asked(), [1, 0]);
    }

    /// Of two bodies of one hash one is decoded at a time: the second, when the
    /// first was wrong. One without room for its bytes is told of as a failed
    /// fetch that is no fault of its sender.
    #[tokio::test]
    async fn bodies_by_hash_wait_for_the_workers() {
        let (mut service, _handle, mut events) = member_with_events(20);
        let block = sealed(20, GAS_LIMIT, 1);
        let hash = hash_of(&block);
        let asked = |service: &mut NetworkService, hash| {
            let (peer, now) = (PeerId::random(), Instant::now());
            let by_hash = &mut service.swarm.behaviour_mut().gov5_block_by_hash;
            let request = crate::gov5_rpc::Gov5BlockByHashRequest { block_hash: hash };
            let id = by_hash.send_request(&peer, request);
            let pending = &mut service.pending_gov5_block_requests;
            pending.insert(id, (hash, peer, now));
            (peer, id)
        };
        let body =
            |rewards: &[_]| crate::gov5_block::encode_profile1_block_rlp(&block, &[], rewards);
        blocks(&mut service).running = BLOCK_WORKERS;
        let ((first, one), (second, two)) = (asked(&mut service, hash), asked(&mut service, hash));
        service.take_fetched_block(first, one, body(&[any_reward()]));
        service.take_fetched_block(second, two, body(&[]));
        assert_eq!(blocks(&mut service).fetched.len(), 2);
        assert_eq!(service.pending_gov5_block_requests.len(), 2);

        blocks(&mut service).running = 0;
        for (peer, waits) in [(first, 1), (second, 0)] {
            service.run_block_checks();
            assert_eq!(blocks(&mut service).running, 1, "one of a hash at a time");
            assert_eq!(blocks(&mut service).fetched.len(), waits);
            assert!(events.try_recv().is_err());
            let done = super::judged(&mut service.block_checks).await;
            service.finish_block(done.unwrap());
            match events.try_recv().unwrap() {
                NetworkEvent::Gov5BlockFetchFailed {
                    source,
                    permanent,
                    wrong_body,
                    ..
                } => assert_eq!(
                    (source, permanent, wrong_body, waits),
                    (peer, false, true, 1)
                ),
                NetworkEvent::Gov5BlockFetched { source, .. } => {
                    assert_eq!((source, waits), (peer, 0));
                }
                other => panic!("not expected: {other:?}"),
            }
        }
        assert!(service.pending_gov5_block_requests.is_empty());
        assert!(!service.is_decoding(&hash));

        blocks(&mut service).running = BLOCK_WORKERS;
        let (peer, request) = asked(&mut service, B256::ZERO);
        blocks(&mut service).fetched.push_back(Fetched {
            peer,
            request,
            hash: B256::ZERO,
            rlp: vec![0; FETCHED_BYTES],
        });
        let (peer, id) = asked(&mut service, hash);
        service.take_fetched_block(peer, id, body(&[]));
        assert!(matches!(
            events.try_recv().unwrap(),
            NetworkEvent::Gov5BlockFetchFailed { source, wrong_body: false, permanent: false, .. }
                if source == peer
        ));
        assert!(!service.pending_gov5_block_requests.contains_key(&id));
        blocks(&mut service).fetched.clear();
        let (peer, id) = asked(&mut service, hash);
        service.take_fetched_block(peer, id, body(&[]));
        assert!(service.is_decoding(&hash), "the first always fits");
    }

    /// An unchecked body that is asked for is decoded once for all who wait, the
    /// ninth request of one peer is answered at once, and one whose peer is gone is
    /// forgotten. Of two bodies the good one is served, a wrong one never. A block
    /// stored here is served whatever comes under its hash, after two checks at
    /// most; one that is not is told of as a miss.
    #[tokio::test]
    async fn an_unchecked_body_is_served_after_one_check() {
        use libp2p::request_response::{Event, Message};
        let block = sealed(20, GAS_LIMIT, 1);
        let body =
            |rewards: &[_]| crate::gov5_block::encode_profile1_block_rlp(&block, &[], rewards);
        let (good, wrong) = (body(&[]), body(&[any_reward()]));
        let more = [2, 3].map(|count| body(&vec![any_reward(); count]));
        let hash = hash_of(&block);
        // The bodies held, those that come during the checks, how many checks the
        // requests wait for, whether the block is stored and whether it is served.
        for (held, during, checks, stored, served) in [
            (vec![&good], vec![], 1, false, true),
            (vec![&wrong], vec![], 1, false, false),
            (vec![&wrong], vec![], 1, true, true),
            (vec![&wrong, &good], vec![], 2, false, true),
            (vec![&good, &wrong], vec![], 1, false, true),
            (vec![&wrong], more.iter().collect(), 2, false, false),
            (vec![&wrong], more.iter().collect(), 2, true, true),
        ] {
            let (mut service, _handle, _events) = member_with_events(20);
            let address = listening(&mut service).await;
            let genesis = service.h2_v4_identity.unwrap().genesis_hash;
            let member = *service.swarm.local_peer_id();
            if stored {
                let good = good.clone();
                let reader = Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None));
                // Once in the canonical chain and once kept apart from it.
                let reader = if during.is_empty() {
                    reader.with_hash_reader(move |_| Ok(Some(good.clone())))
                } else {
                    let good = Arc::new(good);
                    let kept = move |peer: Option<PeerId>, asked: B256| {
                        (peer != Some(member) && asked == hash).then(|| Arc::clone(&good))
                    };
                    reader.with_kept_body(kept)
                };
                service.gov5_canonical_blocks = Some(reader);
            }
            blocks(&mut service).running = BLOCK_WORKERS;
            for body in &held {
                service.retain_gov5_served_block_unverified(body).unwrap();
            }
            assert_eq!(blocks(&mut service).disputed.len(), held.len() - 1);

            let mut peers: Vec<_> = (0..3).map(|_| raw_peer(genesis, &address)).collect();
            // What each peer was answered: with the body, and without one.
            let mut answers = [(0, 0); 3];
            macro_rules! until {
                ($done:expr) => {
                    tokio::time::timeout(Duration::from_secs(20), async {
                        while !$done {
                            let next = futures::future::select_all(
                                peers.iter_mut().map(|peer| peer.select_next_some()),
                            );
                            tokio::select! {
                                event = service.swarm.select_next_some() => {
                                    service.handle_swarm_event(event);
                                }
                                (event, at, _) = next => match event {
                                    SwarmEvent::ConnectionEstablished { .. } => {
                                        for _ in 0..[PEER_ASKS + 1, 1, 1][at] {
                                            let request = Gov5BlockByHashRequest { block_hash: hash };
                                            let by_hash = &mut peers[at].behaviour_mut().gov5_block_by_hash;
                                            by_hash.send_request(&member, request);
                                        }
                                    }
                                    SwarmEvent::Behaviour(N42BehaviourEvent::Gov5BlockByHash(event)) => match event {
                                        Event::Message { message: Message::Response { response, .. }, .. } => {
                                            assert_eq!(*response.rlp, good);
                                            answers[at].0 += 1;
                                        }
                                        Event::OutboundFailure { error, .. } => {
                                            let error = error.to_string();
                                            assert!(error.contains("returned status 1"), "{error}");
                                            answers[at].1 += 1;
                                        }
                                        _ => {}
                                    },
                                    _ => {}
                                },
                                () = tokio::time::sleep(Duration::from_millis(20)) => {}
                            }
                        }
                    })
                    .await
                    .expect("in time")
                };
            }
            let at_once = if stored { (1, 0) } else { (0, 1) };
            until!(blocks(&mut service).asks.len() == PEER_ASKS + 2 && answers[0] != (0, 0));
            assert_eq!(answers, [at_once, (0, 0), (0, 0)]);
            peers.pop();
            let open = |blocks: &BlockChecks| {
                let open = blocks.asks.iter().filter(|ask| ask.channel.is_open());
                open.count()
            };
            until!(open(blocks(&mut service)) == PEER_ASKS + 1);

            blocks(&mut service).running = 0;
            for check in 0..checks {
                service.run_block_checks();
                service.run_block_checks();
                assert_eq!(blocks(&mut service).running, 1, "one check at a time");
                assert_eq!(blocks(&mut service).asks.len(), PEER_ASKS + 1);
                assert!(blocks(&mut service).disputed.is_empty());
                if let Some(body) = during.get(check) {
                    service.retain_gov5_served_block_unverified(body).unwrap();
                }
                let done = super::judged(&mut service.block_checks).await;
                service.finish_block(done.unwrap());
            }
            assert!(blocks(&mut service).asks.is_empty());
            service.run_block_checks();
            // The last body that came is still looked at.
            let left = usize::from(!during.is_empty());
            assert_eq!(blocks(&mut service).running, left);
            if left > 0 {
                let done = super::judged(&mut service.block_checks).await;
                service.finish_block(done.unwrap());
            }
            assert!(blocks(&mut service).settling.is_empty());
            until!(answers[0].0 + answers[0].1 == PEER_ASKS + 1 && answers[1] != (0, 0));
            let waited = if served {
                (PEER_ASKS, 0)
            } else {
                (0, PEER_ASKS)
            };
            let all = (waited.0 + at_once.0, waited.1 + at_once.1);
            assert_eq!(answers[..2], [all, (waited.0.min(1), waited.1.min(1))]);
            let kept = service.gov5_served_blocks.get(&hash);
            let kept = kept.map(|kept| kept.verified);
            assert_eq!(kept, (served && !stored).then_some(true));
        }
    }

    /// A leader's own body takes the place of a wrong one, also while that is
    /// decoded, and is not replaced afterwards.
    #[tokio::test]
    async fn an_own_body_replaces_one_in_its_check() {
        let (mut service, _handle, _events) = member_with_events(20);
        let block = sealed(20, GAS_LIMIT, 1);
        let own = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[]);
        let wrong = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[any_reward()]);
        let mut second = wrong.clone();
        *second.last_mut().unwrap() ^= 1;
        for body in [&wrong, &second] {
            service.retain_gov5_served_block_unverified(body).unwrap();
        }
        assert_eq!(blocks(&mut service).running, 1);
        service.handle_command(NetworkCommand::BroadcastGov5Block(own.clone()));
        service.retain_gov5_served_block_unverified(&wrong).unwrap();
        let done = super::judged(&mut service.block_checks).await;
        service.finish_block(done.unwrap());
        service.run_block_checks();
        assert_eq!(blocks(&mut service).running, 0);
        let held = &service.gov5_served_blocks[&hash_of(&block)];
        assert_eq!((&*held.rlp, held.verified), (&own, true));
        assert!(held.own && held.other.is_none());
    }

    /// A block that passed the check of the topic is held as checked: also beside
    /// a wrong one that was pushed before, which a check still looks at, and one
    /// pushed later takes no place.
    #[tokio::test]
    async fn a_block_of_the_topic_is_held_as_checked() {
        let block = sealed(20, GAS_LIMIT, 1);
        let good = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[]);
        let wrong = crate::gov5_block::encode_profile1_block_rlp(&block, &[], &[any_reward()]);
        let mut second = wrong.clone();
        *second.last_mut().unwrap() ^= 1;
        for before in [vec![], vec![&wrong], vec![&wrong, &second]] {
            let (mut service, _handle, _events) = member_with_events(20);
            for body in &before {
                service.retain_gov5_served_block_unverified(body).unwrap();
            }
            let looked_at = blocks(&mut service).running;
            assert_eq!(looked_at, usize::from(before.len() == 2));
            let judged = Judged::PassOn {
                rlp: good.clone(),
                hash: hash_of(&block),
                view: 20,
                leader: LEADER,
            };
            let id = gossipsub::MessageId::from(vec![1]);
            assert!(service.answer_block(PeerId::random(), &id, judged));
            service.retain_gov5_served_block_unverified(&wrong).unwrap();
            assert_eq!(blocks(&mut service).running, looked_at);
            if looked_at > 0 {
                let done = super::judged(&mut service.block_checks).await;
                service.finish_block(done.unwrap());
            }
            let held = &service.gov5_served_blocks[&hash_of(&block)];
            assert_eq!((&*held.rlp, held.verified), (&good, true));
            assert!(held.other.is_none() && !held.own);
        }
    }

    /// Two bodies that nobody asks for are settled all the same.
    #[tokio::test]
    async fn the_good_one_of_two_bodies_stays() {
        let block = sealed(20, GAS_LIMIT, 1);
        let [good, wrong] = [None, Some(any_reward())].map(|reward| {
            let rewards: Vec<_> = reward.into_iter().collect();
            crate::gov5_block::encode_profile1_block_rlp(&block, &[], &rewards)
        });
        for (first, second) in [(&good, &wrong), (&wrong, &good)] {
            let mut service = member(20);
            for body in [first, second] {
                service.retain_gov5_served_block_unverified(body).unwrap();
            }
            assert_eq!(blocks(&mut service).running, 1);
            let done = super::judged(&mut service.block_checks).await;
            service.finish_block(done.unwrap());
            let held = &service.gov5_served_blocks[&hash_of(&block)];
            assert_eq!((&*held.rlp, held.verified), (&good, first == &good));
            assert!(held.other.is_none());
        }
    }

    /// Two peers that never answer: a third is asked two seconds after the second.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_silent_peers_do_not_hold_up_a_fetch() {
        let good = Some((Duration::ZERO, true));
        let mut fetching = Fetching::start([None, None, good]).await;
        for peer in 0..3 {
            if peer > 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            fetching.ask(peer);
        }
        let third = fetching.peers[2].0;
        let ended = tokio::time::timeout(Duration::from_secs(2), fetching.ended()).await;
        assert_eq!(ended.expect("the block comes"), (third, true));
        assert_eq!(fetching.asked(), [1, 1, 1]);
    }

    /// While the first request is open the second peer has not got the block: that
    /// is told of at once, and so is that the first is still open; the third peer
    /// is asked without a wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn not_here_is_told_of_while_another_request_is_open() {
        let (empty, good) = (Some((Duration::ZERO, false)), Some((Duration::ZERO, true)));
        let mut fetching = Fetching::start([None, empty, good]).await;
        fetching.ask(0);
        tokio::time::sleep(Duration::from_millis(1600)).await;
        // The engine asks the next peer when a fetch has failed.
        for (peer, next) in [(1, false), (0, false), (2, true)] {
            fetching.ask(peer);
            let ended = tokio::time::timeout(Duration::from_secs(1), fetching.ended()).await;
            assert_eq!(ended.expect("at once"), (fetching.peers[peer].0, next));
        }
        assert_eq!(fetching.asked(), [1, 1, 1]);
    }
}
