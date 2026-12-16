//! Verify-before-forward for Profile-1 consensus gossip (issue 15 phase 1,
//! item 4).
//!
//! gossipsub puts a message id into its duplicate cache before the
//! application verdict, so a verdict must depend on the message content, never
//! on who relayed it: an `Ignore` because of the last hop would drop the same
//! honest message relayed later by a member. The network service therefore
//! withholds the verdict of an H2 consensus message until its signatures are
//! checked against the validator set:
//!
//! - valid: `Accept` (forwarded) and handed to the node;
//! - invalid: `Ignore` (never `Reject`: peer scoring is on, and a member that
//!   relays without verifying, e.g. an older release during a rolling upgrade,
//!   must not be penalised for a forgery it relayed); counted per last hop;
//! - not verifiable yet (validator set for its epoch unknown): held, bounded
//!   per (claimed signer, epoch), in count and in time, and retried when the
//!   verifier learns new sets.
//!
//! Verification runs on its own worker pool against the verifier's snapshot
//! of validator sets, never on the consensus loop.
//!
//! Bounds before verification are per last hop (in-flight cap) and global.
//! The claimed signer index is read before verification, so it is the
//! attacker's choice: the eviction order protects at most
//! [`PROTECTED_PER_SIGNER_VIEW`] entries per (claimed signer, view), and an
//! entry of a signer with nothing queued or verified yet in that view is
//! evicted last.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use libp2p::PeerId;

use crate::h2_v4::H2V4Envelope;
use crate::h2_wire::H2Message;

/// At most this many unverified entries per last hop.
pub const PER_HOP_IN_FLIGHT: usize = 64;
/// At most this many unverified entries in total.
pub const GLOBAL_QUEUE: usize = 4096;
/// Entries per (claimed signer, view) that count as protected from eviction.
/// An honest validator sends a handful per view: proposal, R1, R2,
/// timeout / new-view, decide.
pub const PROTECTED_PER_SIGNER_VIEW: usize = 6;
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
    /// The validator set of the message's epoch is not known yet.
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

/// One unverified message.
#[derive(Debug)]
pub struct Pending<T> {
    pub hop: PeerId,
    pub signer: Option<u32>,
    pub view: u64,
    pub arrived: Instant,
    pub item: T,
}

type Key = (Option<u32>, u64);

/// Why an entry left the queue unverified.
#[derive(Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Queued,
    /// The last hop is at [`PER_HOP_IN_FLIGHT`]; the new entry was dropped.
    HopFull,
    /// The global queue was full; one entry (maybe the new one's hop's) was
    /// evicted to make room.
    QueuedEvicted,
}

/// Bounded queue of unverified messages with the eviction order above.
pub struct VerifyQueue<T> {
    entries: VecDeque<Pending<T>>,
    per_hop: HashMap<PeerId, usize>,
    queued_per_key: HashMap<Key, usize>,
    verified_per_key: HashMap<Key, usize>,
    per_hop_cap: usize,
    global_cap: usize,
}

impl<T> Default for VerifyQueue<T> {
    fn default() -> Self {
        Self::with_caps(PER_HOP_IN_FLIGHT, GLOBAL_QUEUE)
    }
}

