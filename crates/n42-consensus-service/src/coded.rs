//! A block sent as coded shards (bench only, `N42_CODED_BLOCKS=1`, 7 members).
//!
//! The leader cuts the encoded block into frames of 4 MiB and codes each into
//! six shards, any four of which rebuild it. Every voter gets the shard of its
//! own seat and passes it on to the other five. The rebuilt bytes enter the
//! node as a pushed block does; what a vote needs is unchanged.
//!
//! The leader signs one root over the shards of all frames, so one encoding
//! of one block. The root is a tree: a frame's node is the hash over its six
//! shard hashes, above the frames it is binary. Each shard message proves
//! itself: the signed root, the signature, the frame's six hashes, the path.
//! Which shard belongs to which voter follows from the seats alone. A voter
//! codes a rebuilt frame again and compares: whichever four shards it had,
//! it refuses the same roots as every other voter. That refuses a root, never
//! a block hash.

use crate::net_port::ConsensusNetwork;
use n42_consensus::{ValidatorSet, validator::LeaderSelector};
use n42_network::{MAX_BLOCK_DIRECT_SIZE, NetworkEvent, PeerId, coded_block_tag};
use n42_primitives::{BlsSecretKey, BlsSignature};
use rayon::prelude::*;
use rustfs_erasure_codec::galois_8::ReedSolomon;
use std::{
    collections::VecDeque,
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
/// Tag, chain, view, block hash, blake3 and length of the encoded block, its
/// frame count, the code (4, 6), the root.
const SIGNED: usize = 8 + 8 + 8 + 32 + 32 + 8 + 4 + 2 + 32;
/// The signed part and its signature: the same in every shard of a block.
const HEAD: usize = SIGNED + 96;
/// Frame number and place, then the frame's hashes, its path, the shard.
const HASHES: usize = HEAD + 4 + 1;
const PATH: usize = HASHES + SHARDS * 32;
/// Tag, root, frame number, the places held.
const ASK: usize = 8 + 32 + 4 + 1;
/// Views from the current one on for which shards are kept.
const VIEWS: u64 = 4;
/// Signed roots kept of one view; the second is the leader's fault.
const ROOTS: usize = 2;
/// Most bytes of shards kept over all views and roots.
const KEPT: usize = 512 * 1024 * 1024;
/// How often the members are gone through for a missing frame.
const ROUNDS: u32 = 3;
/// Silence after the last shard of a block before missing ones are asked for,
/// and between two requests for one frame.
const ASK_AFTER: Duration = Duration::from_millis(150);
const SWITCH: &str = "N42_CODED_BLOCKS";
const RATE: &str = "N42_BLOCK_DIRECT_MBIT";

type Message = Arc<Vec<u8>>;
type Hash = [u8; 32];

struct Setup {
    chain: u64,
    key: BlsSecretKey,
    me: u32,
    validators: ValidatorSet,
}

/// Which places a member was given of a frame, by seat: none twice.
type Given = [u8; SHARDS + 1];

/// A block this node sent as leader.
struct Sent {
    root: Hash,
    frames: Vec<([Message; SHARDS], Given)>,
}

static SETUP: OnceLock<Setup> = OnceLock::new();
static VIEW: AtomicU64 = AtomicU64::new(1);
/// The last blocks this node sent as leader, at most [`KEPT`] bytes or one.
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
/// encoding as leader, `bad` sends changed bytes as leader to the first
/// place, `withhold` sends nothing as leader to the first two places and
/// answers no request.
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

fn hash(tag: u8, parts: &[&[u8]]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&[tag]);
    for part in parts {
        hasher.update(part);
    }
    *hasher.finalize().as_bytes()
}

/// The path length above `frames` frames.
fn depth(frames: usize) -> usize {
    frames.next_power_of_two().trailing_zeros() as usize
}

