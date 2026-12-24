//! Profile 1: how many blocks nobody has named this node executes.
//!
//! A block may arrive before its proposal, and executing it at once saves
//! time. Its header proves that the leader of its view sealed it, not that it
//! is the only one. So one unnamed block per near view is executed, the first
//! one; a second waits until a proposal or certificate names it.
//!
//! - *Near*: a header view from the engine's current view to the end of the
//!   tenure after the current one ([`n42_consensus::ConsensusEngine::near_view_end`]).
//! - *Named*: the hash stands in the first proposal of its view whose
//!   signature was checked, in a verified certificate, or as the parent of a
//!   block that a certificate names, and so on down. A proposal does not name
//!   its block's parent; the certificate it carries does.
//!   A named block is executed whatever its header's view.
//!
//! A named block whose parent is neither here nor named is held until the
//! parent is named or has run (`held_children`), and goes when its view has
//! passed. A named block whose parent runs or waits is held for the end of
//! that run (`after_parent`), and goes when a block below it is dropped. Both
//! are bounded.
//!
//! Everything here is in memory; after a restart a view may be used again.

use super::{BlockDataBroadcast, ConsensusService};
use alloy_primitives::B256;
use metrics::counter;
use n42_network::PeerId;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Waiting bodies kept per view.
const MAX_WAITING_PER_VIEW: usize = 2;
/// Waiting bodies kept in all.
const MAX_WAITING: usize = 16;
/// Views with two sealed headers of which both are kept.
const MAX_SEALED_PAIRS: usize = 64;
/// Views whose first sealed header is kept to compare a later one with.
const MAX_FIRST_SEALED: usize = 256;
/// Bodies kept until the run of the block below them ends.
const MAX_AFTER_PARENT: usize = 32;
/// Proposed blocks held until their parent is named or has run.
const MAX_HELD_CHILDREN: usize = 32;
/// Hashes remembered as named; as many as the view bindings.
const MAX_NAMED: usize = 2048;

/// Block data that passed the header gate, before anything is cached for it.
pub(super) struct ReceivedBlock {
    pub(super) hash: B256,
    /// The view in the block's header.
    pub(super) view: u64,
    pub(super) broadcast: BlockDataBroadcast,
    pub(super) data: Vec<u8>,
    /// Pushed by a peer, not built here from an authenticated Gov5 block.
    pub(super) pushed: bool,
}

/// One sealed header and when it was first seen.
#[derive(Clone)]
pub(super) struct SealedHeader {
    pub(super) hash: B256,
    pub(super) header: Arc<[u8]>,
    pub(super) first_seen: SystemTime,
}

/// The first two different headers of one view, each sealed by its leader.
/// Kept as evidence only: sealing twice is not signing two proposals, and an
/// honest leader that builds anew does it.
pub(super) struct SealedPair {
    pub(super) view: u64,
    pub(super) headers: [SealedHeader; 2],
}

/// What named a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NamedBy {
    /// The first signed proposal of its view: its leader's word alone.
    Proposal,
    /// A verified certificate.
    Certificate,
    /// A child that a certificate or a certified child names.
    Descendant,
}

/// The body of a proposed block whose parent nothing has named.
pub(super) enum HeldBody {
    Native(ReceivedBlock),
    Gov5(PeerId, Vec<u8>),
}

struct HeldChild {
    parent: B256,
    /// The view the block was proposed in.
    view: u64,
    body: HeldBody,
}

/// Hashes in order of arrival, the oldest out first.
#[derive(Default)]
struct Names {
    known: HashSet<B256>,
    order: VecDeque<B256>,
}

impl Names {
    fn insert(&mut self, hash: B256) {
        if !self.known.insert(hash) {
            return;
        }
        self.order.push_back(hash);
        if self.order.len() > MAX_NAMED
            && let Some(oldest) = self.order.pop_front()
        {
            self.known.remove(&oldest);
        }
    }
}

/// The end of one block's run, sent when its [`RunGuard`] is dropped.
pub(super) struct RunEnded {
    pub(super) hash: B256,
    /// The bytes were not the block of `hash`: nothing was executed.
    pub(super) not_the_block: bool,
}

/// Reports the end of a block's run, whichever way it ends.
pub(super) struct RunGuard {
    tx: mpsc::UnboundedSender<RunEnded>,
    hash: B256,
    not_the_block: bool,
}

