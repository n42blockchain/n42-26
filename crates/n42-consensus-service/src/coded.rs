//! A block sent as coded shards (bench only, `N42_CODED_BLOCKS=1`, 7 members).
//!
//! The leader cuts the encoded block into frames of 4 MiB and codes each into
//! six shards, any four of which rebuild it. Every voter gets the shard of its
//! own seat and passes it on to the other five. The rebuilt bytes enter the
//! node as a pushed block does; what a vote needs is unchanged.
//!
//! Wire form of a shard: the signed part (tag, view, blake3 and length of the
//! block, frame number, the blake3 of all six shards), the leader's signature,
//! the shard's place, the shard. Which place belongs to which voter follows
//! from the seats alone.

use crate::net_port::ConsensusNetwork;
use n42_consensus::{ValidatorSet, validator::LeaderSelector};
use n42_network::{MAX_BLOCK_DIRECT_SIZE, NetworkEvent, PeerId, coded_block_tag};
use n42_primitives::{BlsSecretKey, BlsSignature};
use rustfs_erasure_codec::galois_8::ReedSolomon;
use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc::RecvTimeoutError,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

const DATA: usize = 4;
const SHARDS: usize = 6;
const FRAME: usize = 4 * 1024 * 1024;
const TAG: [u8; 8] = coded_block_tag::SHARD;
const ASK_TAG: [u8; 8] = coded_block_tag::ASK;
/// Tag, view, block id, block length, frame number.
const HASHES: usize = 8 + 8 + 32 + 8 + 4;
const SIGNED: usize = HASHES + SHARDS * 32;
const HEAD: usize = SIGNED + 96;
/// Tag, block id, frame number, the places held.
const ASK: usize = 8 + 32 + 4 + 1;
/// Views from the current one on for which shards are kept, one block each.
const VIEWS: u64 = 4;
/// Silence after the last shard of a view before missing ones are asked for.
const ASK_AFTER: Duration = Duration::from_millis(150);
const SWITCH: &str = "N42_CODED_BLOCKS";
const RATE: &str = "N42_BLOCK_DIRECT_MBIT";

type Message = Arc<Vec<u8>>;
type Hash = [u8; 32];

struct Setup {
    key: BlsSecretKey,
    me: u32,
    validators: ValidatorSet,
}

/// Block id and its frames as sent, with the answers given (peer, frame).
type Sent = (Hash, Vec<[Message; SHARDS]>, HashSet<(PeerId, u32)>);

static SETUP: OnceLock<Setup> = OnceLock::new();
static VIEW: AtomicU64 = AtomicU64::new(1);
/// The last blocks this node sent as leader.
static SENT: Mutex<VecDeque<Sent>> = Mutex::new(VecDeque::new());

/// Why this node must not start with `N42_CODED_BLOCKS=1`, or `None` when it
/// may (or the switch is off). The same for `N42_BLOCK_DIRECT_MBIT`.
pub fn refusal(profile1_node: bool) -> Option<String> {
    refusal_from(profile1_node, |name| std::env::var(name).ok())
}

fn refusal_from(profile1_node: bool, var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let on = |name: &str| var(name).as_deref() == Some("1");
    // The held rate of the block lane is of the same bench and refused alike.
    let set = [(SWITCH, on(SWITCH)), (RATE, var(RATE).is_some())];
    let (switch, _) = set.into_iter().find(|(_, set)| *set)?;
    if !on("N42_BENCH_UNSAFE") {
        return Some(format!(
            "{switch} refused: a bench-only switch; set N42_BENCH_UNSAFE=1"
        ));
    }
    profile1_node.then(|| format!("{switch} refused: the genesis is Profile 1"))
}

/// Whether blocks go out as shards: the switch is on and [`start`] ran.
pub(crate) fn enabled() -> bool {
    SETUP.get().is_some()
}

/// The view this node is in.
pub(crate) fn at_view(view: u64) {
    VIEW.store(view, Ordering::Relaxed);
}

/// Bench fault of this member (`N42_CODED_FAULT`): `silent` passes nothing
/// on, `garbage` passes changed bytes on, `mix` signs a shard of another
/// encoding as leader.
fn fault() -> &'static str {
    static FAULT: OnceLock<String> = OnceLock::new();
    FAULT.get_or_init(|| std::env::var("N42_CODED_FAULT").unwrap_or_default())
}