/// The root over the frames' nodes, and each frame's path. The frame count is
/// signed beside the root, so the zeros that fill up the last row are no
/// frames.
fn tree(mut row: Vec<Hash>) -> (Hash, Vec<Vec<u8>>) {
    let mut paths = vec![Vec::new(); row.len()];
    row.resize(row.len().next_power_of_two(), [0; 32]);
    let mut level = 0;
    while row.len() > 1 {
        for (frame, path) in paths.iter_mut().enumerate() {
            path.extend_from_slice(&row[(frame >> level) ^ 1]);
        }
        row = row
            .chunks(2)
            .map(|pair| hash(1, &[&pair[0], &pair[1]]))
            .collect();
        level += 1;
    }
    (row[0], paths)
}

/// What a shard message says of itself; `None` unless it is well formed, for
/// this code, and exactly as long as follows from it.
struct Named {
    chain: u64,
    view: u64,
    len: usize,
    frame: usize,
    place: usize,
    /// Where the shard begins.
    body: usize,
}

fn named(message: &[u8]) -> Option<Named> {
    if message.len() < PATH || message[..8] != TAG {
        return None;
    }
    let long = |at: usize| u64::from_le_bytes(message[at..at + 8].try_into().expect("8 bytes"));
    let int = |at: usize| u32::from_le_bytes(message[at..at + 4].try_into().expect("4 bytes"));
    let len = usize::try_from(long(88)).ok()?;
    if !(1..=MAX_BLOCK_DIRECT_SIZE).contains(&len)
        || message[100..102] != [DATA as u8, SHARDS as u8]
    {
        return None;
    }
    let frames = len.div_ceil(FRAME);
    let (frame, place) = (int(HEAD) as usize, message[HEAD + 4] as usize);
    let body = PATH + 32 * depth(frames);
    let fits = int(96) as usize == frames
        && frame < frames
        && place < SHARDS
        && message.len() == body + shard_len(len, frame);
    fits.then(|| Named {
        chain: long(8),
        view: long(16),
        len,
        frame,
        place,
        body,
    })
}

fn root(message: &[u8]) -> &[u8] {
    &message[SIGNED - 32..SIGNED]
}

/// The hash the message lists for the shard at `place`.
fn listed(message: &[u8], place: usize) -> &[u8] {
    &message[HASHES + place * 32..][..32]
}

/// Whether the frame's hashes lead to the signed root.
fn proves(message: &[u8], frame: usize, body: usize) -> bool {
    let mut node = hash(0, &[&message[HASHES..PATH]]);
    for (level, other) in message[PATH..body].chunks(32).enumerate() {
        node = match (frame >> level) & 1 {
            0 => hash(1, &[&node, other]),
            _ => hash(1, &[other, &node]),
        };
    }
    node == root(message)
}

/// The bytes of a block that shard `place` of `frame` holds, without filling.
fn part(len: usize, frame: usize, place: usize) -> std::ops::Range<usize> {
    let size = shard_len(len, frame);
    let end = len.min((frame + 1) * FRAME);
    let from = (frame * FRAME + place * size).min(end);
    from..end.min(from + size)
}