impl RunGuard {
    pub(super) fn not_the_block(&mut self) {
        self.not_the_block = true;
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(RunEnded {
            hash: self.hash,
            not_the_block: self.not_the_block,
        });
    }
}

/// What to do with an unnamed block.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// It has its view's place and runs when nothing unnamed does.
    Queue,
    /// Its view's place is taken.
    Wait,
    /// Its view is not near.
    NotNear,
}

pub(super) struct UnnamedBlocks {
    /// The unnamed block each near view was used for.
    places: BTreeMap<u64, B256>,
    /// The one unnamed block that executes or stands at the import lock.
    running: Option<B256>,
    /// Blocks that have their view's place and wait for `running` to end.
    queued: BTreeMap<u64, ReceivedBlock>,
    /// Further blocks of views whose place is taken, in order of arrival.
    waiting: BTreeMap<u64, Vec<ReceivedBlock>>,
    /// Runs that began and whose end was not handled yet.
    runs: Vec<B256>,
    /// Named blocks that start when the run of the given parent ends.
    after_parent: Vec<(B256, ReceivedBlock)>,
    /// Proposed blocks whose parent is neither executed here nor named.
    held_children: BTreeMap<B256, HeldChild>,
    /// Gov5 bodies that came and were dropped unexecuted: the note that their
    /// fetch is done no longer holds.
    dropped: Vec<B256>,
    /// The first Gov5 body that came while native bytes under its hash wait or
    /// are looked at. It goes when they do, or with the end of their run.
    /// With `true` when it was decoded, and so is the block's own.
    kept_bodies: BTreeMap<B256, (PeerId, Vec<u8>, bool)>,
    /// Gov5 bodies went back to those that wait for their binding.
    released: bool,
    proposed: Names,
    certified: Names,
    /// Kept apart, so that a long chain pushes no other name out.
    ancestors: Names,
    /// Blocks started while unnamed and not named since: their cached bodies
    /// make room for a named block's, never the other way round.
    started_unnamed: BTreeMap<B256, u64>,
    /// The first sealed header seen of each view, and whether a second one
    /// was already reported.
    first_sealed: BTreeMap<u64, (SealedHeader, bool)>,
    sealed_pairs: VecDeque<SealedPair>,
    ended_tx: mpsc::UnboundedSender<RunEnded>,
    pub(super) ended_rx: mpsc::UnboundedReceiver<RunEnded>,
}

impl Default for UnnamedBlocks {
    fn default() -> Self {
        let (ended_tx, ended_rx) = mpsc::unbounded_channel();
        Self {
            places: BTreeMap::new(),
            running: None,
            queued: BTreeMap::new(),
            waiting: BTreeMap::new(),
            runs: Vec::new(),
            after_parent: Vec::new(),
            held_children: BTreeMap::new(),
            dropped: Vec::new(),
            kept_bodies: BTreeMap::new(),
            released: false,
            proposed: Names::default(),
            certified: Names::default(),
            ancestors: Names::default(),
            started_unnamed: BTreeMap::new(),
            first_sealed: BTreeMap::new(),
            sealed_pairs: VecDeque::new(),
            ended_tx,
            ended_rx,
        }
    }
}

impl UnnamedBlocks {
    fn note_named(&mut self, hash: B256, by: NamedBy) {
        self.started_unnamed.remove(&hash);
        if self.running == Some(hash) {
            self.running = None;
        }
        match by {
            NamedBy::Proposal => &mut self.proposed,
            NamedBy::Certificate => &mut self.certified,
            NamedBy::Descendant => &mut self.ancestors,
        }
        .insert(hash);
    }

    pub(super) fn note_certified(&mut self, hash: B256) {
        self.note_named(hash, NamedBy::Certificate);
    }

    pub(super) fn is_named(&self, hash: &B256) -> bool {
        self.proposed.known.contains(hash) || self.names_its_parent(hash)
    }

    /// Whether a certificate stands behind `hash`, so that a quorum executed
    /// its ancestors.
    pub(super) fn names_its_parent(&self, hash: &B256) -> bool {
        self.certified.known.contains(hash) || self.ancestors.known.contains(hash)
    }

