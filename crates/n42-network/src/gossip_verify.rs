//! Verify-before-forward for Profile-1 consensus gossip (issue 15 phase 1,
//! item 4).
//!
//! gossipsub puts a message id into its duplicate cache when the message
//! arrives, before the application verdict, and offers no way to take it out
//! again (rust-libp2p 6348a0be, `behaviour.rs` 1984; the cache is private).
//! So a message must leave this queue with a verdict from its CONTENT: any
//! drop before verification loses that message for the cache lifetime, even
//! when a member relays it later. The network service withholds the verdict
//! of an H2 consensus message until its signatures are checked:
//!
//! - valid: `Accept` (forwarded) and handed to the node, for the first
//!   message per (signer, view, kind); a later valid variant (a real signed
//!   message re-wrapped with another genuine certificate in an unsigned
//!   field) is handed to the node but not forwarded;
//! - invalid: `Ignore` (never `Reject`: peer scoring is on, and a member that
//!   relays without verifying, e.g. an older release during a rolling upgrade,
//!   must not be penalised for a forgery it relayed); counted per last hop;
//! - not verifiable yet (no validator set for the view): held, bounded per
//!   (claimed signer, epoch), in count and in time. Profile 1 has one fixed
//!   set, so this path does not occur there.
//!
//! Before verification:
//! - a non-member hop reaching [`NON_MEMBER_HOP_CAP`] unverified entries is
//!   cut by the caller (blocked below gossipsub, so its further relays never
//!   reach the duplicate cache); the entry that reached the cap is still
//!   verified. Members have no per-hop cap.
//! - an entry is PROTECTED when it is the first from its hop for its
//!   (claimed signer, view, kind), its claimed signer is inside the view's
//!   validator set, its view lies in the window around the node's current
//!   view (none before the current view is known), at most
//!   [`PROTECTED_MAX`] are protected, and no message of that (signer, view,
//!   kind) has verified yet. Honest traffic is always protected (one message per
//!   signer, view and kind). The claimed signer is the sender's choice, but a
//!   hop can protect at most one entry per (signer, view, kind), so copying a
//!   validator's index takes nothing from other hops.
//! - at [`GLOBAL_QUEUE`] the oldest ORDINARY entry is evicted (non-member
//!   hops first), then the oldest protected entry of a non-member hop. A
//!   protected entry of a member hop is never evicted: there are at most
//!   members x (validators + 1) x window views x kinds of them, below the cap.
//! - verification order: protected (member hops first), then ordinary.
//!
//! All bookkeeping is O(1) per message.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use libp2p::PeerId;

use crate::h2_v4::H2V4Envelope;
use crate::h2_wire::H2Message;

/// Unverified entries of a non-member hop at which the hop is cut.
pub const NON_MEMBER_HOP_CAP: usize = 64;
/// Unverified entries in total before ordinary entries are evicted.
pub const GLOBAL_QUEUE: usize = 4096;
/// Views around the node's current view whose messages can be protected:
/// `current - WINDOW_BEHIND ..= current + WINDOW_AHEAD`.
pub const WINDOW_BEHIND: u64 = 1;
pub const WINDOW_AHEAD: u64 = 3;
/// Held entries per (claimed signer, epoch).
pub const HELD_PER_SIGNER_EPOCH: usize = 6;
/// Held entries in total.
pub const HELD_TOTAL: usize = 1024;
/// A held entry is dropped after this long.
pub const HELD_MAX_AGE: Duration = Duration::from_secs(60);
/// Verification failures per last hop and window before a non-member is cut.
pub const FAILURE_BUDGET: u32 = 32;
/// Window of [`FAILURE_BUDGET`].
pub const FAILURE_WINDOW: Duration = Duration::from_secs(10);
/// At most this many protected entries in total; beyond, entries are
/// ordinary. With n7's 7 validators and 6 members the protected entries of
/// member hops stay far below it: 6 x 8 signers x 6 views x 7 kinds = 2016.
pub const PROTECTED_MAX: usize = GLOBAL_QUEUE / 2;
/// Concurrent verifications.
pub const VERIFY_WORKERS: usize = 4;

/// Outcome of a content check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    Valid,
    Invalid,
    /// No validator set is known for the message's view yet.
    NotYet,
}

/// Content verification of H2 consensus messages against a snapshot of the
/// validator sets, implemented by the consensus service.
pub trait GossipVerifier: Send + Sync + 'static {
    fn verify(&self, envelope: &H2V4Envelope) -> Checked;
    /// Epoch of a view, for the hold bounds.
    fn epoch_of(&self, view: u64) -> u64;
    /// Bumps whenever the verifier learns new validator sets; held entries
    /// are retried when it changes.
    fn generation(&self) -> u64;
    /// Size of the validator set of a view, if known: a claimed signer at or
    /// above it cannot be protected.
    fn signer_count(&self, view: u64) -> Option<u32>;
}