/// Codes `block` into six messages a frame. With `mix` one shard of each
/// frame is of another encoding, signed all the same (bench fault).
fn encode(
    chain: u64,
    key: &BlsSecretKey,
    view: u64,
    block_hash: &Hash,
    block: &[u8],
    mix: bool,
) -> Vec<[Message; SHARDS]> {
    let frames = block.len().div_ceil(FRAME);
    let body = PATH + 32 * depth(frames);
    let mut coded: Vec<_> = (0..frames)
        .into_par_iter()
        .map(|frame| {
            let mut messages: [Vec<u8>; SHARDS] = std::array::from_fn(|place| {
                let mut message = vec![0; body + shard_len(block.len(), frame)];
                message[HEAD..HEAD + 4].copy_from_slice(&(frame as u32).to_le_bytes());
                message[HEAD + 4] = place as u8;
                if place < DATA {
                    let bytes = &block[part(block.len(), frame, place)];
                    message[body..][..bytes.len()].copy_from_slice(bytes);
                }
                message
            });
            let (data, parity) = messages.split_at_mut(DATA);
            let data: Vec<&[u8]> = data.iter().map(|m| &m[body..]).collect();
            let mut parity: Vec<&mut [u8]> = parity.iter_mut().map(|m| &mut m[body..]).collect();
            codec()
                .encode_sep(&data, &mut parity)
                .expect("six shards of one length");
            if mix {
                parity[0][0] ^= 1;
            }
            let hashes = messages
                .each_ref()
                .map(|message| *blake3::hash(&message[body..]).as_bytes())
                .concat();
            (messages, hashes)
        })
        .collect();
    let (root, paths) = tree(coded.iter().map(|(_, hashes)| hash(0, &[hashes])).collect());
    let mut head = Vec::with_capacity(HEAD);
    head.extend_from_slice(&TAG);
    head.extend_from_slice(&chain.to_le_bytes());
    head.extend_from_slice(&view.to_le_bytes());
    head.extend_from_slice(block_hash);
    head.extend_from_slice(blake3::hash(block).as_bytes());
    head.extend_from_slice(&(block.len() as u64).to_le_bytes());
    head.extend_from_slice(&(frames as u32).to_le_bytes());
    head.extend_from_slice(&[DATA as u8, SHARDS as u8]);
    head.extend_from_slice(&root);
    let signature = key.sign(&head).to_bytes();
    head.extend_from_slice(&signature);
    for ((messages, hashes), path) in coded.iter_mut().zip(&paths) {
        for message in messages {
            message[..HEAD].copy_from_slice(&head);
            message[HASHES..PATH].copy_from_slice(hashes);
            message[PATH..body].copy_from_slice(path);
        }
    }
    coded
        .into_iter()
        .map(|(messages, _)| messages.map(Arc::new))
        .collect()
}

/// Sends `block` as the leader of `view`: to each voter its own shards, frame
/// by frame.
pub(crate) async fn send(
    network: &dyn ConsensusNetwork,
    view: u64,
    block_hash: Hash,
    block: Message,
) {
    let Some(setup) = SETUP.get() else { return };
    let start = Instant::now();
    let coded = tokio::task::spawn_blocking(move || {
        let mix = fault() == "mix";
        encode(setup.chain, &setup.key, view, &block_hash, &block, mix)
    });
    let Ok(frames) = coded.await else {
        warn!(target: "n42::cl::coded", view, "coding the block failed");
        return;
    };
    info!(target: "n42::cl::coded", view, us = start.elapsed().as_micros() as u64, "N42_CODED_SENT");
    {
        let mut sent = SENT.lock().unwrap_or_else(PoisonError::into_inner);
        sent.push_front(Sent {
            root: root(&frames[0][0]).try_into().expect("32 bytes"),
            frames: frames
                .iter()
                .map(|messages| (messages.clone(), Given::default()))
                .collect(),
        });
        let mut kept = 0;
        let fit = sent.iter().take_while(|sent| {
            kept += sent
                .frames
                .iter()
                .map(|(m, _)| m[0].len() * SHARDS)
                .sum::<usize>();
            kept <= KEPT
        });
        let fit = fit.count().clamp(1, 2);
        sent.truncate(fit);
    }
    let peers = network.all_validator_peers();
    for messages in frames {
        for (place, message) in messages.into_iter().enumerate() {
            if fault() == "withhold" && place < 2 {
                continue;
            }
            let mut message = message;
            if fault() == "bad"
                && place == 0
                && let Some(last) = Arc::make_mut(&mut message).last_mut()
            {
                *last ^= 1;
            }
            let seat = owner(place, setup.me);
            let Some((_, peer)) = peers.iter().find(|(of, _)| *of == seat) else {
                continue;
            };
            if let Err(error) = network.send_block_direct_reliable(*peer, message).await {
                warn!(target: "n42::cl::coded", view, seat, %error, "shard not sent");
            }
        }
    }
}

#[derive(Clone, Default)]
struct Frame {
    /// The shards held: up to four, and once rebuilt the four of the data.
    shards: [Option<Message>; SHARDS],
    /// The places of which a good shard came or was made.
    seen: u8,
    whole: bool,
    /// Requests made for it, and the last one's time.
    asks: u32,
    asked_at: Option<Instant>,
    given: Given,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    Whole,
    /// Its shards are no coding of the block the leader named.
    Bad,
}