    /// Keeps a proposed block until its parent is named or has run.
    pub(super) fn hold_child(&mut self, hash: B256, parent: B256, view: u64, body: HeldBody) {
        counter!("n42_unnamed_blocks_total", "outcome" => "parent_unnamed").increment(1);
        self.held_children
            .insert(hash, HeldChild { parent, view, body });
        if self.held_children.len() > MAX_HELD_CHILDREN
            && let Some(lowest) = self
                .held_children
                .iter()
                .min_by_key(|(_, child)| child.view)
                .map(|(hash, _)| *hash)
        {
            self.held_children.remove(&lowest);
            self.drop_above(vec![lowest]);
            counter!("n42_unnamed_blocks_total", "outcome" => "dropped").increment(1);
        }
    }

    fn take_children(&mut self, parent: B256) -> Vec<(B256, HeldBody)> {
        let (ready, rest): (BTreeMap<_, _>, _) = std::mem::take(&mut self.held_children)
            .into_iter()
            .partition(|(_, child)| child.parent == parent);
        self.held_children = rest;
        ready
            .into_iter()
            .map(|(hash, child)| (hash, child.body))
            .collect()
    }

    pub(super) fn started_unnamed(&self, hash: &B256) -> bool {
        self.started_unnamed.contains_key(hash)
    }

    pub(super) fn run_guard(&mut self, hash: B256) -> RunGuard {
        self.runs.push(hash);
        RunGuard {
            tx: self.ended_tx.clone(),
            hash,
            not_the_block: false,
        }
    }

    /// Whether the body of `hash` is held here, not started yet.
    pub(super) fn holds(&self, hash: &B256) -> bool {
        self.queued
            .values()
            .chain(self.waiting.values().flatten())
            .chain(self.after_parent.iter().map(|(_, block)| block))
            .any(|block| block.hash == *hash)
            || self.held_children.contains_key(hash)
    }

    /// Takes the body of `hash` out of the unnamed ones held here.
    fn take_unnamed(&mut self, hash: &B256) -> Option<ReceivedBlock> {
        if let Some(view) = self
            .queued
            .iter()
            .find_map(|(view, block)| (block.hash == *hash).then_some(*view))
        {
            return self.queued.remove(&view);
        }
        let (view, index) = self.waiting.iter().find_map(|(view, blocks)| {
            Some((*view, blocks.iter().position(|block| block.hash == *hash)?))
        })?;
        let blocks = self.waiting.get_mut(&view)?;
        let block = blocks.remove(index);
        if blocks.is_empty() {
            self.waiting.remove(&view);
        }
        Some(block)
    }

    /// Forgets what belongs to views below `current`.
    ///
    /// A block held for a parent that runs, as one of `runs` or of `imports`,
    /// or that waits for a run stays: that run ends, however long it takes.
    fn forget_below(&mut self, current: u64, imports: &HashSet<B256>) {
        self.places = self.places.split_off(&current);
        self.queued = self.queued.split_off(&current);
        self.waiting = self.waiting.split_off(&current);
        self.started_unnamed.retain(|_, view| *view >= current);
        // One that is certified later is fetched by hash. What stood on a
        // dropped block goes with it: no run would ever start it.
        let mut gone = Vec::new();
        let (runs, after) = (&self.runs, &self.after_parent);
        self.held_children.retain(|hash, child| {
            let stays = child.view >= current
                || runs.contains(&child.parent)
                || imports.contains(&child.parent)
                || after.iter().any(|(_, block)| block.hash == child.parent);
            if !stays {
                gone.push(*hash);
            }
            stays
        });
        self.drop_above(gone);
    }

    /// Notes the blocks in `gone` as dropped, with all that wait above them.
    fn drop_above(&mut self, mut gone: Vec<B256>) {
        while let Some(parent) = gone.pop() {
            self.dropped.push(parent);
            self.after_parent.retain(|(below, block)| {
                let stays = *below != parent;
                if !stays {
                    gone.push(block.hash);
                }
                stays
            });
        }
    }

    /// Keeps a named body until the run of `parent` ends, the oldest out first.
    fn run_after(&mut self, parent: B256, block: ReceivedBlock) {
        self.after_parent.push((parent, block));
        if self.after_parent.len() > MAX_AFTER_PARENT {
            let (_, oldest) = self.after_parent.remove(0);
            self.drop_above(vec![oldest.hash]);
            counter!("n42_unnamed_blocks_total", "outcome" => "dropped").increment(1);
        }
    }