/// The signer an H2 message claims (`None` for certificate-only kinds).
pub fn claimed_signer(message: &H2Message) -> Option<u32> {
    match message {
        H2Message::Proposal(p) => Some(p.proposer),
        H2Message::Vote(v) | H2Message::CommitVote(v) => Some(v.voter),
        H2Message::Timeout(t) => Some(t.sender),
        H2Message::NewView(n) => Some(n.leader),
        H2Message::PrepareQc(_) | H2Message::Decide(_) => None,
    }
}

/// One unverified message.
#[derive(Debug)]
pub struct Pending<T> {
    pub hop: PeerId,
    /// The hop is a consensus member (or no member set is configured).
    pub member: bool,
    pub signer: Option<u32>,
    pub view: u64,
    /// `H2MessageKind` as a byte; the caller sets the high bit for the gov5
    /// topic, so each topic keeps its own first copy.
    pub kind: u8,
    pub arrived: Instant,
    pub item: T,
    /// The claimed signer is inside the view's validator set (or the kind
    /// has no single signer); only such entries can be protected.
    pub eligible: bool,
    /// Set by the queue.
    protected: bool,
}

impl<T> Pending<T> {
    pub fn new(
        hop: PeerId,
        member: bool,
        signer: Option<u32>,
        view: u64,
        kind: u8,
        item: T,
    ) -> Self {
        Self {
            hop,
            member,
            signer,
            view,
            kind,
            arrived: Instant::now(),
            item,
            eligible: true,
            protected: false,
        }
    }

    /// Marks whether the claimed signer is inside the validator set.
    pub const fn with_eligible(mut self, eligible: bool) -> Self {
        self.eligible = eligible;
        self
    }

    pub const fn protected(&self) -> bool {
        self.protected
    }
}

/// (signer, view, kind).
type MessageKey = (Option<u32>, u64, u8);

/// What [`VerifyQueue::push`] did.
#[derive(Debug)]
pub struct Pushed<T> {
    /// The hop is a non-member that reached [`NON_MEMBER_HOP_CAP`]: cut it.
    pub cut_hop: bool,
    /// An entry evicted to stay within [`GLOBAL_QUEUE`] (never a protected
    /// entry of a member hop).
    pub evicted: Option<Pending<T>>,
}

const PROTECTED_MEMBER: usize = 0;
const PROTECTED_OTHER: usize = 1;
const ORDINARY_MEMBER: usize = 2;
const ORDINARY_OTHER: usize = 3;

/// Bounded queue of unverified messages (see the module docs).
pub struct VerifyQueue<T> {
    lanes: [VecDeque<Pending<T>>; 4],
    per_hop: HashMap<PeerId, usize>,
    protected_keys: HashSet<(PeerId, MessageKey)>,
    verified: HashSet<MessageKey>,
    protected_count: usize,
    /// Protected views; `None` (current view not known yet) protects none.
    window: Option<(u64, u64)>,
    non_member_hop_cap: usize,
    global_cap: usize,
}

impl<T> Default for VerifyQueue<T> {
    fn default() -> Self {
        Self::with_caps(NON_MEMBER_HOP_CAP, GLOBAL_QUEUE)
    }
}

impl<T> VerifyQueue<T> {
    pub fn with_caps(non_member_hop_cap: usize, global_cap: usize) -> Self {
        Self {
            lanes: Default::default(),
            per_hop: HashMap::new(),
            protected_keys: HashSet::new(),
            verified: HashSet::new(),
            protected_count: 0,
            window: None,
            non_member_hop_cap,
            global_cap,
        }
    }