fn codec() -> &'static ReedSolomon {
    static CODEC: OnceLock<ReedSolomon> = OnceLock::new();
    CODEC.get_or_init(|| ReedSolomon::new(DATA, SHARDS - DATA).expect("4 + 2 is a valid code"))
}

/// The voter that place `place` belongs to: the voters by seat, the leader
/// left out.
fn owner(place: usize, leader: u32) -> u32 {
    place as u32 + u32::from(place as u32 >= leader)
}

fn shard_len(block_len: usize, frame: usize) -> usize {
    (block_len - frame * FRAME).min(FRAME).div_ceil(DATA)
}

/// What the head of a shard message names; `None` unless it is well formed
/// and the shard has the length that follows from it.
struct Head {
    view: u64,
    id: Hash,
    len: usize,
    frame: usize,
    place: usize,
}

fn head(message: &[u8]) -> Option<Head> {
    if message.len() <= HEAD || message[..8] != TAG {
        return None;
    }
    let len = usize::try_from(u64::from_le_bytes(message[48..56].try_into().ok()?)).ok()?;
    let frame = u32::from_le_bytes(message[56..HASHES].try_into().ok()?) as usize;
    let place = message[HEAD] as usize;
    let fits = (1..=MAX_BLOCK_DIRECT_SIZE).contains(&len)
        && frame < len.div_ceil(FRAME)
        && place < SHARDS
        && message.len() == HEAD + 1 + shard_len(len, frame);
    fits.then(|| Head {
        view: u64::from_le_bytes(message[8..16].try_into().expect("8 bytes")),
        id: message[16..48].try_into().expect("32 bytes"),
        len,
        frame,
        place,
    })
}

fn listed(message: &[u8], place: usize) -> &[u8] {
    &message[HASHES + place * 32..][..32]
}

/// Codes frame `frame` of `block` into its six messages. With `mix` one shard
/// is of another encoding, signed all the same (bench fault).
fn encode(
    key: &BlsSecretKey,
    view: u64,
    id: &Hash,
    block: &[u8],
    frame: usize,
    mix: bool,
) -> [Message; SHARDS] {
    let size = shard_len(block.len(), frame);
    let bytes = &block[frame * FRAME..block.len().min((frame + 1) * FRAME)];
    let mut messages: [Vec<u8>; SHARDS] = std::array::from_fn(|place| {
        let mut message = vec![0; HEAD + 1 + size];
        message[HEAD] = place as u8;
        let from = (place * size).min(bytes.len());
        let part = &bytes[from..bytes.len().min(from + size)];
        if place < DATA {
            message[HEAD + 1..][..part.len()].copy_from_slice(part);
        }
        message
    });
    let (data, parity) = messages.split_at_mut(DATA);
    let data: Vec<&[u8]> = data.iter().map(|m| &m[HEAD + 1..]).collect();
    let mut parity: Vec<&mut [u8]> = parity.iter_mut().map(|m| &mut m[HEAD + 1..]).collect();
    codec()
        .encode_sep(&data, &mut parity)
        .expect("six shards of one length");
    if mix {
        parity[0][0] ^= 1;
    }
    let mut signed = Vec::with_capacity(HEAD);
    signed.extend_from_slice(&TAG);
    signed.extend_from_slice(&view.to_le_bytes());
    signed.extend_from_slice(id);
    signed.extend_from_slice(&(block.len() as u64).to_le_bytes());
    signed.extend_from_slice(&(frame as u32).to_le_bytes());
    for message in &messages {
        signed.extend_from_slice(blake3::hash(&message[HEAD + 1..]).as_bytes());
    }
    let signature = key.sign(&signed).to_bytes();
    signed.extend_from_slice(&signature);
    messages.map(|mut message| {
        message[..HEAD].copy_from_slice(&signed);
        Arc::new(message)
    })
}