impl<T> VerifyQueue<T> {
    pub fn with_caps(per_hop_cap: usize, global_cap: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            per_hop: HashMap::new(),
            queued_per_key: HashMap::new(),
            verified_per_key: HashMap::new(),
            per_hop_cap,
            global_cap,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Queues `entry`, or returns it with the reason it was not queued.
    /// Evicted entries are returned through `evicted`.
    pub fn push(
        &mut self,
        entry: Pending<T>,
        evicted: &mut Vec<Pending<T>>,
    ) -> Result<PushOutcome, (PushOutcome, Pending<T>)> {
        if self.per_hop.get(&entry.hop).copied().unwrap_or(0) >= self.per_hop_cap {
            return Err((PushOutcome::HopFull, entry));
        }
        let mut outcome = PushOutcome::Queued;
        if self.entries.len() >= self.global_cap {
            if let Some(victim) = self.evict_one() {
                evicted.push(victim);
            }
            outcome = PushOutcome::QueuedEvicted;
        }
        *self.per_hop.entry(entry.hop).or_default() += 1;
        *self
            .queued_per_key
            .entry((entry.signer, entry.view))
            .or_default() += 1;
        self.entries.push_back(entry);
        Ok(outcome)
    }

    /// Next entry to verify: the oldest protected one, else the oldest.
    pub fn pop(&mut self) -> Option<Pending<T>> {
        let index = self.protection().iter().position(|p| *p).unwrap_or(0);
        self.remove_at(index)
    }

    /// Records a verified message for the protection accounting.
    pub fn note_verified(&mut self, signer: Option<u32>, view: u64) {
        *self.verified_per_key.entry((signer, view)).or_default() += 1;
    }

    /// Forgets verified counts of views below `view`.
    pub fn prune_below(&mut self, view: u64) {
        self.verified_per_key.retain(|(_, v), _| *v >= view);
    }

    /// Per entry: protected (among the first [`PROTECTED_PER_SIGNER_VIEW`] of
    /// its (claimed signer, view), counting verified ones first).
    fn protection(&self) -> Vec<bool> {
        let mut seen: HashMap<Key, usize> = HashMap::new();
        self.entries
            .iter()
            .map(|e| {
                let key = (e.signer, e.view);
                let rank = seen
                    .entry(key)
                    .or_insert_with(|| self.verified_per_key.get(&key).copied().unwrap_or(0));
                *rank += 1;
                *rank <= PROTECTED_PER_SIGNER_VIEW
            })
            .collect()
    }

    /// Evicts from the hop with the most entries: its oldest unprotected
    /// entry; else the protected entry whose (signer, view) has the most
    /// queued + verified messages, oldest first.
    fn evict_one(&mut self) -> Option<Pending<T>> {
        let hop = *self.per_hop.iter().max_by_key(|(_, n)| **n)?.0;
        let protection = self.protection();
        let mut best: Option<(usize, (bool, usize))> = None;
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.hop != hop {
                continue;
            }
            let key = (entry.signer, entry.view);
            let weight = self.queued_per_key.get(&key).copied().unwrap_or(0)
                + self.verified_per_key.get(&key).copied().unwrap_or(0);
            // Lower sorts first: unprotected before protected; then the
            // heaviest key; ties keep the oldest (first seen).
            let rank = (protection[index], usize::MAX - weight);
            if best.is_none_or(|(_, r)| rank < r) {
                best = Some((index, rank));
            }
        }
        self.remove_at(best?.0)
    }

    fn remove_at(&mut self, index: usize) -> Option<Pending<T>> {
        let entry = self.entries.remove(index)?;
        if let Some(n) = self.per_hop.get_mut(&entry.hop) {
            *n -= 1;
            if *n == 0 {
                self.per_hop.remove(&entry.hop);
            }
        }
        let key = (entry.signer, entry.view);
        if let Some(n) = self.queued_per_key.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                self.queued_per_key.remove(&key);
            }
        }
        Some(entry)
    }
}

/// Messages whose validator set is not known yet.
pub struct HoldTable<T> {
    entries: VecDeque<(Key, Pending<T>)>,
    per_key: HashMap<Key, usize>,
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