/// One signed root and what is held of it.
struct Block {
    view: u64,
    leader: u32,
    /// The signed part and the signature.
    head: Vec<u8>,
    len: usize,
    frames: Vec<Frame>,
    last: Instant,
    state: State,
    /// Seats that brought a shard which doesn't fit the root.
    faulty: u8,
}

/// The shards a voter holds.
struct Shards<'a> {
    chain: u64,
    me: u32,
    validators: &'a ValidatorSet,
    /// In the order of their first shard.
    blocks: Vec<Block>,
}

/// Where a shard went.
struct Taken {
    root: Hash,
    frame: usize,
    /// The first sight of this voter's own shard: pass it on.
    pass_on: bool,
}

#[derive(Default)]
struct Rebuilt {
    /// This voter's own shard, if it had to be made here.
    own: Option<Message>,
    block: Option<Vec<u8>>,
}

fn bit(seat: u32) -> u8 {
    1u8.checked_shl(seat).unwrap_or(0)
}

impl Shards<'_> {
    /// Checks a shard that came from the member at seat `from` and keeps it.
    fn take(
        &mut self,
        from: u32,
        message: &Message,
        current: u64,
        now: Instant,
    ) -> Result<Taken, &'static str> {
        let Named {
            chain,
            view,
            len,
            frame,
            place,
            body,
        } = named(message).ok_or("malformed")?;
        if chain != self.chain {
            return Err("chain");
        }
        if !(current..current.saturating_add(VIEWS)).contains(&view) {
            return Err("view");
        }
        let leader = LeaderSelector::leader_for_view(view, self.validators);
        if leader == self.me {
            return Err("sender");
        }
        self.blocks.retain(|block| block.view >= current);
        let mut of_view = self.blocks.iter().filter(|block| block.view == view);
        if of_view.any(|block| block.faulty & bit(from) != 0) {
            return Err("sender of a shard that didn't fit");
        }
        let at = self
            .blocks
            .iter()
            .position(|block| block.head == message[..HEAD]);
        let asked = at.is_some_and(|at| self.asked(at, frame, from));
        if from != leader && from != owner(place, leader) && !asked {
            return Err("sender");
        }
        let at = match at {
            Some(at) => at,
            None => self.admit(leader, view, len, &message[..HEAD], now)?,
        };
        let block = &mut self.blocks[at];
        if block.state == State::Bad {
            return Err("bad root");
        }
        if block.frames[frame].seen & (1 << place) != 0 {
            return Err("repeated");
        }
        if !proves(message, frame, body)
            || blake3::hash(&message[body..]).as_bytes() != listed(message, place)
        {
            if from != leader {
                block.faulty |= bit(from);
            }
            return Err("doesn't fit the root");
        }
        block.last = now;
        let entry = &mut block.frames[frame];
        entry.seen |= 1 << place;
        if !entry.whole {
            entry.shards[place] = Some(Arc::clone(message));
        }
        let taken = Taken {
            root: root(message).try_into().expect("32 bytes"),
            frame,
            pass_on: owner(place, leader) == self.me,
        };
        self.trim(current, KEPT);
        Ok(taken)
    }

    /// Opens a block for a root not seen before, if the leader signed it.
    fn admit(
        &mut self,
        leader: u32,
        view: u64,
        len: usize,
        head: &[u8],
        now: Instant,
    ) -> Result<usize, &'static str> {
        let signature = head[SIGNED..].try_into().expect("96 bytes");
        let signature = BlsSignature::from_bytes(signature).map_err(|_| "signature")?;
        self.validators
            .get_public_key(leader)
            .map_err(|_| "leader")?
            .verify(&head[..SIGNED], &signature)
            .map_err(|_| "signature")?;
        let of_view: Vec<_> = self
            .blocks
            .iter()
            .filter(|block| block.view == view)
            .collect();
        if let Some(first) = of_view.first() {
            if of_view.len() >= ROOTS {
                return Err("third root of the view");
            }
            metrics::counter!("n42_coded_second_roots_total").increment(1);
            warn!(
                target: "n42::cl::coded",
                view,
                leader,
                first = %hex::encode(&first.head),
                second = %hex::encode(head),
                "N42_CODED_TWO_ROOTS: the leader signed two roots for one view"
            );
        }
        self.blocks.push(Block {
            view,
            leader,
            head: head.to_vec(),
            len,
            frames: vec![Frame::default(); len.div_ceil(FRAME)],
            last: now,
            state: State::Open,
            faulty: 0,
        });
        Ok(self.blocks.len() - 1)
    }

    /// Lets blocks go until at most `most` bytes of shards are kept: the
    /// farthest view first, in a view the later root first, and never the
    /// first root of the current view.
    fn trim(&mut self, current: u64, most: usize) {
        let kept = |block: &Block| -> usize {
            let shards = block
                .frames
                .iter()
                .flat_map(|frame| frame.shards.iter().flatten());
            shards.map(|shard| shard.len()).sum()
        };
        while self.blocks.iter().map(kept).sum::<usize>() > most {
            let first = self.blocks.iter().position(|block| block.view == current);
            let others = self
                .blocks
                .iter()
                .enumerate()
                .filter(|(at, _)| Some(*at) != first);
            let Some((at, _)) = others.max_by_key(|(at, block)| (block.view, *at)) else {
                return;
            };
            self.blocks.remove(at);
        }
    }

    /// The members in the order in which they are asked for a frame.
    fn order(&self, leader: u32) -> impl Iterator<Item = u32> + use<> {
        let me = self.me;
        let others = (0..=SHARDS as u32).filter(move |seat| *seat != leader && *seat != me);
        std::iter::once(leader).chain(others)
    }

    /// Whether the member at `seat` was asked for the frame.
    fn asked(&self, at: usize, frame: usize, seat: u32) -> bool {
        let block = &self.blocks[at];
        let asks = block.frames[frame].asks as usize;
        self.order(block.leader)
            .take(asks)
            .any(|asked| asked == seat)
    }

    /// Rebuilds the frame if four of its shards are there. The missing ones
    /// are computed from those four and must have the hashes the leader
    /// signed: so every choice of four comes to the same verdict.
    fn rebuild(&mut self, root: &Hash, frame: usize) -> Result<Rebuilt, &'static str> {
        let me = self.me;
        let mut rebuilt = Rebuilt::default();
        let Some(block) = self
            .blocks
            .iter_mut()
            .find(|b| b.head[SIGNED - 32..SIGNED] == root[..])
        else {
            return Ok(rebuilt);
        };
        let entry = &mut block.frames[frame];
        let held: Vec<Message> = entry.shards.iter().flatten().cloned().collect();
        if block.state != State::Open || entry.whole || held.len() < DATA {
            return Ok(rebuilt);
        }
        let body = held[0].len() - shard_len(block.len, frame);
        let mut shards = entry
            .shards
            .each_ref()
            .map(|shard| shard.as_ref().map(|m| m[body..].to_vec()));
        let fits = codec().reconstruct(&mut shards).is_ok()
            && shards.iter().enumerate().all(|(place, shard)| {
                entry.shards[place].is_some()
                    || shard.as_ref().is_some_and(|shard| {
                        blake3::hash(shard).as_bytes() == listed(&held[0], place)
                    })
            });
        if !fits {
            return Err(block.condemn());
        }
        let make = |place: usize| {
            let mut message = held[0][..body].to_vec();
            message[HEAD + 4] = place as u8;
            message.extend_from_slice(shards[place].as_deref().unwrap_or_default());
            Arc::new(message)
        };
        let leader = block.leader;
        rebuilt.own = (0..SHARDS)
            .find(|place| owner(*place, leader) == me && entry.seen & (1 << place) == 0)
            .map(&make);
        for (place, shard) in entry.shards.iter_mut().take(DATA).enumerate() {
            shard.get_or_insert_with(|| make(place));
        }
        entry.shards[DATA..].fill(None);
        entry.seen = (1 << SHARDS) - 1;
        entry.whole = true;
        if block.frames.iter().all(|frame| frame.whole) {
            let mut bytes = Vec::with_capacity(block.len);
            for (frame, entry) in block.frames.iter().enumerate() {
                for (place, shard) in entry.shards.iter().take(DATA).flatten().enumerate() {
                    let part = part(block.len, frame, place);
                    bytes.extend_from_slice(&shard[body..body + part.len()]);
                }
            }
            if blake3::hash(&bytes).as_bytes()[..] != block.head[56..88] {
                return Err(block.condemn());
            }
            block.state = State::Whole;
            rebuilt.block = Some(bytes);
        }
        Ok(rebuilt)
    }

    /// The requests now due: the seat asked and the message.
    fn asks(&mut self, current: u64, now: Instant) -> Vec<(u32, Vec<u8>)> {
        let mut due = Vec::new();
        for at in 0..self.blocks.len() {
            let order: Vec<u32> = self.order(self.blocks[at].leader).collect();
            let block = &mut self.blocks[at];
            if block.state != State::Open
                || block.view < current
                || now.duration_since(block.last) < ASK_AFTER
            {
                continue;
            }
            for (frame, entry) in block.frames.iter_mut().enumerate() {
                let waiting = entry
                    .asked_at
                    .is_some_and(|at| now.duration_since(at) < ASK_AFTER);
                if entry.whole || waiting || entry.asks >= ROUNDS * SHARDS as u32 {
                    continue;
                }
                let seat = order[entry.asks as usize % order.len()];
                entry.asks += 1;
                entry.asked_at = Some(now);
                due.push((
                    seat,
                    ask(&block.head[SIGNED - 32..SIGNED], frame, &entry.shards),
                ));
            }
        }
        due
    }

    /// The answer to a request of the member at `seat`.
    fn answer(&mut self, seat: u32, request: &[u8]) -> Vec<Message> {
        let block = self
            .blocks
            .iter_mut()
            .find(|b| b.head[SIGNED - 32..SIGNED] == request[8..40]);
        let Some(block) = block.filter(|block| block.state != State::Bad) else {
            return Vec::new();
        };
        let entry = block.frames.get_mut(asked_frame(request));
        entry.map_or_else(Vec::new, |entry| {
            give(&entry.shards, &mut entry.given, seat, request)
        })
    }

    fn asks_made(&self, root: &Hash) -> u32 {
        let block = self
            .blocks
            .iter()
            .find(|b| b.head[SIGNED - 32..SIGNED] == root[..]);
        block.map_or(0, |block| block.frames.iter().map(|frame| frame.asks).sum())
    }
}