/// Sends `block` as the leader of `view`: to each voter its own shards, frame
/// by frame.
pub(crate) async fn send(network: &dyn ConsensusNetwork, view: u64, block: Message) {
    let Some(setup) = SETUP.get() else { return };
    let id = *blake3::hash(&block).as_bytes();
    {
        let mut sent = SENT.lock().unwrap_or_else(PoisonError::into_inner);
        sent.truncate(1);
        sent.push_front((id, Vec::new(), HashSet::new()));
    }
    for frame in 0..block.len().div_ceil(FRAME) {
        let block = Arc::clone(&block);
        let coded = tokio::task::spawn_blocking(move || {
            encode(&setup.key, view, &id, &block, frame, fault() == "mix")
        });
        let Ok(messages) = coded.await else {
            warn!(target: "n42::cl::coded", view, frame, "coding a frame failed");
            return;
        };
        {
            let mut sent = SENT.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = sent.iter_mut().find(|entry| entry.0 == id) {
                entry.1.push(messages.clone());
            }
        }
        for (seat, peer) in network.all_validator_peers() {
            let Some(place) = (0..SHARDS).find(|place| owner(*place, setup.me) == seat) else {
                continue;
            };
            if let Err(error) = network
                .send_block_direct_reliable(peer, Arc::clone(&messages[place]))
                .await
            {
                warn!(target: "n42::cl::coded", view, frame, seat, %error, "shard not sent");
            }
        }
    }
}

#[derive(Clone, Default)]
struct Frame {
    /// The signed part and its signature, once checked; empty before.
    head: Vec<u8>,
    shards: [Option<Message>; SHARDS],
    whole: bool,
    asked: bool,
}

struct Block {
    view: u64,
    id: Hash,
    len: usize,
    leader: u32,
    frames: Vec<Frame>,
    bytes: Vec<u8>,
    missing: usize,
    last: Instant,
    /// Rebuilt, or refused for its encoding: nothing more is kept for it.
    closed: bool,
    asks: u32,
}

/// The shards a voter holds, at most one block a view and [`VIEWS`] views.
struct Shards<'a> {
    me: u32,
    validators: &'a ValidatorSet,
    blocks: Vec<Block>,
}

struct Taken {
    view: u64,
    frame: usize,
    /// It is this voter's own shard, from the leader: pass it on.
    pass_on: bool,
}

impl Shards<'_> {
    /// Checks a shard that came from member `from` and keeps it.
    fn take(
        &mut self,
        from: u32,
        message: &Message,
        current: u64,
        now: Instant,
    ) -> Result<Taken, &'static str> {
        let Head {
            view,
            id,
            len,
            frame,
            place,
        } = head(message).ok_or("malformed")?;
        if !(current..current.saturating_add(VIEWS)).contains(&view) {
            return Err("view");
        }
        let leader = LeaderSelector::leader_for_view(view, self.validators);
        if leader == self.me || (from != leader && from != owner(place, leader)) {
            return Err("sender");
        }
        self.blocks.retain(|block| block.view >= current);
        let block = self.blocks.iter().position(|block| block.view == view);
        if block.is_some_and(|at| self.blocks[at].id != id || self.blocks[at].len != len) {
            return Err("second block of the view");
        }
        let known = block
            .map(|at| &self.blocks[at].frames[frame])
            .filter(|known| !known.head.is_empty());
        match known {
            Some(known) if known.head != message[..HEAD] => return Err("second head of the frame"),
            Some(_) => {}
            None => {
                let signature = message[SIGNED..HEAD].try_into().expect("96 bytes");
                let signature = BlsSignature::from_bytes(signature).map_err(|_| "signature")?;
                self.validators
                    .get_public_key(leader)
                    .map_err(|_| "leader")?
                    .verify(&message[..SIGNED], &signature)
                    .map_err(|_| "signature")?;
            }
        }
        let held = known.is_some_and(|known| known.shards[place].is_some());
        if !held && blake3::hash(&message[HEAD + 1..]).as_bytes() != listed(message, place) {
            return Err("hash");
        }
        let at = block.unwrap_or_else(|| {
            self.blocks.push(Block {
                view,
                id,
                len,
                leader,
                frames: vec![Frame::default(); len.div_ceil(FRAME)],
                bytes: vec![0; len],
                missing: len.div_ceil(FRAME),
                last: now,
                closed: false,
                asks: 0,
            });
            self.blocks.len() - 1
        });
        let block = &mut self.blocks[at];
        block.last = now;
        let entry = &mut block.frames[frame];
        if entry.head.is_empty() {
            entry.head = message[..HEAD].to_vec();
        }
        if !held && !entry.whole && !block.closed {
            entry.shards[place] = Some(Arc::clone(message));
        }
        Ok(Taken {
            view,
            frame,
            pass_on: from == leader && owner(place, leader) == self.me,
        })
    }

    /// Rebuilds the frame if four of its shards are there, and returns the
    /// block with its last frame. The missing shards are computed again from
    /// those four and must have the hashes the leader signed.
    fn rebuild(&mut self, view: u64, frame: usize) -> Result<Option<Vec<u8>>, &'static str> {
        let Some(block) = self.blocks.iter_mut().find(|block| block.view == view) else {
            return Ok(None);
        };
        let entry = &mut block.frames[frame];
        if block.closed || entry.whole || entry.shards.iter().flatten().count() < DATA {
            return Ok(None);
        }
        let held = std::mem::take(&mut entry.shards);
        let mut shards = held
            .each_ref()
            .map(|shard| shard.as_ref().map(|m| m[HEAD + 1..].to_vec()));
        let rebuilt = codec().reconstruct(&mut shards).is_ok()
            && (0..SHARDS)
                .filter(|place| held[*place].is_none())
                .all(|place| {
                    shards[place]
                        .as_ref()
                        .is_some_and(|s| blake3::hash(s).as_bytes() == listed(&entry.head, place))
                });
        entry.whole = true;
        if rebuilt {
            let end = block.bytes.len().min((frame + 1) * FRAME);
            let mut out = &mut block.bytes[frame * FRAME..end];
            for shard in shards.iter().take(DATA).flatten() {
                let part = shard.len().min(out.len());
                let (now, rest) = out.split_at_mut(part);
                now.copy_from_slice(&shard[..part]);
                out = rest;
            }
            block.missing -= 1;
            if block.missing > 0 {
                return Ok(None);
            }
            if blake3::hash(&block.bytes).as_bytes() == &block.id {
                block.closed = true;
                return Ok(Some(std::mem::take(&mut block.bytes)));
            }
        }
        block.closed = true;
        block.bytes = Vec::new();
        block
            .frames
            .iter_mut()
            .for_each(|f| f.shards = Default::default());
        Err("the encoding isn't one of a single block")
    }

    fn asked(&self, view: u64) -> u32 {
        let block = self.blocks.iter().find(|block| block.view == view);
        block.map_or(0, |block| block.asks)
    }

    /// The requests now due, each frame once: the leader and the message.
    fn asks(&mut self, now: Instant) -> Vec<(u32, Vec<u8>)> {
        let mut due = Vec::new();
        for block in &mut self.blocks {
            if block.closed || now.duration_since(block.last) < ASK_AFTER {
                continue;
            }
            for (frame, entry) in block.frames.iter_mut().enumerate() {
                if !entry.whole && !entry.asked {
                    entry.asked = true;
                    block.asks += 1;
                    due.push((block.leader, ask(&block.id, frame as u32, &entry.shards)));
                }
            }
        }
        due
    }
}

