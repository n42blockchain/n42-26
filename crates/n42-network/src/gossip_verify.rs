//! Verify-before-forward for Profile-1 consensus gossip (issue 15 phase 1,
//! item 4).
//!
//! gossipsub puts a message id into its duplicate cache when the message
//! arrives, before the application verdict, and cannot take it out again
//! (rust-libp2p 6348a0be `behaviour.rs`: insert at 1984, the cache is a
//! private field). So a message that reached this queue leaves it only with
//! a verdict from its CONTENT; nothing is evicted unverified. Memory is bound
//! by pausing hops instead: a paused hop is blacklisted in gossipsub, whose
//! blacklist check runs before the duplicate-cache insert (1848) and is not
//! scored (`peer_score.rs` 735). Its messages are then never cached, and the
//! same messages arrive through other members. gossipsub 0.50 has no
//! per-peer read backpressure, so this pause is the bound.
//!
//! - member hops: one FIFO each, served round-robin (a member's backlog
//!   delays only itself). A member hop reaching [`QueueCaps::member_hop`]
//!   entries is paused until its queue is down to half, with an ERROR. A
//!   member that keeps flooding is broken or byzantine (phase 2); it never
//!   costs another member's message.
//! - non-member hops: one shared FIFO, which takes one turn in the rotation.
//!   A non-member reaching [`QueueCaps::non_member_hop`] entries is cut
//!   (blacklisted for good and disconnected); while the shared FIFO holds
//!   [`QueueCaps::non_member_total`] entries, every non-member that sends
//!   one more is paused until it is down to half.
//! - the entry that triggers a pause or a cut is still queued and verified.
//!   The bound is the caps plus the messages the router accepted before the
//!   pause took effect.
//!
//! Verdicts:
//! - valid: handed to the node. It is forwarded (`Accept`) unless it is a
//!   variant: a later message for the same (topic, signer, view, kind) that
//!   has the same signature and carries no newer certificate. Signed fields
//!   leave some certificates unsigned (a Timeout signs only its view), so a
//!   re-send with a newer high QC/TC is a new variant. At most
//!   [`VARIANTS_PER_KEY`] are forwarded per key.
//! - invalid: `Ignore`, never `Reject` (peer scoring is on, and a member that
//!   relays without verifying, e.g. an older release, must not lose score);
//!   counted per last hop; only a non-member is cut.
//! - not verifiable yet: held (bounded). Profile 1 has one fixed validator
//!   set, so this does not occur there.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use alloy_primitives::{B256, keccak256};
use libp2p::PeerId;

use crate::h2_v4::H2V4Envelope;
use crate::h2_wire::{H2Message, H2QuorumCertificate, H2TimeoutCertificate};

/// Queue caps (see the module docs).
#[derive(Clone, Copy, Debug)]
pub struct QueueCaps {
    pub member_hop: usize,
    pub non_member_hop: usize,
    pub non_member_total: usize,
}

impl Default for QueueCaps {
    fn default() -> Self {
        Self {
            member_hop: 1024,
            non_member_hop: 64,
            non_member_total: 256,
        }
    }
}

/// Forwarded variants per (topic, signer, view, kind).
pub const VARIANTS_PER_KEY: usize = 3;
/// Views whose forwarded variants are remembered.
pub const VARIANT_VIEWS: usize = 256;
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

/// What tells variants of one (signer, view, kind) apart: the hash of the
/// signature (an aggregate for certificate-only kinds) and the highest view
/// of the certificates the signature does not cover.
pub fn variant_identity(message: &H2Message) -> (B256, u64) {
    fn qc(qc: &H2QuorumCertificate) -> u64 {
        qc.view
    }
    fn tc(tc: &H2TimeoutCertificate) -> u64 {
        tc.view.max(tc.high_qc.view)
    }
    match message {
        H2Message::Proposal(p) => (
            keccak256(p.signature.to_bytes()),
            qc(&p.justify_qc).max(p.prepare_qc.as_ref().map_or(0, qc)),
        ),
        H2Message::Vote(v) | H2Message::CommitVote(v) => (
            keccak256(v.signature.to_bytes()),
            v.high_tc.as_ref().map_or(0, tc),
        ),
        H2Message::Timeout(t) => (
            keccak256(t.signature.to_bytes()),
            qc(&t.high_qc).max(t.high_tc.as_ref().map_or(0, tc)),
        ),
        H2Message::NewView(n) => (
            keccak256(n.signature.to_bytes()),
            tc(&n.timeout_certificate),
        ),
        H2Message::PrepareQc(p) => (keccak256(&p.qc.aggregate_signature), 0),
        H2Message::Decide(d) => (keccak256(&d.commit_qc.aggregate_signature), 0),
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
    /// topic, so each topic keeps its own variants.
    pub kind: u8,
    pub arrived: Instant,
    pub item: T,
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
        }
    }
}

