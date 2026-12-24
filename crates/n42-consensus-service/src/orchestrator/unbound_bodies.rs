//! Gov5 bodies that arrived before a proposal or certificate bound their hash.
//!
//! They are bounded by count, by bytes and by bytes per sending peer. When a
//! bound is passed, bodies go in this order until it holds again:
//!
//! 1. those nothing has bound, from the peer that holds the most, its oldest
//!    first;
//! 2. bound ones that wait to be taken up;
//! 3. those that have a [`Place`];
//! 4. bound ones of the current view.
//!
//! The body that just came stays. A bound body that goes is asked for again at
//! once, any other when something names its hash.
//!
//! On Profile 1 the seal in the header tells a leader's body, whoever sent it.
//! The checks of seals that fail are bounded per view; past that bound a body
//! is not looked at and has no place. On other chains a leader's bodies are
//! those of the peer that the network maps to it; without a mapping no body has
//! a place.

use super::{ConsensusService, decode_native_header};
use alloy_primitives::B256;
use metrics::counter;
use n42_chainspec::profile1::Profile1Header;
use n42_network::{MAX_GOV5_RANGE_BLOCK_SIZE, PeerId};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, VecDeque};
use tracing::debug;

/// Checks of seals that may fail per view of this node, for one peer's bodies
/// and in all.
const FAILED_CHECKS_PER_PEER: usize = 2;
const FAILED_CHECKS: usize = 8;

/// What a leader's body is kept for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// Made for the current view.
    Current,
    /// Made for an earlier view by the leader of the current one, which may
    /// propose it again.
    Earlier,
    /// Made for the view after the current one.
    Next,
}

impl Place {
    /// How many bodies have this place at a time.
    const fn room(self) -> usize {
        match self {
            Self::Current => 2,
            Self::Earlier | Self::Next => 1,
        }
    }

    const ALL_ROOM: usize = Self::Current.room() + Self::Earlier.room() + Self::Next.room();
}

/// The bounds of [`UnboundBodies`].
#[derive(Clone, Copy, Debug)]
pub(super) struct UnboundLimits {
    pub(super) count: usize,
    pub(super) bytes: usize,
    pub(super) bytes_per_peer: usize,
}

impl UnboundLimits {
    /// In largest blocks, 64 MiB decoded on every road: a peer has room for the
    /// bodies with a place and one more, all peers together for eight.
    pub(super) const DEFAULT: Self = Self {
        count: 512,
        bytes: 8 * MAX_GOV5_RANGE_BLOCK_SIZE,
        bytes_per_peer: (Place::ALL_ROOM + 1) * MAX_GOV5_RANGE_BLOCK_SIZE,
    };
}

pub(super) struct UnboundBody {
    pub(super) source: PeerId,
    pub(super) rlp: Vec<u8>,
    /// The view and the number in the header, if they can be read.
    at: Option<(u64, u64)>,
    /// Order of arrival.
    arrival: u64,
    /// Profile 1: whether the leader of its view sealed it, once checked.
    sealed: Option<bool>,
}

/// The checks of seals that failed in one view of this node.
#[derive(Default)]
struct FailedChecks {
    view: u64,
    by_peer: HashMap<PeerId, usize>,
}

impl FailedChecks {
    fn may_check(&mut self, view: u64, peer: &PeerId) -> bool {
        if self.view != view {
            self.view = view;
            self.by_peer.clear();
        }
        self.by_peer.get(peer).copied().unwrap_or_default() < FAILED_CHECKS_PER_PEER
            && self.by_peer.values().sum::<usize>() < FAILED_CHECKS
    }
}

pub(super) struct UnboundBodies {
    bodies: BTreeMap<B256, UnboundBody>,
    arrivals: u64,
    failed_checks: FailedChecks,
    pub(super) limits: UnboundLimits,
    #[cfg(test)]
    pub(super) seal_checks: usize,
}

impl Default for UnboundBodies {
    fn default() -> Self {
        Self {
            bodies: BTreeMap::new(),
            arrivals: 0,
            failed_checks: FailedChecks::default(),
            limits: UnboundLimits::DEFAULT,
            #[cfg(test)]
            seal_checks: 0,
        }
    }
}

impl UnboundBodies {
    pub(super) fn contains_key(&self, hash: &B256) -> bool {
        self.bodies.contains_key(hash)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&B256, &UnboundBody)> {
        self.bodies.iter()
    }

    pub(super) fn remove(&mut self, hash: &B256) -> Option<UnboundBody> {
        self.bodies.remove(hash)
    }

    /// Keeps the first body of `hash`; its bytes are the block's, so another
    /// copy adds nothing. Returns whether it is this one.
    fn insert(&mut self, hash: B256, source: PeerId, rlp: Vec<u8>) -> bool {
        if self.bodies.contains_key(&hash) {
            return false;
        }
        let at = header_rlp(&rlp)
            .and_then(decode_native_header)
            .and_then(|header| {
                let view = n42_network::gov5_header_view(&header).ok()?;
                Some((view, header.number))
            });
        let arrival = self.arrivals;
        self.arrivals += 1;
        self.bodies.insert(
            hash,
            UnboundBody {
                source,
                rlp,
                at,
                arrival,
                sealed: None,
            },
        );
        true
    }