fn ask(id: &Hash, frame: u32, held: &[Option<Message>; SHARDS]) -> Vec<u8> {
    let places = (0..SHARDS).filter(|place| held[*place].is_some());
    let mask = places.fold(0u8, |mask, place| mask | 1 << place);
    [&ASK_TAG[..], &id[..], &frame.to_le_bytes()[..], &[mask][..]].concat()
}

/// The leader's answer to a request: as many shards as the asker needs to
/// have four, once for each peer and frame.
fn answer(sent: &mut VecDeque<Sent>, peer: PeerId, request: &[u8]) -> Vec<Message> {
    if request.len() != ASK {
        return Vec::new();
    }
    let frame = u32::from_le_bytes(request[40..44].try_into().expect("4 bytes"));
    let mask = request[44];
    let Some((_, frames, answered)) = sent.iter_mut().find(|entry| entry.0 == request[8..40])
    else {
        return Vec::new();
    };
    let Some(messages) = frames.get(frame as usize) else {
        return Vec::new();
    };
    if !answered.insert((peer, frame)) {
        return Vec::new();
    }
    let missing = messages
        .iter()
        .enumerate()
        .filter(|(place, _)| mask & (1 << place) == 0);
    let wanted = DATA.saturating_sub((mask & 0x3f).count_ones() as usize);
    missing
        .take(wanted)
        .map(|(_, message)| Arc::clone(message))
        .collect()
}