    /// Keeps the first Gov5 body of `hash` for the end of the run under that
    /// hash. Bodies whose native bytes are gone make room. When other bytes come
    /// under the hash, one not `decoded` yet is, and gives way if it is not the
    /// block's own.
    pub(super) fn keep_body(&mut self, hash: B256, source: PeerId, rlp: Vec<u8>, decoded: bool) {
        let mut kept = std::mem::take(&mut self.kept_bodies);
        kept.retain(|hash, _| self.runs.contains(hash) || self.holds(hash));
        match kept.entry(hash) {
            Entry::Vacant(place) => {
                place.insert((source, rlp, decoded));
            }
            Entry::Occupied(mut held) if !held.get().2 && (decoded || held.get().1 != rlp) => {
                if !decoded && n42_network::decode_block_rlp_for(&held.get().1, true).is_ok() {
                    held.get_mut().2 = true;
                } else {
                    held.insert((source, rlp, decoded));
                }
            }
            Entry::Occupied(_) => {}
        }
        self.kept_bodies = kept;
    }

    /// The Gov5 bodies dropped since the last call.
    pub(super) fn take_dropped(&mut self) -> Vec<B256> {
        std::mem::take(&mut self.dropped)
    }

    /// Notes that a Gov5 body among those that wait for their binding can go on.
    pub(super) const fn note_released(&mut self) {
        self.released = true;
    }

    pub(super) const fn take_released(&mut self) -> bool {
        std::mem::replace(&mut self.released, false)
    }

    fn judge(&mut self, hash: B256, view: u64, current: u64, end: u64) -> Verdict {
        if view < current || view > end {
            return Verdict::NotNear;
        }
        if *self.places.entry(view).or_insert(hash) != hash {
            Verdict::Wait
        } else {
            Verdict::Queue
        }
    }

    /// Keeps a body until its block is named, the farthest view out first.
    /// A body that finds no room leaves no trace; the block is fetched by
    /// hash once it is named.
    fn wait(&mut self, block: ReceivedBlock) {
        let view = block.view;
        if self
            .waiting
            .get(&view)
            .is_some_and(|blocks| blocks.len() >= MAX_WAITING_PER_VIEW)
        {
            counter!("n42_unnamed_blocks_total", "outcome" => "dropped").increment(1);
            return;
        }
        self.waiting.entry(view).or_default().push(block);
        counter!("n42_unnamed_blocks_total", "outcome" => "waits").increment(1);
        if self.waiting.values().map(Vec::len).sum::<usize>() > MAX_WAITING
            && let Some(mut farthest) = self.waiting.last_entry()
        {
            farthest.get_mut().pop();
            if farthest.get().is_empty() {
                farthest.remove();
            }
            counter!("n42_unnamed_blocks_total", "outcome" => "dropped").increment(1);
        }
    }

    /// Notes a header whose seal by the leader of `view` was checked.
    fn note_sealed(&mut self, view: u64, sealed: SealedHeader) {
        let Some((first, reported)) = self.first_sealed.get_mut(&view) else {
            self.first_sealed.insert(view, (sealed, false));
            if self.first_sealed.len() > MAX_FIRST_SEALED {
                self.first_sealed.pop_first();
            }
            return;
        };
        if first.hash == sealed.hash || std::mem::replace(reported, true) {
            return;
        }
        let pair = SealedPair {
            view,
            headers: [first.clone(), sealed],
        };
        let [first, second] = &pair.headers;
        warn!(
            target: "n42::cl::exec_bridge",
            view = pair.view,
            first = %first.hash,
            second = %second.hash,
            first_seen = ?first.first_seen,
            second_seen = ?second.first_seen,
            first_header = %alloy_primitives::hex::encode(&first.header),
            second_header = %alloy_primitives::hex::encode(&second.header),
            "two different sealed headers of one view; both kept"
        );
        counter!("n42_sealed_header_pairs_total").increment(1);
        self.sealed_pairs.push_back(pair);
        if self.sealed_pairs.len() > MAX_SEALED_PAIRS {
            self.sealed_pairs.pop_front();
        }
    }
}