    /// The hashes held, in order of arrival.
    fn by_arrival(&self) -> Vec<B256> {
        let mut hashes: Vec<_> = self
            .bodies
            .iter()
            .map(|(hash, body)| (body.arrival, *hash))
            .collect();
        hashes.sort_unstable();
        hashes.into_iter().map(|(_, hash)| hash).collect()
    }
}

/// What one peer holds.
#[derive(Default)]
struct Share {
    bytes: usize,
    count: usize,
    /// Its unbound bodies not looked at yet, by arrival.
    unbound: VecDeque<(u64, B256)>,
}

/// What is held, counted once for one arrival.
#[derive(Default)]
struct Shares {
    bytes: usize,
    count: usize,
    peers: HashMap<PeerId, Share>,
}

impl Shares {
    fn add(&mut self, body: &UnboundBody) {
        self.bytes += body.rlp.len();
        self.count += 1;
        let share = self.peers.entry(body.source).or_default();
        share.bytes += body.rlp.len();
        share.count += 1;
    }

    fn subtract(&mut self, body: &UnboundBody) {
        self.bytes -= body.rlp.len();
        self.count -= 1;
        if let Some(share) = self.peers.get_mut(&body.source) {
            share.bytes -= body.rlp.len();
            share.count -= 1;
        }
    }

    fn is_over(&self, limits: &UnboundLimits, peer: &PeerId) -> bool {
        self.is_peer_over(limits, peer) || self.bytes > limits.bytes || self.count > limits.count
    }

    fn is_peer_over(&self, limits: &UnboundLimits, peer: &PeerId) -> bool {
        self.peers
            .get(peer)
            .is_some_and(|share| share.bytes > limits.bytes_per_peer)
    }

    /// The next unbound body: `only`'s, or that of the peer that holds the most.
    fn next_unbound(&mut self, only: Option<PeerId>, by_bytes: bool) -> Option<B256> {
        let share = match only {
            Some(peer) => self.peers.get_mut(&peer)?,
            None => self
                .peers
                .values_mut()
                .filter(|share| !share.unbound.is_empty())
                .max_by_key(|share| {
                    let held = if by_bytes { share.bytes } else { share.count };
                    (held, Reverse(share.unbound.front().copied()))
                })?,
        };
        share.unbound.pop_front().map(|(_, hash)| hash)
    }
}

/// The encoded header at the front of a Gov5 block.
fn header_rlp(block: &[u8]) -> Option<&[u8]> {
    let mut rest = block;
    alloy_rlp::Header::decode(&mut rest).ok()?;
    let header = rest;
    let length = alloy_rlp::Header::decode(&mut rest).ok()?.payload_length;
    header.get(..header.len() - rest.len() + length)
}

impl ConsensusService {
    /// Keeps a body that waits for its binding, or that has one and is taken up
    /// at the end of the loop's turn once the caller notes it as released.
    pub(super) fn hold_unbound_body(&mut self, hash: B256, source: PeerId, rlp: Vec<u8>) {
        if self.h2_v4_unbound_blocks.insert(hash, source, rlp) {
            self.make_room_for(hash, source);
        }
    }

    fn make_room_for(&mut self, new: B256, source: PeerId) {
        let limits = self.h2_v4_unbound_blocks.limits;
        let mut shares = Shares::default();
        for body in self.h2_v4_unbound_blocks.bodies.values() {
            shares.add(body);
        }
        if !shares.is_over(&limits, &source) {
            return;
        }
        let current = self.engine.current_view();
        // Bound bodies, those of the current view apart, and the ones with a place.
        let (mut bound, mut bound_now, mut placed) = (Vec::new(), Vec::new(), Vec::new());
        for hash in self.h2_v4_unbound_blocks.by_arrival() {
            let Some(body) = self.h2_v4_unbound_blocks.bodies.get(&hash) else {
                continue;
            };
            if hash == new {
                continue;
            }
            match self.h2_v4_block_views.get(&hash) {
                Some(view) if *view == current => bound_now.push((body.source, hash)),
                Some(_) => bound.push((body.source, hash)),
                None => {
                    if let Some(share) = shares.peers.get_mut(&body.source) {
                        share.unbound.push_back((body.arrival, hash));
                    }
                    if self.is_known_leaders(body)
                        && let Some(place) = self.place_of(body, current)
                    {
                        take_place(&mut placed, place, body.source, hash);
                    }
                }
            }
        }
        let mut ask_again = Vec::new();
        while shares.is_over(&limits, &source) {
            let only = shares.is_peer_over(&limits, &source).then_some(source);
            let by_bytes = shares.bytes > limits.bytes;
            let mut out = None;
            while let Some(hash) = shares.next_unbound(only, by_bytes) {
                if !self.has_place(&hash, current, &mut placed) {
                    out = Some(hash);
                    break;
                }
            }
            let out = out
                .or_else(|| take_first(&mut bound, only))
                .or_else(|| {
                    // The current view's go last.
                    placed.sort_by_key(|(place, ..)| *place == Place::Current);
                    let at = placed
                        .iter()
                        .position(|(_, peer, _)| only.is_none_or(|only| only == *peer))?;
                    Some(placed.remove(at).2)
                })
                .or_else(|| take_first(&mut bound_now, only));
            let Some(hash) = out else {
                break;
            };
            let Some(body) = self.h2_v4_unbound_blocks.remove(&hash) else {
                break;
            };
            shares.subtract(&body);
            counter!("n42_h2_v4_unbound_bodies_dropped_total").increment(1);
            debug!(target: "n42::interop::h2v4", source = %body.source, %hash, bytes = body.rlp.len(), "unbound Gov5 body dropped");
            self.forget_fulfilled_fetch(hash);
            if self.h2_v4_block_views.contains_key(&hash) {
                ask_again.push((body.source, hash));
            }
        }
        // What binds them has come already: nothing else would ask.
        for (source, hash) in ask_again {
            self.request_h2_v4_gov5_block(source, hash);
        }
    }