/// What the caller does after [`VerifyQueue::push`]; the entry is queued in
/// every case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Queued,
    /// Blacklist the hop until [`VerifyQueue::resumed`] returns it.
    Pause,
    /// A non-member at its cap: blacklist for good and disconnect.
    Cut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Slot {
    Member(PeerId),
    NonMembers,
}

/// Unverified messages; never evicts (see the module docs).
pub struct VerifyQueue<T> {
    caps: QueueCaps,
    members: HashMap<PeerId, VecDeque<Pending<T>>>,
    non_members: VecDeque<Pending<T>>,
    non_member_per_hop: HashMap<PeerId, usize>,
    rotation: VecDeque<Slot>,
    in_rotation: HashSet<Slot>,
    paused_members: HashSet<PeerId>,
    paused_non_members: HashSet<PeerId>,
    resumed: Vec<PeerId>,
    len: usize,
}

impl<T> Default for VerifyQueue<T> {
    fn default() -> Self {
        Self::new(QueueCaps::default())
    }
}

impl<T> VerifyQueue<T> {
    pub fn new(caps: QueueCaps) -> Self {
        Self {
            caps,
            members: HashMap::new(),
            non_members: VecDeque::new(),
            non_member_per_hop: HashMap::new(),
            rotation: VecDeque::new(),
            in_rotation: HashSet::new(),
            paused_members: HashSet::new(),
            paused_non_members: HashSet::new(),
            resumed: Vec::new(),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Hops paused now (members and non-members).
    pub fn paused(&self) -> usize {
        self.paused_members.len() + self.paused_non_members.len()
    }

    /// Queues `entry` (never drops it) and says what to do with its hop.
    pub fn push(&mut self, entry: Pending<T>) -> Admit {
        let hop = entry.hop;
        self.len += 1;
        if entry.member {
            let queue = self.members.entry(hop).or_default();
            queue.push_back(entry);
            let full = queue.len() >= self.caps.member_hop;
            self.enter_rotation(Slot::Member(hop));
            if full && self.paused_members.insert(hop) {
                return Admit::Pause;
            }
            return Admit::Queued;
        }
        self.non_members.push_back(entry);
        self.enter_rotation(Slot::NonMembers);
        let in_hop = self.non_member_per_hop.entry(hop).or_default();
        *in_hop += 1;
        if *in_hop >= self.caps.non_member_hop {
            self.paused_non_members.remove(&hop);
            return Admit::Cut;
        }
        if self.non_members.len() >= self.caps.non_member_total
            && self.paused_non_members.insert(hop)
        {
            return Admit::Pause;
        }
        Admit::Queued
    }

    /// Next entry to verify: round-robin over member hops and the
    /// non-member FIFO.
    pub fn pop(&mut self) -> Option<Pending<T>> {
        let slot = self.rotation.pop_front()?;
        let (entry, more) = match slot {
            Slot::Member(hop) => {
                let queue = self.members.get_mut(&hop)?;
                let entry = queue.pop_front()?;
                let more = !queue.is_empty();
                if queue.len() <= self.caps.member_hop / 2 && self.paused_members.remove(&hop) {
                    self.resumed.push(hop);
                }
                if !more {
                    self.members.remove(&hop);
                }
                (entry, more)
            }
            Slot::NonMembers => {
                let entry = self.non_members.pop_front()?;
                if let Some(n) = self.non_member_per_hop.get_mut(&entry.hop) {
                    *n -= 1;
                    if *n == 0 {
                        self.non_member_per_hop.remove(&entry.hop);
                    }
                }
                if self.non_members.len() <= self.caps.non_member_total / 2 {
                    self.resumed.extend(self.paused_non_members.drain());
                }
                (entry, !self.non_members.is_empty())
            }
        };
        if more {
            self.rotation.push_back(slot);
        } else {
            self.in_rotation.remove(&slot);
        }
        self.len -= 1;
        Some(entry)
    }

    /// Hops whose pause ended since the last call (unblacklist them).
    pub fn resumed(&mut self) -> Vec<PeerId> {
        std::mem::take(&mut self.resumed)
    }

    fn enter_rotation(&mut self, slot: Slot) {
        if self.in_rotation.insert(slot) {
            self.rotation.push_back(slot);
        }
    }
}

/// (signature hash, highest carried certificate view).
type Variant = (B256, u64);
/// (topic + kind, signer).
type VariantKey = (u8, Option<u32>);

/// Forwarded variants per (topic + kind, signer, view).
#[derive(Default)]
pub struct Forwarded {
    views: BTreeMap<u64, HashMap<VariantKey, Vec<Variant>>>,
}

impl Forwarded {
    /// Records a verified message; true when it is forwarded: the first for
    /// its key, or a later one with another signature or a newer carried
    /// certificate, up to [`VARIANTS_PER_KEY`].
    pub fn admit(&mut self, kind: u8, signer: Option<u32>, view: u64, message: &H2Message) -> bool {
        let (signature, carried) = variant_identity(message);
        let seen = self
            .views
            .entry(view)
            .or_default()
            .entry((kind, signer))
            .or_default();
        let newer = seen.iter().all(|(s, c)| *s != signature || carried > *c);
        let forward = newer && seen.len() < VARIANTS_PER_KEY;
        if forward {
            seen.push((signature, carried));
        }
        while self.views.len() > VARIANT_VIEWS {
            self.views.pop_first();
        }
        forward
    }

    /// Forgets views below `view`.
    pub fn prune_below(&mut self, view: u64) {
        self.views = self.views.split_off(&view);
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

    fn pending(hop: PeerId, member: bool, view: u64, item: u32) -> Pending<u32> {
        Pending::new(hop, member, Some(1), view, VOTE, item)
    }

    fn caps(member_hop: usize, non_member_hop: usize, non_member_total: usize) -> QueueCaps {
        QueueCaps {
            member_hop,
            non_member_hop,
            non_member_total,
        }
    }

    #[test]
    fn nothing_is_ever_dropped_and_a_full_member_hop_is_paused_then_resumed() {
        let mut queue = VerifyQueue::new(caps(4, 64, 256));
        let member = PeerId::random();
        let admits: Vec<Admit> = (0..6)
            .map(|i| queue.push(pending(member, true, i, i as u32)))
            .collect();
        assert_eq!(admits[3], Admit::Pause, "paused at its cap");
        assert!(admits.iter().filter(|a| **a == Admit::Pause).count() == 1);
        assert_eq!(queue.len(), 6, "every entry kept");
        let mut out = Vec::new();
        let mut resumed = Vec::new();
        while let Some(e) = queue.pop() {
            out.push(e.item);
            resumed.extend(queue.resumed());
        }
        assert_eq!(out, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(resumed, vec![member]);
    }

    #[test]
    fn non_members_are_cut_at_their_hop_cap_and_paused_when_their_pool_is_full() {
        let mut queue = VerifyQueue::new(caps(1024, 3, 4));
        let (a, b, c) = (PeerId::random(), PeerId::random(), PeerId::random());
        assert_eq!(queue.push(pending(a, false, 1, 0)), Admit::Queued);
        assert_eq!(queue.push(pending(a, false, 2, 1)), Admit::Queued);
        assert_eq!(queue.push(pending(a, false, 3, 2)), Admit::Cut);
        assert_eq!(
            queue.push(pending(b, false, 4, 3)),
            Admit::Pause,
            "pool full"
        );
        assert_eq!(queue.push(pending(c, false, 5, 4)), Admit::Pause);
        assert_eq!(queue.len(), 5, "kept");
        let mut resumed = Vec::new();
        while queue.pop().is_some() {
            resumed.extend(queue.resumed());
        }
        resumed.sort();
        let mut want = vec![b, c];
        want.sort();
        assert_eq!(resumed, want);
    }

    /// Coordinator N1 (c): a member's backlog delays only itself.
    #[test]
    fn member_hops_are_served_round_robin() {
        let mut queue = VerifyQueue::new(caps(100_000, 64, 256));
        let (flooding, honest) = (PeerId::random(), PeerId::random());
        for i in 0..1000 {
            queue.push(pending(flooding, true, i, i as u32));
        }
        queue.push(pending(PeerId::random(), false, 1, 5_000));
        queue.push(pending(honest, true, 9, 9_000));
        let first: Vec<u32> = (0..3).map(|_| queue.pop().unwrap().item).collect();
        assert!(
            first.contains(&9_000) && first.contains(&5_000),
            "{first:?}"
        );
    }

    #[test]
    fn variants_are_forwarded_only_when_new_signed_or_carrying_a_newer_certificate() {
        use crate::h2_wire::H2Timeout;
        let key = n42_primitives::BlsSecretKey::random().unwrap();
        let timeout = |sig: &[u8], high_qc_view: u64| {
            H2Message::Timeout(H2Timeout {
                view: 10,
                high_qc: H2QuorumCertificate {
                    view: high_qc_view,
                    block_hash: B256::ZERO,
                    aggregate_signature: vec![],
                    signers_bitmap: vec![0, 0],
                },
                sender: 2,
                signature: key.sign(sig),
                high_tc: None,
            })
        };
        let mut forwarded = Forwarded::default();
        assert!(forwarded.admit(5, Some(2), 10, &timeout(b"a", 7)));
        assert!(
            !forwarded.admit(5, Some(2), 10, &timeout(b"a", 7)),
            "re-wrap, same certificate"
        );
        assert!(
            !forwarded.admit(5, Some(2), 10, &timeout(b"a", 6)),
            "older certificate"
        );
        assert!(
            forwarded.admit(5, Some(2), 10, &timeout(b"a", 8)),
            "newer high QC"
        );
        assert!(
            forwarded.admit(5, Some(2), 10, &timeout(b"b", 8)),
            "another signature"
        );
        assert!(
            !forwarded.admit(5, Some(2), 10, &timeout(b"c", 9)),
            "cap per key"
        );
        assert!(
            forwarded.admit(5 | 0x80, Some(2), 10, &timeout(b"a", 7)),
            "other topic"
        );
        forwarded.prune_below(11);
        assert!(forwarded.admit(5, Some(2), 10, &timeout(b"a", 7)));
    }

    #[test]
    fn holds_are_bounded_per_signer_epoch_in_total_and_in_time() {
        let mut held = HoldTable::default();
        let hop = PeerId::random();
        for i in 0..HELD_PER_SIGNER_EPOCH as u32 {
            held.hold(9, pending(hop, true, 1800, i)).unwrap();
        }
        assert!(held.hold(9, pending(hop, true, 1801, 99)).is_err());
        assert!(held.hold(10, pending(hop, true, 2001, 99)).is_ok());
        assert_eq!(held.expire(Instant::now()), 0);
        assert_eq!(
            held.expire(Instant::now() + HELD_MAX_AGE),
            HELD_PER_SIGNER_EPOCH + 1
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

    /// Per-message cost of push + pop with many hops (network task).
    #[test]
    #[ignore = "timing; run with --ignored --nocapture"]
    fn queue_cost_under_a_flood() {
        let mut queue = VerifyQueue::<u32>::new(caps(1 << 20, 1 << 20, 1 << 20));
        let hops: Vec<PeerId> = (0..100).map(|_| PeerId::random()).collect();
        for i in 0..4096u32 {
            queue.push(pending(hops[i as usize % 100], i % 2 == 0, u64::from(i), i));
        }
        let rounds = 1_000_000u32;
        let start = Instant::now();
        for i in 0..rounds {
            queue.push(pending(hops[i as usize % 100], i % 2 == 0, u64::from(i), i));
            let _ = queue.pop();
            let _ = queue.resumed();
        }
        let per = start.elapsed() / rounds;
        println!(
            "QUEUE_COST per push + pop at {} entries: {per:?}",
            queue.len()
        );
        assert!(per < Duration::from_micros(5));
    }
}