impl ConsensusService {
    /// Takes block data whose header passed the gate: starts it, or keeps it
    /// until it is named.
    pub(super) fn take_received_block(&mut self, block: ReceivedBlock) {
        if self.profile1.is_none() {
            self.start_received_block(block);
            return;
        }
        let ReceivedBlock { hash, view, .. } = block;
        self.note_sealed_header(hash, view);
        // A block that was not pushed comes from the Gov5 path, which hands on
        // only named ones and holds the others.
        if !block.pushed || self.unnamed.is_named(&hash) {
            self.start_named_block(block);
            return;
        }
        let current = self.engine.current_view();
        let end = self.engine.near_view_end();
        self.unnamed.forget_below(current, &self.bg_import_hashes);
        match self.unnamed.judge(hash, view, current, end) {
            Verdict::Queue => {
                self.unnamed.queued.insert(view, block);
                self.start_next_unnamed();
                if self.unnamed.queued.contains_key(&view) {
                    counter!("n42_unnamed_blocks_total", "outcome" => "queued").increment(1);
                }
            }
            Verdict::Wait => {
                info!(target: "n42::cl::exec_bridge", %hash, view, "another block of this view came first; held until it is named");
                self.unnamed.wait(block);
            }
            Verdict::NotNear => {
                counter!("n42_unnamed_blocks_total", "outcome" => "not_near").increment(1);
                debug!(target: "n42::cl::exec_bridge", %hash, view, current, end, "unnamed block of a view that is not near; taken once it is named");
            }
        }
    }

    fn note_sealed_header(&mut self, hash: B256, view: u64) {
        if let Some(header) = n42_consensus::gov5_native_header_rlp(&hash) {
            self.unnamed.note_sealed(
                view,
                SealedHeader {
                    hash,
                    header,
                    first_seen: SystemTime::now(),
                },
            );
        }
    }

    /// The parent hash in the native header of `hash`.
    fn native_parent(&self, hash: &B256) -> Option<(B256, u64)> {
        let header = self.profile1.as_ref()?.header(hash)?;
        Some((header.header.parent_hash, header.header.number))
    }

    /// Whether `parent`, the parent of `child`, is named, which a certified
    /// child does by itself.
    pub(super) fn parent_is_named(&mut self, child: B256, parent: B256) -> bool {
        if self.unnamed.names_its_parent(&child) {
            self.unnamed.note_named(parent, NamedBy::Descendant);
        }
        self.unnamed.is_named(&parent)
    }

    /// Starts a named block. Ancestors held here that are named too run first,
    /// each child when its parent's run has ended. A block whose parent is
    /// neither here nor named waits for that.
    fn start_named_block(&mut self, block: ReceivedBlock) {
        let mut chain = vec![block];
        let mut below = None;
        while let Some(child) = chain.last().map(|child| child.hash)
            && let Some((parent, _)) = self.native_parent(&child)
        {
            if self.still_to_run(&parent) {
                // Started beside its parent or ahead of it, it could reach the
                // execution layer first, or stand on bytes that prove not to
                // be the parent.
                below = Some(parent);
                break;
            }
            if self.parent_is_named(child, parent) {
                match self.unnamed.take_unnamed(&parent) {
                    Some(block) => chain.push(block),
                    None if let Some(held) = self.unnamed.held_children.remove(&parent) => {
                        match held.body {
                            HeldBody::Native(block) => chain.push(block),
                            HeldBody::Gov5(source, rlp) => {
                                self.hold_unbound_body(parent, source, rlp);
                                self.unnamed.note_released();
                                self.fetch_with_parent(chain, parent);
                                self.start_next_unnamed();
                                return;
                            }
                        }
                    }
                    None if self.parent_is_missing(&child) => {
                        // The Gov5 path fetches the parent first and runs
                        // what it fetched in order.
                        self.fetch_with_parent(chain, parent);
                        self.start_next_unnamed();
                        return;
                    }
                    None => break,
                }
            } else if self.unnamed.holds(&parent) || self.parent_is_missing(&child) {
                self.hold_chain(chain, parent);
                self.start_next_unnamed();
                return;
            } else {
                break;
            }
        }
        while let Some(block) = chain.pop() {
            let hash = block.hash;
            match below {
                None => self.start_received_block(block),
                Some(parent) => self.unnamed.run_after(parent, block),
            }
            below = Some(hash);
        }
        self.start_next_unnamed();
    }