/// With the switch on, puts the shards' part between the network and the
/// node: every other event goes through as it came, a rebuilt block goes on
/// as if its leader had pushed it whole.
pub fn start(
    mut events: mpsc::Receiver<NetworkEvent>,
    network: Arc<dyn ConsensusNetwork>,
    key: BlsSecretKey,
    me: u32,
    validators: ValidatorSet,
) -> Result<mpsc::Receiver<NetworkEvent>, String> {
    if std::env::var(SWITCH).as_deref() != Ok("1") {
        return Ok(events);
    }
    if validators.len() as usize != SHARDS + 1 {
        return Err(format!(
            "{SWITCH} refused: it needs {} validators",
            SHARDS + 1
        ));
    }
    SETUP
        .set(Setup {
            key,
            me,
            validators,
        })
        .map_err(|_| format!("{SWITCH}: started twice"))?;
    let (out, node) = mpsc::channel(events.max_capacity());
    let (work, shards) = std::sync::mpsc::channel();
    let runtime = tokio::runtime::Handle::current();
    let whole = out.clone();
    std::thread::Builder::new()
        .name("coded-blocks".into())
        .spawn(move || run(&shards, &whole, network.as_ref(), &runtime))
        .map_err(|error| error.to_string())?;
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            let gone = match event {
                NetworkEvent::BlockAnnouncement { source, data } if coded_block_tag::is(&data) => {
                    work.send((source, Arc::new(data))).is_err()
                }
                event => out.send(event).await.is_err(),
            };
            if gone {
                return;
            }
        }
    });
    Ok(node)
}

fn run(
    messages: &std::sync::mpsc::Receiver<(PeerId, Message)>,
    out: &mpsc::Sender<NetworkEvent>,
    network: &dyn ConsensusNetwork,
    runtime: &tokio::runtime::Handle,
) {
    let setup = SETUP.get().expect("set before this thread");
    let mut shards = Shards {
        me: setup.me,
        validators: &setup.validators,
        blocks: Vec::new(),
    };
    let send = |peer: PeerId, message: Message| {
        if let Err(error) = runtime.block_on(network.send_block_direct_reliable(peer, message)) {
            warn!(target: "n42::cl::coded", %peer, %error, "message not sent");
        }
    };
    loop {
        let message = match messages.recv_timeout(Duration::from_millis(20)) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let peers = network.all_validator_peers();
        if let Some((source, message)) = message {
            if message[..8] == ASK_TAG {
                let answers = {
                    let mut sent = SENT.lock().unwrap_or_else(PoisonError::into_inner);
                    answer(&mut sent, source, &message)
                };
                info!(target: "n42::cl::coded", %source, shards = answers.len(), "N42_CODED_ANSWER");
                answers.into_iter().for_each(|answer| send(source, answer));
                continue;
            }
            let Some(from) = peers
                .iter()
                .find(|(_, peer)| *peer == source)
                .map(|(seat, _)| *seat)
            else {
                continue;
            };
            let view = VIEW.load(Ordering::Relaxed);
            let taken = match shards.take(from, &message, view, Instant::now()) {
                Ok(taken) => taken,
                Err(why) => {
                    metrics::counter!("n42_coded_shards_refused_total", "why" => why).increment(1);
                    debug!(target: "n42::cl::coded", from, view, why, "shard refused");
                    continue;
                }
            };
            if taken.pass_on && fault() != "silent" {
                let mut message = message;
                if fault() == "garbage"
                    && let Some(last) = Arc::make_mut(&mut message).last_mut()
                {
                    *last ^= 1;
                }
                let leader = LeaderSelector::leader_for_view(taken.view, &setup.validators);
                for (_, peer) in peers.iter().filter(|(seat, _)| *seat != leader) {
                    send(*peer, Arc::clone(&message));
                }
            }
            match shards.rebuild(taken.view, taken.frame) {
                Ok(Some(data)) => {
                    let asks = shards.asked(taken.view);
                    info!(target: "n42::cl::coded", view = taken.view, bytes = data.len(), asks, "N42_CODED_WHOLE");
                    let _ = out.blocking_send(NetworkEvent::BlockAnnouncement { source, data });
                }
                Ok(None) => {}
                Err(why) => {
                    metrics::counter!("n42_coded_blocks_refused_total").increment(1);
                    warn!(target: "n42::cl::coded", view = taken.view, why, "N42_CODED_REFUSED");
                }
            }
        }
        for (leader, request) in shards.asks(Instant::now()) {
            if let Some((_, peer)) = peers.iter().find(|(seat, _)| *seat == leader) {
                metrics::counter!("n42_coded_asks_total").increment(1);
                info!(target: "n42::cl::coded", leader, "N42_CODED_ASK");
                send(*peer, Arc::new(request));
            }
        }
    }
}

#[cfg(test)]
mod tests;