    pub fn len(&self) -> usize {
        self.lanes.iter().map(VecDeque::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.lanes.iter().all(VecDeque::is_empty)
    }

    /// Sets the protected window around the node's current view.
    pub fn set_current_view(&mut self, current: u64) {
        self.window = Some((
            current.saturating_sub(WINDOW_BEHIND),
            current.saturating_add(WINDOW_AHEAD),
        ));
    }

    fn in_window(&self, view: u64) -> bool {
        self.window
            .is_some_and(|(low, high)| (low..=high).contains(&view))
    }

    /// Queues `entry`. Never drops it; may evict an older ordinary entry
    /// (or, with no ordinary entry left, a protected entry of a non-member
    /// hop).
    pub fn push(&mut self, mut entry: Pending<T>) -> Pushed<T> {
        let in_hop = self.per_hop.entry(entry.hop).or_default();
        *in_hop += 1;
        let cut_hop = !entry.member && *in_hop >= self.non_member_hop_cap;
        let key = (entry.signer, entry.view, entry.kind);
        entry.protected = entry.eligible
            && self.protected_count < PROTECTED_MAX
            && self.in_window(entry.view)
            && !self.verified.contains(&key)
            && self.protected_keys.insert((entry.hop, key));
        if entry.protected {
            self.protected_count += 1;
        }
        let evicted = if self.len() >= self.global_cap {
            self.evict()
        } else {
            None
        };
        let lane = match (entry.protected, entry.member) {
            (true, true) => PROTECTED_MEMBER,
            (true, false) => PROTECTED_OTHER,
            (false, true) => ORDINARY_MEMBER,
            (false, false) => ORDINARY_OTHER,
        };
        self.lanes[lane].push_back(entry);
        Pushed { cut_hop, evicted }
    }

    /// Next entry to verify: protected (member hops first), then ordinary.
    pub fn pop(&mut self) -> Option<Pending<T>> {
        let lane = (0..4).find(|lane| !self.lanes[*lane].is_empty())?;
        let entry = self.lanes[lane].pop_front()?;
        self.forget(&entry);
        Some(entry)
    }

    /// Records a verified message; true when it is the first of its
    /// (signer, view, kind), the only one that is forwarded.
    pub fn note_verified(&mut self, signer: Option<u32>, view: u64, kind: u8) -> bool {
        self.verified.insert((signer, view, kind))
    }

    /// Forgets verified keys of views below `view`.
    pub fn prune_below(&mut self, view: u64) {
        self.verified.retain(|(_, v, _)| *v >= view);
    }

    fn evict(&mut self) -> Option<Pending<T>> {
        let lane = [ORDINARY_OTHER, ORDINARY_MEMBER, PROTECTED_OTHER]
            .into_iter()
            .find(|lane| !self.lanes[*lane].is_empty())?;
        let entry = self.lanes[lane].pop_front()?;
        self.forget(&entry);
        Some(entry)
    }

    fn forget(&mut self, entry: &Pending<T>) {
        if let Some(n) = self.per_hop.get_mut(&entry.hop) {
            *n -= 1;
            if *n == 0 {
                self.per_hop.remove(&entry.hop);
            }
        }
        if entry.protected {
            self.protected_count -= 1;
            self.protected_keys
                .remove(&(entry.hop, (entry.signer, entry.view, entry.kind)));
        }
    }
}

type HoldKey = (Option<u32>, u64);

/// Messages whose validator set is not known yet.
pub struct HoldTable<T> {
    entries: VecDeque<(HoldKey, Pending<T>)>,
    per_key: HashMap<HoldKey, usize>,
}

impl<T> Default for HoldTable<T> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            per_key: HashMap::new(),
        }
    }
}

impl<T> HoldTable<T> {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Holds `entry` under its (claimed signer, epoch); returns it if that
    /// key or the table is full.
    pub fn hold(&mut self, epoch: u64, entry: Pending<T>) -> Result<(), Pending<T>> {
        let key = (entry.signer, epoch);
        let n = self.per_key.get(&key).copied().unwrap_or(0);
        if n >= HELD_PER_SIGNER_EPOCH || self.entries.len() >= HELD_TOTAL {
            return Err(entry);
        }
        self.per_key.insert(key, n + 1);
        self.entries.push_back((key, entry));
        Ok(())
    }

    /// Drops entries older than [`HELD_MAX_AGE`]; returns how many.
    pub fn expire(&mut self, now: Instant) -> usize {
        let before = self.entries.len();
        while let Some((_, front)) = self.entries.front() {
            if now.duration_since(front.arrived) < HELD_MAX_AGE {
                break;
            }
            let (key, _) = self.entries.pop_front().expect("front exists");
            self.release_key(key);
        }
        before - self.entries.len()
    }

    /// Takes every held entry for another verification attempt.
    pub fn take_all(&mut self) -> Vec<Pending<T>> {
        self.per_key.clear();
        self.entries.drain(..).map(|(_, e)| e).collect()
    }

    fn release_key(&mut self, key: HoldKey) {
        if let Some(n) = self.per_key.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                self.per_key.remove(&key);
            }
        }
    }
}

/// Verification failures per last hop in a sliding window.
#[derive(Default)]
pub struct FailureBudget {
    hops: HashMap<PeerId, (Instant, u32)>,
}