    /// Holds the lowest block of `chain` until its `parent` is named or has run,
    /// and each other one until the run of the block below it ends.
    fn hold_chain(&mut self, mut chain: Vec<ReceivedBlock>, parent: B256) {
        let mut below = None;
        while let Some(block) = chain.pop() {
            let hash = block.hash;
            match below {
                None => {
                    let bound = self.h2_v4_block_views.get(&hash).copied();
                    let view = bound.unwrap_or(block.view);
                    self.unnamed
                        .hold_child(hash, parent, view, HeldBody::Native(block));
                }
                Some(below) => self.unnamed.run_after(below, block),
            }
            below = Some(hash);
        }
    }

    /// Something named `hash`: a body held here starts now, and so do the
    /// proposed blocks that waited for it as their parent. Without a held body
    /// nothing happens but the marking.
    pub(super) fn name_block(&mut self, hash: B256, by: NamedBy) {
        if self.profile1.is_none() {
            return;
        }
        self.unnamed.note_named(hash, by);
        if let Some(block) = self.unnamed.take_unnamed(&hash) {
            info!(target: "n42::cl::exec_bridge", %hash, view = block.view, ?by, "held block is named; executing it");
            self.start_named_block(block);
        } else {
            if let Some((parent, _)) = self.native_parent(&hash)
                && self.parent_is_named(hash, parent)
                && self.unnamed.holds(&parent)
            {
                self.name_block(parent, NamedBy::Descendant);
            }
            self.start_next_unnamed();
        }
        if by != NamedBy::Proposal {
            // A certificate for the block itself names its parent.
            if let Some(held) = self.unnamed.held_children.remove(&hash) {
                self.go_on(hash, held.body);
            }
            self.release_children(hash);
        }
    }

    /// Goes on with the proposed blocks that waited for `parent`.
    fn release_children(&mut self, parent: B256) {
        for (hash, body) in self.unnamed.take_children(parent) {
            self.go_on(hash, body);
        }
    }

    fn go_on(&mut self, hash: B256, body: HeldBody) {
        match body {
            HeldBody::Native(block) => self.start_named_block(block),
            // Taken up again with the bodies whose message has come.
            HeldBody::Gov5(source, rlp) => {
                self.hold_unbound_body(hash, source, rlp);
                self.unnamed.note_released();
            }
        }
    }

    /// Fetches the missing `parent` of the lowest block of `chain`, then the
    /// chain's blocks: they run in order once all are here. With nobody to ask
    /// the bodies stay for the parent, but only until the view of the lowest
    /// one has passed, which the certificate of that view brings about.
    fn fetch_with_parent(&mut self, chain: Vec<ReceivedBlock>, parent: B256) {
        let Some(source) = self.any_connected_peer() else {
            self.hold_chain(chain, parent);
            return;
        };
        if let Some(child) = chain.last() {
            self.remember_named_parent(child.view, parent);
        }
        self.request_h2_v4_gov5_block(source, parent);
        for block in chain.iter().rev() {
            // A Gov5 copy may have come and gone beside the native one.
            self.forget_fulfilled_fetch(block.hash);
            self.request_h2_v4_gov5_block(source, block.hash);
        }
    }

    pub(super) fn any_connected_peer(&self) -> Option<PeerId> {
        self.connected_peers.iter().next().copied()
    }

    /// Whether a run of `hash` has begun and not ended. A commit takes the body
    /// of such a block out of the pending ones.
    fn is_importing(&self, hash: &B256) -> bool {
        self.bg_import_hashes.contains(hash)
            || self
                .eager_imports_in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(hash)
    }

    /// Whether `hash` runs, or waits only for the run of its own parent.
    fn still_to_run(&self, hash: &B256) -> bool {
        self.unnamed.runs.contains(hash)
            || self.bg_import_hashes.contains(hash)
            || self
                .unnamed
                .after_parent
                .iter()
                .any(|(_, block)| block.hash == *hash)
    }

    /// Whether the parent of `hash` runs, waits here, or is not here at all.
    /// Started now, the block would reach the execution layer without it.
    fn waits_for_its_parent(&self, hash: &B256) -> bool {
        let Some((parent, _)) = self.native_parent(hash) else {
            return false;
        };
        self.still_to_run(&parent) || self.unnamed.holds(&parent) || self.parent_is_missing(hash)
    }