impl Block {
    /// Marks the root bad and lets its shards go; its entry stays, so that
    /// nothing of it is taken again in its view.
    fn condemn(&mut self) -> &'static str {
        self.state = State::Bad;
        self.frames
            .iter_mut()
            .for_each(|frame| frame.shards = Default::default());
        "the shards are no coding of the signed block"
    }
}

fn ask(root: &[u8], frame: usize, held: &[Option<Message>; SHARDS]) -> Vec<u8> {
    let places = (0..SHARDS).filter(|place| held[*place].is_some());
    let mask = places.fold(0u8, |mask, place| mask | 1 << place);
    [
        &ASK_TAG[..],
        root,
        &(frame as u32).to_le_bytes()[..],
        &[mask][..],
    ]
    .concat()
}

fn asked_frame(request: &[u8]) -> usize {
    u32::from_le_bytes(request[40..44].try_into().expect("4 bytes")) as usize
}

/// As many of the shards as the asker needs to have four, none it holds and
/// none it was given before.
fn give(
    shards: &[Option<Message>; SHARDS],
    given: &mut Given,
    seat: u32,
    request: &[u8],
) -> Vec<Message> {
    let Some(given) = given.get_mut(seat as usize) else {
        return Vec::new();
    };
    let held = request[44];
    let wanted = DATA.saturating_sub((held & 0x3f).count_ones() as usize);
    let free = |place: &usize| (held | *given) & (1 << place) == 0 && shards[*place].is_some();
    let places: Vec<usize> = (0..SHARDS).filter(free).take(wanted).collect();
    places
        .into_iter()
        .filter_map(|place| {
            *given |= 1 << place;
            shards[place].clone()
        })
        .collect()
}