    fn release_key(&mut self, key: Key) {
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

    fn pending(hop: PeerId, signer: Option<u32>, view: u64, item: u32) -> Pending<u32> {
        Pending {
            hop,
            signer,
            view,
            arrived: Instant::now(),
            item,
        }
    }

    #[test]
    fn a_hop_over_its_in_flight_cap_loses_only_its_own_new_entries() {
        let mut queue = VerifyQueue::with_caps(2, 100);
        let (flooder, member) = (PeerId::random(), PeerId::random());
        let mut evicted = Vec::new();
        assert!(
            queue
                .push(pending(flooder, Some(1), 5, 0), &mut evicted)
                .is_ok()
        );
        assert!(
            queue
                .push(pending(flooder, Some(1), 5, 1), &mut evicted)
                .is_ok()
        );
        let (outcome, back) = queue
            .push(pending(flooder, Some(1), 5, 2), &mut evicted)
            .unwrap_err();
        assert_eq!((outcome, back.item), (PushOutcome::HopFull, 2));
        assert!(
            queue
                .push(pending(member, Some(2), 5, 3), &mut evicted)
                .is_ok()
        );
        assert_eq!(queue.len(), 3);
        assert!(evicted.is_empty());
    }

    /// Coordinator condition: a flood at the global cap that copies the
    /// index of an already verified validator must not evict the first
    /// messages of the other validators; all seven real votes get verified.
    #[test]
    fn a_flood_copying_a_verified_signer_index_keeps_every_real_vote() {
        const VIEW: u64 = 42;
        const REAL: u32 = 1_000_000;
        let mut queue = VerifyQueue::with_caps(64, 256);
        let mut evicted = Vec::new();
        // Validator 0's vote already verified in this view.
        queue.note_verified(Some(0), VIEW);
        let members: Vec<PeerId> = (0..7).map(|_| PeerId::random()).collect();
        // Real votes of validators 1..=6 arrive first, one per member hop.
        for v in 1..7u32 {
            queue
                .push(
                    pending(members[v as usize], Some(v), VIEW, REAL + v),
                    &mut evicted,
                )
                .unwrap();
        }
        // Sybil hops flood forgeries claiming validator 0, far past the cap.
        let sybils: Vec<PeerId> = (0..40).map(|_| PeerId::random()).collect();
        let mut n = 0;
        for _round in 0..64 {
            for sybil in &sybils {
                let _ = queue.push(pending(*sybil, Some(0), VIEW, n), &mut evicted);
                n += 1;
            }
        }
        // Validator 0's real vote arrives late, through a member.
        let _ = queue.push(pending(members[0], Some(0), VIEW, REAL), &mut evicted);
        assert!(queue.len() <= 256);
        assert!(!evicted.is_empty(), "the flood reached the cap");
        assert!(
            evicted.iter().all(|e| e.item < REAL),
            "no real vote evicted"
        );
        // Verification order: the real first messages come out first.
        let mut out = Vec::new();
        while let Some(e) = queue.pop() {
            out.push(e.item);
        }
        let real: Vec<u32> = out.iter().copied().filter(|i| *i >= REAL).collect();
        assert_eq!(real.len(), 7, "all seven real votes still queued");
        assert!(
            out[..6].iter().all(|i| *i > REAL),
            "the six not-yet-heard validators are verified first: {:?}",
            &out[..8]
        );
    }

    #[test]
    fn protection_is_bounded_per_signer_and_view() {
        let mut queue = VerifyQueue::with_caps(1000, 1000);
        let hop = PeerId::random();
        let mut evicted = Vec::new();
        for i in 0..10 {
            queue
                .push(pending(hop, Some(3), 7, i), &mut evicted)
                .unwrap();
        }
        let protected = queue.protection().iter().filter(|p| **p).count();
        assert_eq!(protected, PROTECTED_PER_SIGNER_VIEW);
        queue.note_verified(Some(3), 7);
        let protected = queue.protection().iter().filter(|p| **p).count();
        assert_eq!(protected, PROTECTED_PER_SIGNER_VIEW - 1);
    }

    #[test]
    fn holds_are_bounded_per_signer_epoch_in_total_and_in_time() {
        let mut held = HoldTable::default();
        let hop = PeerId::random();
        for i in 0..HELD_PER_SIGNER_EPOCH as u32 {
            held.hold(9, pending(hop, Some(1), 1800, i)).unwrap();
        }
        assert!(held.hold(9, pending(hop, Some(1), 1801, 99)).is_err());
        assert!(held.hold(9, pending(hop, Some(2), 1801, 99)).is_ok());
        assert!(held.hold(10, pending(hop, Some(1), 2001, 99)).is_ok());
        assert_eq!(held.expire(Instant::now()), 0);
        assert_eq!(
            held.expire(Instant::now() + HELD_MAX_AGE),
            HELD_PER_SIGNER_EPOCH + 2
        );
        assert!(held.is_empty());
        assert!(held.hold(9, pending(hop, Some(1), 1800, 0)).is_ok());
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
}