    /// Whether neither the execution layer nor this node holds the parent of
    /// `hash`, so that it must be fetched first.
    fn parent_is_missing(&self, hash: &B256) -> bool {
        let Some((parent, number)) = self.native_parent(hash) else {
            return false;
        };
        self.h2_v4_identity.is_some()
            && number > self.head_block_number.saturating_add(1)
            && parent != self.head_block_hash
            && !self.pending_block_data.contains_key(&parent)
            && !self.unnamed.holds(&parent)
            && !self.is_importing(&parent)
            && !self.eager_import_block_guard.already_validated(parent)
            && !self.executed_above_head(parent, number.saturating_sub(1))
    }

    /// Binds the parent of a named block as the reverse walk does, with its
    /// view unknown and bounded by the child's.
    fn remember_named_parent(&mut self, child_view: u64, parent: B256) {
        if self.h2_v4_block_views.contains_key(&parent) {
            return;
        }
        self.remember_h2_v4_block_view(parent, 0);
        self.h2_v4_parent_view_limits.insert(
            parent,
            super::parent_view_limit(child_view, child_view, true),
        );
    }

    fn start_next_unnamed(&mut self) {
        self.unnamed
            .forget_below(self.engine.current_view(), &self.bg_import_hashes);
        // One at a time, and none before its own parent has run.
        while self.unnamed.running.is_none()
            && let Some(view) = self
                .unnamed
                .queued
                .iter()
                .find(|(_, block)| !self.waits_for_its_parent(&block.hash))
                .map(|(view, _)| *view)
            && let Some(block) = self.unnamed.queued.remove(&view)
        {
            self.unnamed.running = Some(block.hash);
            self.unnamed.started_unnamed.insert(block.hash, view);
            counter!("n42_unnamed_blocks_total", "outcome" => "runs").increment(1);
            self.start_received_block(block);
        }
    }

    /// The engine moved or checked signatures outside a peer's message: takes
    /// the blocks it named, fetching those not held from any peer.
    pub(super) fn take_blocks_named_by_the_engine(&mut self, source: Option<PeerId>) {
        let mut verified_bindings = self.engine.take_verified_block_bindings();
        verified_bindings.sort_unstable();
        verified_bindings.dedup();
        let source = source.or_else(|| self.any_connected_peer());
        // Certificates first: the justify of a proposal names the parent.
        let certified = verified_bindings
            .into_iter()
            .map(|binding| (binding, NamedBy::Certificate));
        let proposed = self
            .engine
            .take_proposed_block_bindings()
            .into_iter()
            .map(|binding| (binding, NamedBy::Proposal));
        for ((block_hash, view), by) in certified.chain(proposed).collect::<Vec<_>>() {
            if self.h2_v4_identity.is_some() {
                self.remember_h2_v4_block_view(block_hash, view);
            }
            self.name_block(block_hash, by);
            if self.h2_v4_unbound_blocks.contains_key(&block_hash) {
                // Its body came before anything named it.
                self.unnamed.note_released();
            }
            if self.h2_v4_identity.is_some()
                && !self.pending_block_data.contains_key(&block_hash)
                && !self.h2_v4_unbound_blocks.contains_key(&block_hash)
                && !self.unnamed.holds(&block_hash)
                && !self.unnamed.runs.contains(&block_hash)
                && let Some(source) = source
            {
                self.request_h2_v4_gov5_block(source, block_hash);
            }
        }
        if self.profile1.is_some() {
            self.start_next_unnamed();
        }
    }