impl FailureBudget {
    /// Counts one failure of `hop`; true when the hop is over
    /// [`FAILURE_BUDGET`] in the current window.
    pub fn fail(&mut self, hop: PeerId, now: Instant) -> bool {
        if self.hops.len() >= 4096 {
            self.hops
                .retain(|_, (start, _)| now.duration_since(*start) < FAILURE_WINDOW);
        }
        let slot = self.hops.entry(hop).or_insert((now, 0));
        if now.duration_since(slot.0) >= FAILURE_WINDOW {
            *slot = (now, 0);
        }
        slot.1 += 1;
        slot.1 > FAILURE_BUDGET
    }

    pub fn forget(&mut self, hop: &PeerId) {
        self.hops.remove(hop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VOTE: u8 = 2;

    fn pending(
        hop: PeerId,
        member: bool,
        signer: Option<u32>,
        view: u64,
        item: u32,
    ) -> Pending<u32> {
        Pending::new(hop, member, signer, view, VOTE, item)
    }

    #[test]
    fn a_non_member_reaching_its_cap_is_cut_and_its_entry_still_queued() {
        let mut queue = VerifyQueue::with_caps(2, 100);
        let (sybil, member) = (PeerId::random(), PeerId::random());
        assert!(!queue.push(pending(sybil, false, Some(1), 5, 0)).cut_hop);
        let pushed = queue.push(pending(sybil, false, Some(1), 6, 1));
        assert!(pushed.cut_hop && pushed.evicted.is_none());
        for i in 0..10 {
            assert!(
                !queue
                    .push(pending(member, true, Some(2), 5 + i, 10 + i as u32))
                    .cut_hop
            );
        }
        assert_eq!(queue.len(), 12, "nothing dropped");
    }

    /// Coordinator item 1 + 2: a flood at the global cap from sybil hops,
    /// copying a verified validator's index and spreading made-up views,
    /// evicts no real vote; all seven are verified first.
    #[test]
    fn a_cap_flood_with_copied_indices_and_made_up_views_keeps_every_real_vote() {
        const VIEW: u64 = 42;
        const REAL: u32 = 1_000_000;
        let mut queue = VerifyQueue::with_caps(64, 256);
        queue.set_current_view(VIEW);
        assert!(queue.note_verified(Some(0), VIEW, VOTE));
        let members: Vec<PeerId> = (0..7).map(|_| PeerId::random()).collect();
        let mut evicted = Vec::new();
        for v in 1..7u32 {
            evicted.extend(
                queue
                    .push(pending(members[v as usize], true, Some(v), VIEW, REAL + v))
                    .evicted,
            );
        }
        let sybils: Vec<PeerId> = (0..40).map(|_| PeerId::random()).collect();
        let mut n = 0u32;
        for _ in 0..64 {
            for sybil in &sybils {
                // Half copy a verified index in-window, half invent views.
                let view = if n.is_multiple_of(2) {
                    VIEW
                } else {
                    1_000 + u64::from(n)
                };
                evicted.extend(queue.push(pending(*sybil, false, Some(0), view, n)).evicted);
                n += 1;
            }
        }
        // Validator 0's real vote arrives late, through a member, and is not
        // protected (its key verified already): it may wait, never vanish
        // while sybil entries remain.
        evicted.extend(
            queue
                .push(pending(members[0], true, Some(0), VIEW, REAL))
                .evicted,
        );
        assert!(queue.len() <= 257);
        assert!(!evicted.is_empty(), "the flood reached the cap");
        assert!(
            evicted.iter().all(|e| e.item < REAL),
            "no real vote evicted"
        );
        let order: Vec<u32> = std::iter::from_fn(|| queue.pop()).map(|e| e.item).collect();
        assert!(
            order[..6].iter().all(|i| *i > REAL),
            "real first messages verified first: {:?}",
            &order[..8]
        );
        assert_eq!(order.iter().filter(|i| **i >= REAL).count(), 7);
    }

    #[test]
    fn protection_needs_the_window_and_is_one_per_hop_and_key() {
        let mut queue = VerifyQueue::with_caps(1000, 1000);
        queue.set_current_view(100);
        let hop = PeerId::random();
        for view in [98, 99, 100, 101, 102, 103] {
            queue.push(pending(hop, true, Some(3), view, view as u32));
        }
        queue.push(pending(hop, true, Some(3), 100, 7));
        let other = PeerId::random();
        queue.push(pending(other, true, Some(3), 100, 8));
        let protected: Vec<u32> = queue.lanes[PROTECTED_MEMBER]
            .iter()
            .map(|e| e.item)
            .collect();
        assert_eq!(protected, vec![99, 100, 101, 102, 103, 8]);
        assert!(queue.note_verified(Some(3), 101, VOTE));
        queue.push(pending(PeerId::random(), true, Some(3), 101, 9));
        assert_eq!(queue.lanes[ORDINARY_MEMBER].back().map(|e| e.item), Some(9));
        assert!(
            !queue.note_verified(Some(3), 101, VOTE),
            "a second variant is not first"
        );
    }

    #[test]
    fn nothing_is_protected_before_the_current_view_or_outside_the_set() {
        let mut queue = VerifyQueue::with_caps(1000, 3);
        let member = PeerId::random();
        for view in 0..3u32 {
            queue.push(pending(member, true, Some(1), u64::from(view), view));
        }
        assert!(queue.lanes[PROTECTED_MEMBER].is_empty());
        let pushed = queue.push(pending(member, true, Some(1), 9, 9));
        assert_eq!(
            pushed.evicted.map(|e| e.item),
            Some(0),
            "bounded with no window"
        );
        queue.set_current_view(50);
        queue.push(pending(member, true, Some(1), 50, 50).with_eligible(false));
        assert!(queue.lanes[PROTECTED_MEMBER].is_empty());
    }

    #[test]
    fn eviction_never_takes_a_protected_member_entry() {
        let mut queue = VerifyQueue::with_caps(1000, 4);
        queue.set_current_view(10);
        let member = PeerId::random();
        for v in 0..4u32 {
            queue.push(pending(member, true, Some(v), 10, v));
        }
        let pushed = queue.push(pending(PeerId::random(), false, Some(9), 10, 99));
        assert!(
            pushed.evicted.is_none(),
            "nothing evictable; over the cap instead"
        );
        let pushed = queue.push(pending(PeerId::random(), false, Some(9), 5_000, 100));
        assert_eq!(pushed.evicted.map(|e| e.item), Some(99));
    }

    #[test]
    fn holds_are_bounded_per_signer_epoch_in_total_and_in_time() {
        let mut held = HoldTable::default();
        let hop = PeerId::random();
        for i in 0..HELD_PER_SIGNER_EPOCH as u32 {
            held.hold(9, pending(hop, true, Some(1), 1800, i)).unwrap();
        }
        assert!(held.hold(9, pending(hop, true, Some(1), 1801, 99)).is_err());
        assert!(held.hold(9, pending(hop, true, Some(2), 1801, 99)).is_ok());
        assert!(held.hold(10, pending(hop, true, Some(1), 2001, 99)).is_ok());
        assert_eq!(held.expire(Instant::now()), 0);
        assert_eq!(
            held.expire(Instant::now() + HELD_MAX_AGE),
            HELD_PER_SIGNER_EPOCH + 2
        );
        assert!(held.is_empty());
    }

    #[test]
    fn the_failure_budget_counts_per_hop_and_window() {
        let mut budget = FailureBudget::default();
        let (a, b) = (PeerId::random(), PeerId::random());
        let t = Instant::now();
        for _ in 0..FAILURE_BUDGET {
            assert!(!budget.fail(a, t));
        }
        assert!(budget.fail(a, t));
        assert!(!budget.fail(b, t));
        assert!(!budget.fail(a, t + FAILURE_WINDOW));
    }

    /// Coordinator item 3: per-message cost of the queue at the global cap
    /// (push with eviction + pop), on the network task.
    #[test]
    #[ignore = "timing; run with --ignored --nocapture"]
    fn queue_cost_under_a_cap_flood() {
        let mut queue = VerifyQueue::<u32>::default();
        queue.set_current_view(1_000);
        let hops: Vec<PeerId> = (0..100).map(|_| PeerId::random()).collect();
        for i in 0..GLOBAL_QUEUE as u32 {
            queue.push(pending(
                hops[i as usize % 100],
                false,
                Some(i % 7),
                1_000 + u64::from(i % 3),
                i,
            ));
        }
        let rounds = 1_000_000u32;
        let start = Instant::now();
        for i in 0..rounds {
            let _ = queue.push(pending(
                hops[i as usize % 100],
                false,
                Some(i % 7),
                1_000 + u64::from(i % 3),
                i,
            ));
            if i % 2 == 0 {
                let _ = queue.pop();
            }
        }
        let per = start.elapsed() / rounds;
        println!(
            "QUEUE_COST per push(+evict) and half a pop at {} entries: {per:?}",
            queue.len()
        );
        assert!(per < Duration::from_micros(5));
    }
}