    /// Whether the body has a place, or gets one now. Its seal is checked only
    /// if there is room and the checks are not used up.
    fn has_place(
        &mut self,
        hash: &B256,
        current: u64,
        placed: &mut Vec<(Place, PeerId, B256)>,
    ) -> bool {
        if placed.iter().any(|(_, _, placed)| placed == hash) {
            return true;
        }
        let Some(body) = self.h2_v4_unbound_blocks.bodies.get(hash) else {
            return false;
        };
        let source = body.source;
        let Some(place) = self.place_of(body, current) else {
            return false;
        };
        has_room(placed, place)
            && self.passes_seal_check(hash, current)
            && take_place(placed, place, source, *hash)
    }

    /// The place a body could have if the leader of its view made it.
    fn place_of(&self, body: &UnboundBody, current: u64) -> Option<Place> {
        let (view, number) = body.at?;
        if view == current {
            Some(Place::Current)
        } else if view.checked_sub(1) == Some(current) {
            Some(Place::Next)
        } else if view < current
            && number > self.head_block_number
            && self.header_leader(view) == self.header_leader(current)
        {
            Some(Place::Earlier)
        } else {
            None
        }
    }

    fn header_leader(&self, view: u64) -> u32 {
        match self.profile1.as_ref() {
            Some(gate) => gate.leader_of(view),
            None => self.engine.leader_index_of_view(view),
        }
    }

    /// Whether the leader of the body's view is known to have made it.
    fn is_known_leaders(&self, body: &UnboundBody) -> bool {
        if self.profile1.is_some() {
            return body.sealed == Some(true);
        }
        body.at.is_some_and(|(view, _)| {
            self.network.validator_peer(self.header_leader(view)) == Some(body.source)
        })
    }

    /// Checks the seal of a body not checked before. Where the checks are used
    /// up the answer is no, and is not kept.
    fn passes_seal_check(&mut self, hash: &B256, current: u64) -> bool {
        let Some(gate) = self.profile1.as_ref() else {
            return false;
        };
        let held = &mut self.h2_v4_unbound_blocks;
        let Some(body) = held.bodies.get_mut(hash) else {
            return false;
        };
        if body.sealed.is_some() {
            return false;
        }
        let header = header_rlp(&body.rlp).and_then(|raw| Profile1Header::decode(raw).ok());
        let Some((header, key)) = header
            .as_ref()
            .and_then(|header| Some((header, gate.key_of_named_leader(header)?)))
        else {
            body.sealed = Some(false);
            return false;
        };
        if !held.failed_checks.may_check(current, &body.source) {
            return false;
        }
        #[cfg(test)]
        {
            held.seal_checks += 1;
        }
        let sealed = header.verify_seal(key).is_ok();
        body.sealed = Some(sealed);
        if !sealed {
            *held.failed_checks.by_peer.entry(body.source).or_default() += 1;
        }
        sealed
    }
}

fn has_room(placed: &[(Place, PeerId, B256)], place: Place) -> bool {
    placed.iter().filter(|(taken, ..)| *taken == place).count() < place.room()
}

fn take_place(
    placed: &mut Vec<(Place, PeerId, B256)>,
    place: Place,
    source: PeerId,
    hash: B256,
) -> bool {
    let room = has_room(placed, place);
    if room {
        placed.push((place, source, hash));
    }
    room
}

/// Takes the first body out, of `only` if given.
fn take_first(bodies: &mut Vec<(PeerId, B256)>, only: Option<PeerId>) -> Option<B256> {
    let at = bodies
        .iter()
        .position(|(peer, _)| only.is_none_or(|only| only == *peer))?;
    Some(bodies.remove(at).1)
}

#[cfg(test)]
impl UnboundBodies {
    pub(super) fn is_empty(&self) -> bool {
        self.bodies.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.bodies.len()
    }

    pub(super) fn bytes(&self) -> usize {
        self.bodies.values().map(|body| body.rlp.len()).sum()
    }

    pub(super) fn bytes_of(&self, peer: PeerId) -> usize {
        self.bodies
            .values()
            .filter(|body| body.source == peer)
            .map(|body| body.rlp.len())
            .sum()
    }
}