    /// A block's run ended: the unnamed slot and the block's children go on.
    pub(super) fn handle_run_ended(&mut self, ended: RunEnded) {
        let RunEnded {
            hash,
            not_the_block,
        } = ended;
        if let Some(at) = self.unnamed.runs.iter().position(|run| *run == hash) {
            self.unnamed.runs.swap_remove(at);
        }
        if self.unnamed.running == Some(hash) {
            self.unnamed.running = None;
        }
        // Its true body, if one came while other bytes ran.
        let kept = self.unnamed.kept_bodies.remove(&hash);
        if not_the_block {
            self.drop_rejected_block_data();
            self.unnamed.started_unnamed.remove(&hash);
            // Its Gov5 copy was dropped while those bytes stood here.
            self.forget_fulfilled_fetch(hash);
            if !self.unnamed.is_named(&hash) {
                self.give_the_place_on(hash);
                // It waits for its name with the other bodies that do.
                if let Some(body) = kept
                    && self.decode_wire_block(&body.1).is_ok()
                {
                    self.hold_unbound_body(hash, body.0, body.1);
                }
            } else if self.h2_v4_identity.is_some() {
                // One named by its child has no view of its own yet.
                if let Some(view) = super::native_header_view(&hash) {
                    self.remember_named_parent(view.saturating_add(1), hash);
                }
                // One that is no better is asked for like one that never came.
                if let Some(body) = kept
                    && self.decode_wire_block(&body.1).is_ok()
                {
                    self.hold_unbound_body(hash, body.0, body.1);
                }
                if self.h2_v4_unbound_blocks.contains_key(&hash) {
                    self.unnamed.note_released();
                } else if let Some(source) = self.any_connected_peer() {
                    self.request_h2_v4_gov5_block(source, hash);
                }
            }
            // The block itself has not run: what waits for it still does.
            self.start_next_unnamed();
            return;
        }
        self.release_after(hash);
    }

    /// What a Gov5 body of a block finds here, before it is taken further.
    pub(super) fn gov5_copy_adds_nothing(&self, hash: &B256) -> bool {
        self.pending_block_data.contains_key(hash) || self.unnamed.holds(hash)
    }

    /// Whether bytes that declare `hash` came as native data and their run,
    /// the look at them included, has not ended.
    pub(super) fn native_copy_runs(&self, hash: &B256) -> bool {
        self.unnamed.runs.contains(hash) && self.pending_block_data.contains_key(hash)
    }

    /// Whether a block above `parent` waits for no body, only for a run.
    pub(super) fn parent_is_still_to_run(&self, parent: &B256) -> bool {
        self.profile1.is_some() && self.still_to_run(parent)
    }

    /// `hash` was executed, or its run ended: what waited for it goes on.
    pub(super) fn release_after(&mut self, hash: B256) {
        if self.profile1.is_none() {
            return;
        }
        let (ready, rest) = std::mem::take(&mut self.unnamed.after_parent)
            .into_iter()
            .partition(|(parent, _)| *parent == hash);
        self.unnamed.after_parent = rest;
        for (_, block) in ready {
            self.start_received_block(block);
        }
        self.release_children(hash);
        self.start_next_unnamed();
    }

    /// A block whose bytes failed their check takes no place: the next one of
    /// its view that waits gets it.
    fn give_the_place_on(&mut self, hash: B256) {
        let Some(view) = self
            .unnamed
            .places
            .iter()
            .find_map(|(view, place)| (*place == hash).then_some(*view))
        else {
            return;
        };
        let queued = self.unnamed.queued.get(&view);
        if queued.is_some_and(|block| block.hash == hash) {
            // Its true bytes came before this report.
            return;
        }
        self.unnamed.places.remove(&view);
        let Some(blocks) = self.unnamed.waiting.get_mut(&view) else {
            return;
        };
        let next = blocks.remove(0);
        if blocks.is_empty() {
            self.unnamed.waiting.remove(&view);
        }
        self.unnamed.places.insert(view, next.hash);
        self.unnamed.queued.insert(view, next);
    }

    #[cfg(test)]
    pub(super) fn after_parent(&self) -> usize {
        self.unnamed.after_parent.len()
    }

    #[cfg(test)]
    pub(super) fn sealed_pairs(&self) -> &VecDeque<SealedPair> {
        &self.unnamed.sealed_pairs
    }

    #[cfg(test)]
    pub(super) fn waiting_unnamed(&self) -> Vec<(u64, B256)> {
        self.unnamed
            .waiting
            .iter()
            .flat_map(|(view, blocks)| blocks.iter().map(|block| (*view, block.hash)))
            .collect()
    }

    /// Handles the run ends that arrived.
    #[cfg(test)]
    pub(super) fn drain_run_ends(&mut self) {
        while let Ok(ended) = self.unnamed.ended_rx.try_recv() {
            self.handle_run_ended(ended);
        }
    }
}