/// The answer from the blocks this node sent as leader.
fn answer_as_leader(seat: u32, request: &[u8]) -> Vec<Message> {
    let mut sent = SENT.lock().unwrap_or_else(PoisonError::into_inner);
    let sent = sent.iter_mut().find(|sent| sent.root == request[8..40]);
    let frame = sent.and_then(|sent| sent.frames.get_mut(asked_frame(request)));
    frame.map_or_else(Vec::new, |(messages, given)| {
        give(
            &messages.each_ref().map(|m| Some(Arc::clone(m))),
            given,
            seat,
            request,
        )
    })
}

/// With the switch on, puts the shards' part between the network and the
/// node: every other event goes through as it came, a rebuilt block goes on
/// as if its leader had pushed it whole.
pub fn start(
    mut events: mpsc::Receiver<NetworkEvent>,
    network: Arc<dyn ConsensusNetwork>,
    chain: u64,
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
            chain,
            key,
            me,
            validators,
        })
        .map_err(|_| format!("{SWITCH}: started twice"))?;
    info!(target: "n42::cl::coded", me, fault = fault(), "N42_CODED_ON: blocks go as shards");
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
        chain: setup.chain,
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
        let view = VIEW.load(Ordering::Relaxed);
        let seat = |source: PeerId| {
            let of = peers.iter().find(|(_, peer)| *peer == source);
            of.map(|(seat, _)| *seat)
        };
        let pass_on = |message: &Message, leader: u32| {
            metrics::counter!("n42_coded_shards_passed_on_total").increment(1);
            for (_, peer) in peers.iter().filter(|(seat, _)| *seat != leader) {
                send(*peer, Arc::clone(message));
            }
        };
        if let Some((source, message)) = message
            && let Some(from) = seat(source)
        {
            if message.starts_with(&ASK_TAG) {
                if message.len() == ASK && fault() != "withhold" {
                    let mut answers = answer_as_leader(from, &message);
                    answers.extend(shards.answer(from, &message));
                    info!(target: "n42::cl::coded", from, shards = answers.len(), "N42_CODED_ANSWER");
                    answers.into_iter().for_each(|answer| send(source, answer));
                }
                continue;
            }
            let taken = match shards.take(from, &message, view, Instant::now()) {
                Ok(taken) => taken,
                Err(why) => {
                    metrics::counter!("n42_coded_shards_refused_total", "why" => why).increment(1);
                    debug!(target: "n42::cl::coded", from, view, why, "shard refused");
                    continue;
                }
            };
            let of = u64::from_le_bytes(message[16..24].try_into().expect("8 bytes"));
            let leader = LeaderSelector::leader_for_view(of, &setup.validators);
            if taken.pass_on && fault() != "silent" {
                let mut message = message;
                if fault() == "garbage"
                    && let Some(last) = Arc::make_mut(&mut message).last_mut()
                {
                    *last ^= 1;
                }
                pass_on(&message, leader);
            }
            match shards.rebuild(&taken.root, taken.frame) {
                Ok(rebuilt) => {
                    if let Some(own) = rebuilt.own.filter(|_| fault().is_empty()) {
                        pass_on(&own, leader);
                    }
                    if let Some(data) = rebuilt.block {
                        let asks = shards.asks_made(&taken.root);
                        info!(target: "n42::cl::coded", view = of, bytes = data.len(), asks, "N42_CODED_WHOLE");
                        let _ = out.blocking_send(NetworkEvent::BlockAnnouncement { source, data });
                    }
                }
                Err(why) => {
                    metrics::counter!("n42_coded_roots_refused_total").increment(1);
                    warn!(target: "n42::cl::coded", view = of, leader, why, "N42_CODED_REFUSED");
                }
            }
        }
        for (seat, request) in shards.asks(view, Instant::now()) {
            if let Some((_, peer)) = peers.iter().find(|(of, _)| *of == seat) {
                metrics::counter!("n42_coded_asks_total").increment(1);
                info!(target: "n42::cl::coded", seat, "N42_CODED_ASK");
                send(*peer, Arc::new(request));
            }
        }
    }
}

#[cfg(test)]
mod tests;
