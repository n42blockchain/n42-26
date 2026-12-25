//! Checks of H2 consensus messages before they are passed on or handed to the
//! engine (Profile 1).
//!
//! gossipsub notes a message id as seen before the application's verdict and
//! never forgets it early, so a message that was let in and then dropped is
//! lost: an honest copy of the same bytes is not given to us again. Hence:
//!
//! - Nothing that was let in is dropped unchecked. Memory is bounded by
//!   refusing a DELIVERING peer below gossipsub (its blacklist, which acts
//!   before the id is noted): for good for a stranger, until its queue is half
//!   empty for a configured member. Blocks have bounds of their own and give
//!   way instead (`service/block_topic.rs`): they are also had by hash.
//! - The order of the checks: what is already counted ([`Counted`]), the
//!   sender's signature, the certificates that belong to the message. Nothing
//!   that is given once (a place, a repeat, a limit of the member named) is
//!   used up by a message whose signature does not hold.
//! - Failed checks are charged to the delivering peer ([`Budget`]), never to
//!   the member the message names.
//!
//! The HighTC beside a vote or a Timeout belongs to nobody (it is not signed)
//! and the engine does not use it: it is not checked, and the message is
//! passed on once, whatever stands there. With one that is no certificate by
//! form it is used without the HighTC and goes no further.

use crate::h2_v4::H2V4Envelope;
use crate::h2_wire::{H2HighTc, H2Message, H2QuorumCertificate, H2Timeout, H2Vote};
use alloy_primitives::{B256, keccak256};
use libp2p::PeerId;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How often one unchanged Timeout may be passed on again. That goes by
/// `/rpc/consensus_msg/1`: in a stall nothing but the same Timeouts is said,
/// and gossipsub publishes no bytes a second time before another message has
/// made it forget the first.
pub const TIMEOUT_REPEAT: Duration = Duration::from_secs(30);
/// Copies of one Timeout or NewView that go on by a topic, each with a higher
/// certificate than those before.
pub const RISING_COPIES: usize = 3;
/// What was handed up may be lost before the engine used it (a full buffer, a
/// throttle), and senders repeat for that reason: the same content is handed
/// up again, at most this often. Shorter than any client's pause between two
/// repeats, half a base timeout or more.
pub const HAND_UP_AGAIN: Duration = Duration::from_secs(4);
/// Repeats of views this far below the engine's are still handed up.
const AGAIN_VIEWS_BACK: u64 = 2;
/// Copies of one proposal with different justify QCs that are kept, as many as
/// the engine keeps, and copies that go on by a topic.
const PROPOSAL_COPIES: usize = 4;
/// Views below the engine's whose counted messages are kept.
pub const COUNTED_VIEWS_BACK: u64 = 256;
/// Certificates of one signer beyond the engine's window are checked at most
/// this often.
pub const FAR_CHECK_EVERY: Duration = Duration::from_secs(1);

/// Outcome of the check of one message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    Good,
    /// The sender's signature fails, or the sender cannot be the sender.
    BadSender,
    /// The sender's signature holds, a certificate that belongs to the message
    /// does not. The member named is not at fault: its signature does not
    /// cover the certificate.
    BadCertificate,
    /// The member set of the message's view is not known.
    NotYet,
}

impl Checked {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::BadSender => "bad_sender",
            Self::BadCertificate => "bad_certificate",
            Self::NotYet => "not_yet",
        }
    }
}

/// The checks themselves, against a snapshot of the member sets. Runs on
/// worker threads.
pub trait MessageVerifier: Send + Sync + 'static {
    /// The sender's signature alone; `Good` for a kind without a sender.
    fn sender(&self, envelope: &H2V4Envelope) -> Checked;
    /// The certificates that belong to the message, after [`Self::sender`].
    fn certificates(&self, envelope: &H2V4Envelope) -> Checked;
}

/// The check of a block of the topic by its header alone.
pub trait BlockSealVerifier: Send + Sync + 'static {
    /// Whether `header` names the address of the leader of its own view as its
    /// beneficiary; `NotYet` when the member set of that view is not known.
    fn names_leader(&self, header: &n42_chainspec::profile1::Profile1Header) -> Checked;
    /// The seal of `header` against the leader of the view the header names, in
    /// the member set of that view; `NotYet` when that set is not known.
    fn block_seal(&self, header: &n42_chainspec::profile1::Profile1Header) -> Checked;
}

/// Where the engine stands, written by the orchestrator, read here.
#[derive(Debug, Default)]
pub struct EngineMarks {
    view: AtomicU64,
    lock: AtomicU64,
    /// One more than this node's validator index while its engine abstains.
    abstaining: AtomicU64,
    /// One more than this node's validator index while its engine looks for messages of
    /// its own key above [`Self::own_base`].
    own: AtomicU64,
    own_base: AtomicU64,
    own_new_view_base: AtomicU64,
    own_blocks: std::sync::OnceLock<std::sync::Arc<n42_consensus::OwnBlocks>>,
}

impl EngineMarks {
    pub fn set(&self, view: u64, lock: u64) {
        self.lock.store(lock, Ordering::Release);
        self.view.store(view, Ordering::Release);
    }

    pub fn view(&self) -> u64 {
        self.view.load(Ordering::Acquire)
    }

    pub fn lock(&self) -> u64 {
        self.lock.load(Ordering::Acquire)
    }

    /// Sets whether the engine abstains, as the validator with this index.
    pub fn set_abstaining(&self, index: Option<u32>) {
        let mark = index.map_or(0, |index| u64::from(index) + 1);
        self.abstaining.store(mark, Ordering::Release);
    }

    /// This node's validator index while its engine abstains.
    pub fn abstaining(&self) -> Option<u32> {
        let mark = self.abstaining.load(Ordering::Acquire);
        mark.checked_sub(1).and_then(|index| index.try_into().ok())
    }

    /// Sets whether the engine looks for messages of its own key, as the validator with
    /// this index. What lies at or below `base` it may have signed itself, a NewView at or
    /// below `new_view_base`.
    pub fn set_own(&self, index: Option<u32>, base: u64, new_view_base: u64) {
        self.own_new_view_base
            .store(new_view_base, Ordering::Release);
        self.own_base.store(base, Ordering::Release);
        let mark = index.map_or(0, |index| u64::from(index) + 1);
        self.own.store(mark, Ordering::Release);
    }

    /// The blocks that the engine signs for, shared with it. Once.
    pub fn set_own_blocks(&self, blocks: std::sync::Arc<n42_consensus::OwnBlocks>) {
        let _ = self.own_blocks.set(blocks);
    }

    /// What `message` signs for, if the engine signed for another block in that view, by
    /// the same kind, and `message` claims to be of its key.
    pub fn own_other_block(&self, message: &H2Message) -> Option<n42_consensus::OwnSigned> {
        use n42_consensus::OwnKind;
        let (signer, view, kind, block, signature) = match message {
            H2Message::Proposal(p) => (
                p.proposer,
                p.view,
                OwnKind::Proposal,
                p.block_hash,
                &p.signature,
            ),
            H2Message::Vote(v) => (v.voter, v.view, OwnKind::Vote, v.block_hash, &v.signature),
            H2Message::CommitVote(v) => (
                v.voter,
                v.view,
                OwnKind::CommitVote,
                v.block_hash,
                &v.signature,
            ),
            _ => return None,
        };
        if self.own().is_none_or(|(own, _)| own != signer) {
            return None;
        }
        self.own_blocks.get()?.other_than(view, kind, block)?;
        Some(n42_consensus::OwnSigned {
            view,
            kind,
            block,
            signature: signature.clone(),
        })
    }

    /// This node's validator index and the views above which a message of its key is new to
    /// the engine: the first for all kinds but a NewView, the second for a NewView. An
    /// engine that abstains wants every view.
    pub fn own(&self) -> Option<(u32, [u64; 2])> {
        if let Some(index) = self.abstaining() {
            return Some((index, [0; 2]));
        }
        let index = self.own.load(Ordering::Acquire).checked_sub(1)?;
        Some((
            index.try_into().ok()?,
            [&self.own_base, &self.own_new_view_base].map(|base| base.load(Ordering::Acquire)),
        ))
    }
}

/// How a message came: each road passes on (or not) for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Road {
    H2V4Topic,
    Gov5Topic,
    /// A direct stream: gossip has the first copy passed on.
    Direct,
    /// `/rpc/consensus_msg/1`, a Timeout: the same.
    Request,
}

impl Road {
    const fn topic(self) -> Option<usize> {
        match self {
            Self::H2V4Topic => Some(0),
            Self::Gov5Topic => Some(1),
            Self::Direct | Self::Request => None,
        }
    }
}

/// Whether the HighTC beside the message is no certificate by form.
const fn malformed(message: &H2Message) -> bool {
    match message {
        H2Message::Vote(H2Vote { high_tc, .. })
        | H2Message::CommitVote(H2Vote { high_tc, .. })
        | H2Message::Timeout(H2Timeout { high_tc, .. }) => {
            matches!(high_tc, H2HighTc::Malformed(_))
        }
        _ => false,
    }
}

/// The first void view of a certificate, vote or proposal in `message`, the TC beside a vote
/// or a Timeout included: such a message is refused as a whole
/// (`n42_consensus::void_views`).
pub fn void_view(message: &H2Message) -> Option<u64> {
    void_view_in(&n42_consensus::void_views::in_force()?, message)
}

fn void_view_in(range: &n42_consensus::void_views::VoidViews, message: &H2Message) -> Option<u64> {
    let beside = |tc: &H2HighTc| match tc {
        H2HighTc::Certificate(tc) => Some(tc.high_qc.view),
        H2HighTc::Absent | H2HighTc::Malformed(_) => None,
    };
    let views = match message {
        H2Message::Proposal(p) => [
            Some(p.view),
            Some(p.justify_qc.view),
            p.prepare_qc.as_ref().map(|qc| qc.view),
        ],
        H2Message::Vote(v) | H2Message::CommitVote(v) => [Some(v.view), beside(&v.high_tc), None],
        H2Message::PrepareQc(p) => [Some(p.view), Some(p.qc.view), None],
        H2Message::Timeout(t) => [Some(t.high_qc.view), beside(&t.high_tc), None],
        H2Message::NewView(n) => [Some(n.timeout_certificate.high_qc.view), None, None],
        H2Message::Decide(d) => [Some(d.view), Some(d.commit_qc.view), None],
    };
    (views.into_iter().flatten()).find(|view| range.covers(*view))
}

/// The signer an H2 message claims (`None` for certificate-only kinds).
pub const fn claimed_signer(message: &H2Message) -> Option<u32> {
    match message {
        H2Message::Proposal(p) => Some(p.proposer),
        H2Message::Vote(v) | H2Message::CommitVote(v) => Some(v.voter),
        H2Message::Timeout(t) => Some(t.sender),
        H2Message::NewView(n) => Some(n.leader),
        H2Message::PrepareQc(_) | H2Message::Decide(_) => None,
    }
}

/// The block a message is about; zero for a Timeout and a NewView.
const fn block_of(message: &H2Message) -> B256 {
    match message {
        H2Message::Proposal(p) => p.block_hash,
        H2Message::Vote(v) | H2Message::CommitVote(v) => v.block_hash,
        H2Message::PrepareQc(p) => p.block_hash,
        H2Message::Decide(d) => d.block_hash,
        H2Message::Timeout(_) | H2Message::NewView(_) => B256::ZERO,
    }
}

/// The certificates that belong to the message but that its signature does not
/// cover: two messages of one signer, view and block differ in nothing else
/// that matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Carried {
    /// View and block of the justify QC, or of the high QC.
    justify: (u64, B256),
    /// View of the PrepareQC beside a proposal.
    prepare: u64,
}

fn carried(message: &H2Message) -> Carried {
    let of = |qc: &H2QuorumCertificate| (qc.view, qc.block_hash);
    let (justify, prepare) = match message {
        H2Message::Proposal(p) => (
            of(&p.justify_qc),
            p.prepare_qc.as_ref().map_or(0, |qc| qc.view),
        ),
        H2Message::Timeout(t) => (of(&t.high_qc), 0),
        H2Message::NewView(n) => (of(&n.timeout_certificate.high_qc), 0),
        H2Message::Vote(_)
        | H2Message::CommitVote(_)
        | H2Message::PrepareQc(_)
        | H2Message::Decide(_) => ((0, B256::ZERO), 0),
    };
    Carried { justify, prepare }
}

/// The view a message can lift the lock to; one more for a Decide, which has
/// something to say about the block of the lock too.
fn certificate_view(message: &H2Message) -> u64 {
    match message {
        H2Message::PrepareQc(p) => p.view,
        H2Message::Decide(d) => d.view.saturating_add(1),
        _ => {
            let carried = carried(message);
            carried.justify.0.max(carried.prepare)
        }
    }
}

/// The highest view that a certificate of the message leads to, if it holds. A
/// NewView names the view its TC leads to; the check of the TC compares them.
pub fn leads_to(message: &H2Message) -> u64 {
    let view = match message {
        H2Message::Vote(_) | H2Message::CommitVote(_) => return 0,
        H2Message::PrepareQc(p) => p.view,
        H2Message::Decide(d) => d.view,
        H2Message::NewView(n) => {
            return n.view.max(carried(message).justify.0.saturating_add(1));
        }
        H2Message::Proposal(_) | H2Message::Timeout(_) => certificate_view(message),
    };
    view.saturating_add(1)
}

/// What the message says without the parts nobody signed and nobody uses: the
/// HighTC. Equal for two copies that differ in it alone.
pub fn content_id(message: &H2Message) -> B256 {
    let mut message = message.clone();
    match &mut message {
        H2Message::Vote(v) | H2Message::CommitVote(v) => v.high_tc = Default::default(),
        H2Message::Timeout(t) => t.high_tc = Default::default(),
        _ => {}
    }
    // A decoded message always encodes.
    crate::h2_wire::encode_message(&message).map_or(B256::ZERO, keccak256)
}

/// What to do with a good message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct After {
    pub hand_up: bool,
    /// By gossip, the first time.
    pub pass_on: bool,
    /// By request: a repeated Timeout whose pause is over.
    pub pass_on_again: bool,
}

/// What to do with a message before any check of a signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Before {
    /// Needs no check: its content was checked and is good, or it can add
    /// nothing to what is counted.
    Known(After),
    Check,
}

/// Where the engine stands.
#[derive(Clone, Copy, Debug)]
pub struct Engine {
    pub view: u64,
    pub lock: u64,
}

/// The message as it is said again: a Timeout or NewView without the HighTC.
fn to_say_again(message: &H2Message) -> Option<H2Message> {
    let mut message = message.clone();
    match &mut message {
        H2Message::Timeout(timeout) => timeout.high_tc = H2HighTc::Absent,
        H2Message::NewView(_) => {}
        _ => return None,
    }
    Some(message)
}

/// One good content of a message that the engine got.
#[derive(Debug)]
struct Kept {
    /// A Timeout or NewView, without the HighTC that nobody checked.
    message: Option<H2Message>,
    content: B256,
    carried: Carried,
    handed_up: Instant,
}

/// What went on by one topic. Apart from what the engine got: a copy that
/// stayed here must not keep another one from going on.
#[derive(Debug, Default)]
struct Went {
    copies: Vec<(B256, Carried)>,
    /// The second block of a double signature.
    second_block: bool,
}

#[derive(Debug)]
struct Entry {
    block: B256,
    /// One content; for a proposal one for each justify QC.
    kept: Vec<Kept>,
    /// This node's lock when the first copy came. A copy of a proposal may
    /// raise the lock itself; the leader's own is measured by the older one.
    lock: u64,
    /// When the message was first counted, or last passed on by request.
    passed_again: Instant,
    /// When a copy of a proposal that adds nothing was last handed up.
    others_handed_up: Instant,
    /// By topic.
    went: [Went; 2],
    /// A second block hash was handed up as evidence.
    second_block: bool,
}

impl Entry {
    fn new(block: B256, kept: Kept, lock: u64, now: Instant) -> Self {
        Self {
            block,
            kept: vec![kept],
            lock,
            passed_again: now,
            others_handed_up: now,
            went: Default::default(),
            second_block: false,
        }
    }

    /// The lock a copy must not lie below.
    fn floor(&self, message: &H2Message, lock: u64) -> u64 {
        match message {
            H2Message::Proposal(_) => lock.min(self.lock),
            _ => lock,
        }
    }

    /// Whether a good copy goes on by the topic of `road` now.
    fn goes(&self, message: &H2Message, road: Road, lock: u64) -> bool {
        let Some(went) = road.topic().map(|topic| &self.went[topic]) else {
            return false;
        };
        if malformed(message) {
            return false;
        }
        if self.block != block_of(message) {
            return !went.second_block;
        }
        if went.copies.is_empty() {
            // One goes on in any case, also below the lock; there it takes
            // none of the places.
            return true;
        }
        let (content, new) = (content_id(message), carried(message));
        if new.justify.0 < self.floor(message, lock)
            || went.copies.iter().any(|(c, _)| *c == content)
        {
            return false;
        }
        let copies = went.copies.iter().map(|(_, carried)| carried);
        let places = copies.clone().filter(|c| c.justify.0 >= self.lock).count();
        match message {
            H2Message::Proposal(_) => {
                let highest = copies
                    .filter(|c| c.justify == new.justify)
                    .map(|c| c.prepare)
                    .max();
                match highest {
                    None => places < PROPOSAL_COPIES,
                    // The last place is for another justify only.
                    Some(prepare) => new.prepare > prepare && places < PROPOSAL_COPIES - 1,
                }
            }
            _ => places < RISING_COPIES && copies.map(|c| c.justify.0).max() < Some(new.justify.0),
        }
    }

    /// [`Self::goes`], and notes it.
    fn pass(&mut self, message: &H2Message, road: Road, lock: u64) -> bool {
        let goes = self.goes(message, road, lock);
        if goes && let Some(topic) = road.topic() {
            let went = &mut self.went[topic];
            if self.block != block_of(message) {
                went.second_block = true;
            } else {
                went.copies.push((content_id(message), carried(message)));
            }
        }
        goes
    }

    /// Whether these certificates add something to what was handed up.
    fn adds(&self, message: &H2Message, new: Carried, lock: u64) -> bool {
        if new.justify.0 < self.floor(message, lock) {
            return false;
        }
        if !matches!(message, H2Message::Proposal(_)) {
            return self
                .kept
                .iter()
                .all(|k| new.justify.0 > k.carried.justify.0);
        }
        // The engine can vote only on the copy whose justify is the parent's,
        // so another justify is another message, whatever stands beside it.
        if let Some(same) = self.kept.iter().find(|k| k.carried.justify == new.justify) {
            return new.prepare > same.carried.prepare;
        }
        self.kept.len() < PROPOSAL_COPIES
            || self
                .kept
                .iter()
                .any(|k| new.justify.0 > k.carried.justify.0)
    }

    /// Keeps a content that [`Self::adds`].
    fn keep(&mut self, message: &H2Message, new: Kept) {
        let place = if matches!(message, H2Message::Proposal(_)) {
            let same = |k: &Kept| k.carried.justify == new.carried.justify;
            self.kept.iter().position(same).or_else(|| {
                (0..self.kept.len())
                    .min_by_key(|at| self.kept[*at].carried.justify.0)
                    .filter(|_| self.kept.len() >= PROPOSAL_COPIES)
            })
        } else {
            Some(0)
        };
        match place {
            Some(at) => self.kept[at] = new,
            None => self.kept.push(new),
        }
    }

    /// Whether a repeated Timeout goes on by request now; notes that it does.
    /// Its signature covers the view alone, so any copy of it can be the one
    /// that comes in time. What goes on is the best one: [`Counted::better`].
    fn pass_again(&mut self, message: &H2Message, engine: Engine, now: Instant) -> bool {
        let due = matches!(message, H2Message::Timeout(t) if t.view >= engine.view)
            && now.duration_since(self.passed_again) >= TIMEOUT_REPEAT;
        if due {
            self.passed_again = now;
        }
        due
    }

    /// When the engine last got something of this message.
    fn handed_up(&self) -> Instant {
        let kept = self.kept.iter().map(|kept| kept.handed_up);
        kept.fold(self.others_handed_up, Instant::max)
    }
}

/// Messages whose checks all held, by (view, kind, signer). Only checked
/// messages get in, so nothing here is written or pruned by a forged one.
#[derive(Debug, Default)]
pub struct Counted {
    views: BTreeMap<u64, HashMap<(u8, Option<u32>), Entry>>,
    /// The highest view of a counted Timeout, by signer.
    timeouts: HashMap<u32, u64>,
}

impl Counted {
    /// Whether a repeat of the message can still be of use to the engine. Of
    /// a view it has left, the Timeout of a member that is stuck there is: it
    /// is answered (ruling 52 (e)).
    fn repeats(&self, message: &H2Message, view: u64, engine: u64) -> bool {
        view.saturating_add(AGAIN_VIEWS_BACK) >= engine
            || matches!(message, H2Message::Timeout(t)
                if self.timeouts.get(&t.sender) == Some(&view))
    }

    /// Asked before the signature check; notes what it answers.
    pub fn before(
        &mut self,
        message: &H2Message,
        road: Road,
        engine: Engine,
        now: Instant,
    ) -> Before {
        let view = crate::gossipsub::profile1::h2_message_view(message);
        let nothing = Before::Known(After::default());
        if view < engine.view.saturating_sub(COUNTED_VIEWS_BACK)
            && certificate_view(message) <= engine.lock
        {
            // Of no use to the engine, and no longer counted: each repeat
            // would cost a check.
            return nothing;
        }
        let key = (message.kind() as u8, claimed_signer(message));
        let repeats = self.repeats(message, view, engine.view);
        let Some(entry) = self.views.get_mut(&view).and_then(|v| v.get_mut(&key)) else {
            return Before::Check;
        };
        if entry.block != block_of(message) {
            // A double signature: looked at once.
            return if entry.second_block && !entry.goes(message, road, engine.lock) {
                nothing
            } else {
                Before::Check
            };
        }
        let due = |at: Instant| repeats && now.duration_since(at) >= HAND_UP_AGAIN;
        let content = content_id(message);
        if let Some(at) = entry.kept.iter().position(|k| k.content == content) {
            let pass_on_again = entry.pass_again(message, engine, now);
            let hand_up = due(entry.kept[at].handed_up);
            if hand_up {
                entry.kept[at].handed_up = now;
            }
            return Before::Known(After {
                hand_up,
                pass_on: entry.pass(message, road, engine.lock),
                pass_on_again,
            });
        }
        if entry.goes(message, road, engine.lock)
            || entry.adds(message, carried(message), engine.lock)
            || due(entry.handed_up())
        {
            Before::Check
        } else {
            nothing
        }
    }

    /// Counts a message whose checks all hold.
    pub fn after(
        &mut self,
        message: &H2Message,
        road: Road,
        engine: Engine,
        now: Instant,
    ) -> After {
        let view = crate::gossipsub::profile1::h2_message_view(message);
        let key = (message.kind() as u8, claimed_signer(message));
        if let H2Message::Timeout(t) = message {
            let highest = self.timeouts.entry(t.sender).or_default();
            *highest = view.max(*highest);
        }
        let repeats = self.repeats(message, view, engine.view);
        let block = block_of(message);
        let one = !matches!(message, H2Message::Proposal(_));
        let new = Kept {
            message: to_say_again(message),
            content: content_id(message),
            carried: carried(message),
            handed_up: now,
        };
        let entries = self.views.entry(view).or_default();
        let Some(entry) = entries.get_mut(&key) else {
            let entry = entries
                .entry(key)
                .or_insert(Entry::new(block, new, engine.lock, now));
            return After {
                hand_up: true,
                pass_on: entry.pass(message, road, engine.lock),
                pass_on_again: false,
            };
        };
        if entry.block != block {
            return After {
                hand_up: !std::mem::replace(&mut entry.second_block, true),
                pass_on: entry.pass(message, road, engine.lock),
                pass_on_again: false,
            };
        }
        let mut pass_on_again = false;
        let hand_up = if entry.kept.iter().any(|k| k.content == new.content) {
            // Two copies were checked at the same time.
            false
        } else if entry.adds(message, new.carried, engine.lock) {
            entry.keep(message, new);
            pass_on_again = entry.pass_again(message, engine, now);
            true
        } else {
            pass_on_again = entry.pass_again(message, engine, now);
            // Adds nothing, but the engine may have lost the one that was
            // counted.
            let due = repeats && now.duration_since(entry.handed_up()) >= HAND_UP_AGAIN;
            if due {
                if one {
                    // In its place the best one goes up: [`Self::better`].
                    for kept in &mut entry.kept {
                        kept.handed_up = now;
                    }
                } else {
                    // The kept ones, the leader's among them, keep their turn.
                    entry.others_handed_up = now;
                }
            }
            // Below the lock, but higher than the kept one: from now on this
            // is the best copy.
            if new.message.is_some()
                && let Some(kept) = entry.kept.first_mut()
                && new.carried.justify.0 > kept.carried.justify.0
            {
                let handed_up = kept.handed_up;
                *kept = Kept { handed_up, ..new };
            }
            due
        };
        After {
            hand_up,
            pass_on: entry.pass(message, road, engine.lock),
            pass_on_again,
        }
    }

    /// The kept copy of a repeated Timeout or NewView, if it isn't `message`
    /// itself. It is the best one: none that was checked here has a higher
    /// certificate. So whoever says a low
    /// copy at the right moment only has the best one said again.
    pub fn better(&self, message: &H2Message) -> Option<H2Message> {
        let view = crate::gossipsub::profile1::h2_message_view(message);
        let key = (message.kind() as u8, claimed_signer(message));
        let entry = self.views.get(&view)?.get(&key)?;
        let kept = entry.kept.first()?;
        (entry.block == block_of(message) && kept.content != content_id(message))
            .then(|| kept.message.clone())
            .flatten()
    }

    /// Takes back that `message` was passed on: gossip no longer had it.
    pub fn not_passed_on(&mut self, message: &H2Message, road: Road) {
        let view = crate::gossipsub::profile1::h2_message_view(message);
        let key = (message.kind() as u8, claimed_signer(message));
        let (Some(topic), Some(entry)) = (
            road.topic(),
            self.views.get_mut(&view).and_then(|v| v.get_mut(&key)),
        ) else {
            return;
        };
        let went = &mut entry.went[topic];
        if entry.block != block_of(message) {
            went.second_block = false;
        } else {
            let content = content_id(message);
            went.copies.retain(|(c, _)| *c != content);
        }
    }

    /// Forgets views the engine has long left.
    pub fn prune(&mut self, engine_view: u64) {
        let keep = engine_view.saturating_sub(COUNTED_VIEWS_BACK);
        if self.views.first_key_value().is_some_and(|(v, _)| *v < keep) {
            self.views = self.views.split_off(&keep);
        }
    }

    pub fn len(&self) -> usize {
        self.views.values().map(HashMap::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }
}

/// Failed checks per delivering peer: a bucket that refills with time.
#[derive(Debug)]
pub struct Budget {
    burst: f64,
    per_second: f64,
    peers: HashMap<PeerId, (f64, Instant)>,
}

/// Peers a [`Budget`] remembers; a full bucket is forgotten first.
const BUDGET_PEERS: usize = 4096;

impl Budget {
    pub fn new(burst: u32, per_second: f64) -> Self {
        Self {
            burst: f64::from(burst),
            per_second,
            peers: HashMap::new(),
        }
    }

    fn level(&self, peer: &PeerId, now: Instant) -> f64 {
        self.peers.get(peer).map_or(self.burst, |(level, at)| {
            (level + now.duration_since(*at).as_secs_f64() * self.per_second).min(self.burst)
        })
    }

    /// Charges one failed check.
    pub fn fail(&mut self, peer: PeerId, now: Instant) {
        if self.peers.len() >= BUDGET_PEERS && !self.peers.contains_key(&peer) {
            let full: Vec<_> = self
                .peers
                .keys()
                .filter(|p| self.level(p, now) >= self.burst)
                .copied()
                .collect();
            for peer in full {
                self.peers.remove(&peer);
            }
            if self.peers.len() >= BUDGET_PEERS
                && let Some(least) = self
                    .peers
                    .keys()
                    .max_by(|a, b| self.level(a, now).total_cmp(&self.level(b, now)))
                    .copied()
            {
                self.peers.remove(&least);
            }
        }
        let level = (self.level(&peer, now) - 1.0).max(-self.burst);
        self.peers.insert(peer, (level, now));
    }

    /// Whether the peer has used its budget up.
    pub fn spent(&self, peer: &PeerId, now: Instant) -> bool {
        self.level(peer, now) < 0.0
    }

    pub fn forget(&mut self, peer: &PeerId) {
        self.peers.remove(peer);
    }
}

/// Queue bounds.
#[derive(Clone, Copy, Debug)]
pub struct QueueCaps {
    /// A member with this many messages waiting is paused.
    pub member: usize,
    /// A stranger with this many messages waiting is cut.
    pub stranger: usize,
    /// All strangers together; above it each one that sends more is cut.
    pub strangers: usize,
}

impl Default for QueueCaps {
    fn default() -> Self {
        Self {
            // Three full ones are checked in about 0.3 s, twice that while
            // blocks take workers, which bounds how long a true message can
            // wait behind false ones of its peer.
            member: 256,
            stranger: 64,
            strangers: 256,
        }
    }
}

/// While peers over their budget and others wait, one message in this many is
/// from the former.
const LAST_EVERY: u8 = 4;

/// What the caller does with the delivering peer after a push.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Queued,
    /// Refuse the peer below gossipsub until [`PeerQueues::resumed`] names it.
    Pause,
    /// Refuse the peer for good and disconnect it.
    Cut,
}

/// One queue per delivering peer, served in turn, so that a peer's backlog
/// delays only itself. A peer over its budget comes after the others, but one
/// message in [`LAST_EVERY`] is from such peers, in turn: the first copy of a real message, whose id
/// gossip has noted, may be among what it left, and must not wait for ever.
///
/// A message may be `urgent`: it comes before the others of its peer, and the peer before
/// the others. It takes one of the peer's places like any other.
#[derive(Debug)]
pub struct PeerQueues<T> {
    /// Messages of others served while a peer over its budget waited.
    since_last: u8,
    caps: QueueCaps,
    queues: HashMap<PeerId, Waiting<T>>,
    turn: VecDeque<PeerId>,
    strangers: usize,
    paused: HashSet<PeerId>,
    resumed: Vec<PeerId>,
}

#[derive(Debug)]
struct Waiting<T> {
    member: bool,
    urgent: VecDeque<T>,
    others: VecDeque<T>,
}

impl<T> Waiting<T> {
    fn len(&self) -> usize {
        self.urgent.len() + self.others.len()
    }
}

impl<T> PeerQueues<T> {
    pub fn new(caps: QueueCaps) -> Self {
        Self {
            since_last: 0,
            caps,
            queues: HashMap::new(),
            turn: VecDeque::new(),
            strangers: 0,
            paused: HashSet::new(),
            resumed: Vec::new(),
        }
    }

    pub const fn caps(&self) -> QueueCaps {
        self.caps
    }

    pub fn len(&self) -> usize {
        self.queues.values().map(Waiting::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.queues.is_empty()
    }

    pub fn paused(&self) -> usize {
        self.paused.len()
    }

    pub fn is_paused(&self, peer: &PeerId) -> bool {
        self.paused.contains(peer)
    }

    /// Queues `item`, always, and says what to do with the peer. What a cut
    /// peer left is still served: among it may be the first copy of a real
    /// message, whose id gossip has noted.
    pub fn push(&mut self, peer: PeerId, member: bool, item: T, urgent: bool) -> Admit {
        let queue = self.queues.entry(peer).or_insert_with(|| {
            self.turn.push_back(peer);
            Waiting {
                member,
                urgent: VecDeque::new(),
                others: VecDeque::new(),
            }
        });
        match urgent {
            true => queue.urgent.push_back(item),
            false => queue.others.push_back(item),
        }
        let waiting = queue.len();
        if member {
            return if waiting >= self.caps.member && self.paused.insert(peer) {
                Admit::Pause
            } else {
                Admit::Queued
            };
        }
        self.strangers += 1;
        if waiting >= self.caps.stranger || self.strangers >= self.caps.strangers {
            Admit::Cut
        } else {
            Admit::Queued
        }
    }

    /// The next message: in turn over the peers that are not `last`, and over
    /// those when no other waits or their turn has come.
    pub fn pop(&mut self, last: impl Fn(&PeerId) -> bool) -> Option<(PeerId, bool, T)> {
        let urgent = |peer: &PeerId| self.queues.get(peer).is_some_and(|q| !q.urgent.is_empty());
        let mut in_turn = self.turn.iter();
        let first = in_turn
            .position(|peer| !last(peer) && urgent(peer))
            .or_else(|| self.turn.iter().position(|peer| !last(peer)));
        let spent = self.turn.iter().position(last);
        let at = match (first, spent) {
            (Some(_), Some(spent)) if self.since_last + 1 >= LAST_EVERY => spent,
            (Some(first), _) => first,
            (None, spent) => spent?,
        };
        self.since_last = if spent.is_none() || spent == Some(at) {
            0
        } else {
            self.since_last + 1
        };
        let peer = self.turn.remove(at)?;
        let queue = self.queues.get_mut(&peer)?;
        let member = queue.member;
        let item = queue
            .urgent
            .pop_front()
            .or_else(|| queue.others.pop_front())?;
        let left = queue.len();
        if left == 0 {
            self.queues.remove(&peer);
        } else {
            self.turn.push_back(peer);
        }
        if !member {
            self.strangers -= 1;
        }
        if left <= self.caps.member / 2 && self.paused.remove(&peer) {
            self.resumed.push(peer);
        }
        Some((peer, member, item))
    }

    /// Peers whose pause ended since the last call.
    pub fn resumed(&mut self) -> Vec<PeerId> {
        std::mem::take(&mut self.resumed)
    }

    /// Urgent messages that wait.
    #[cfg(test)]
    pub(crate) fn urgent(&self) -> usize {
        self.queues.values().map(|queue| queue.urgent.len()).sum()
    }

    /// Messages of `peer` that wait.
    pub fn waiting(&self, peer: &PeerId) -> usize {
        self.queues.get(peer).map_or(0, Waiting::len)
    }
}

/// Messages a signer may have waiting in [`Far`], in all and from one
/// deliverer.
const FAR_PER_SIGNER: usize = 8;
const FAR_PER_PEER: usize = 4;

/// Messages of views beyond the engine's window: a member that has fallen
/// behind gets exactly such from honest ones, and their certificates can move
/// its view. Only messages whose sender's signature holds get here; that says
/// nothing of the certificates, so one that fails there takes no turn from the
/// next. After a good one the signer waits for [`FAR_CHECK_EVERY`].
#[derive(Debug)]
pub struct Far<T> {
    signers: HashMap<u32, FarSigner<T>>,
}

#[derive(Debug)]
struct FarSigner<T> {
    waiting: Vec<(u64, PeerId, T)>,
    good_at: Option<Instant>,
    checking: bool,
}

impl<T> Default for Far<T> {
    fn default() -> Self {
        Self {
            signers: HashMap::new(),
        }
    }
}

impl<T> Far<T> {
    /// Keeps `item`; returns the one that has no place, the lowest view first
    /// and of equal ones the last that came.
    pub fn wait(&mut self, signer: u32, peer: PeerId, view: u64, item: T) -> Option<T> {
        let place = self.signers.entry(signer).or_insert(FarSigner {
            waiting: Vec::new(),
            good_at: None,
            checking: false,
        });
        place.waiting.push((view, peer, item));
        let of_peer = place.waiting.iter().filter(|(_, p, _)| *p == peer).count();
        let one = of_peer > FAR_PER_PEER;
        if !one && place.waiting.len() <= FAR_PER_SIGNER {
            return None;
        }
        let at = (0..place.waiting.len())
            .rev()
            .filter(|at| !one || place.waiting[*at].1 == peer)
            .min_by_key(|at| place.waiting[*at].0)?;
        Some(place.waiting.remove(at).2)
    }

    /// The highest message of a signer whose turn it is. [`Self::finished`]
    /// must follow.
    pub fn next(&mut self, now: Instant) -> Option<T> {
        let place = self.signers.values_mut().find(|place| {
            !place.checking
                && !place.waiting.is_empty()
                && place
                    .good_at
                    .is_none_or(|at| now.duration_since(at) >= FAR_CHECK_EVERY)
        })?;
        let highest = place.waiting.iter().map(|(view, ..)| *view).max()?;
        let at = place
            .waiting
            .iter()
            .position(|(view, ..)| *view == highest)?;
        place.checking = true;
        Some(place.waiting.remove(at).2)
    }

    /// The certificates of the signer's message of `view` were checked.
    pub fn finished(&mut self, signer: u32, view: u64, good: bool, now: Instant) {
        if let Some(place) = self.signers.get_mut(&signer) {
            place.checking = false;
            if good {
                place.good_at = Some(now);
                place.waiting.retain(|(waiting, ..)| *waiting > view);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::h2_wire::{H2HighTc, H2Proposal, H2Timeout, H2Vote};

    fn signature() -> n42_primitives::BlsSignature {
        n42_primitives::BlsSecretKey::key_gen(&[7; 32])
            .unwrap()
            .sign(b"any")
    }

    fn qc(view: u64) -> H2QuorumCertificate {
        H2QuorumCertificate {
            view,
            block_hash: B256::with_last_byte(view as u8),
            aggregate_signature: vec![1; 96],
            signers_bitmap: vec![4, 0, 0x0f],
        }
    }

    fn vote(block: u8, high_tc: H2HighTc) -> H2Message {
        H2Message::Vote(H2Vote {
            view: 10,
            block_hash: B256::repeat_byte(block),
            voter: 1,
            signature: signature(),
            high_tc,
        })
    }

    fn timeout(high: u64) -> H2Message {
        H2Message::Timeout(H2Timeout {
            view: 10,
            high_qc: qc(high),
            sender: 1,
            signature: signature(),
            high_tc: H2HighTc::Absent,
        })
    }

    /// Every message with each certificate in it once at `cert`; its own view is `view`. A
    /// new kind of message does not compile in [`void_view`] before it has its line there.
    pub(crate) fn roads(view: u64, cert: u64) -> Vec<(&'static str, H2Message)> {
        use crate::h2_wire::{H2Decide, H2NewView, H2PrepareQc, H2TimeoutCertificate};
        const L: u64 = n42_consensus::void_views::TEST_RANGE.after;
        let block_hash = B256::with_last_byte(cert as u8);
        let tc = |high: u64| H2TimeoutCertificate {
            view: view - 1,
            aggregate_signature: vec![1; 96],
            signers_bitmap: vec![4, 0, 0x0f],
            high_qc: qc(high),
        };
        let proposal = |justify: u64, prepare: Option<u64>| {
            H2Message::Proposal(H2Proposal {
                view,
                block_hash,
                justify_qc: qc(justify),
                proposer: 1,
                signature: signature(),
                prepare_qc: prepare.map(qc),
                tx_root_hash: B256::ZERO,
            })
        };
        let voted = |view, high_tc| H2Vote {
            view,
            block_hash,
            voter: 1,
            signature: signature(),
            high_tc,
        };
        let timed_out = |high: u64, high_tc| {
            H2Message::Timeout(H2Timeout {
                view,
                high_qc: qc(high),
                sender: 1,
                signature: signature(),
                high_tc,
            })
        };
        let beside = || H2HighTc::Certificate(tc(cert));
        vec![
            ("proposal, justify QC", proposal(cert, None)),
            ("proposal, prepare QC", proposal(L, Some(cert))),
            ("vote", H2Message::Vote(voted(cert, H2HighTc::Absent))),
            ("vote, TC beside", H2Message::Vote(voted(view, beside()))),
            (
                "commit vote",
                H2Message::CommitVote(voted(cert, H2HighTc::Absent)),
            ),
            (
                "commit vote, TC beside",
                H2Message::CommitVote(voted(view, beside())),
            ),
            (
                "prepare QC",
                H2Message::PrepareQc(H2PrepareQc {
                    view: cert,
                    block_hash,
                    qc: qc(cert),
                }),
            ),
            ("timeout", timed_out(cert, H2HighTc::Absent)),
            ("timeout, TC beside", timed_out(L, beside())),
            (
                "new view",
                H2Message::NewView(H2NewView {
                    view,
                    timeout_certificate: tc(cert),
                    leader: 1,
                    signature: signature(),
                }),
            ),
            (
                "decide",
                H2Message::Decide(H2Decide {
                    view: cert,
                    block_hash,
                    commit_qc: qc(cert),
                }),
            ),
        ]
    }

    /// The cases that the clients share.
    #[test]
    fn the_shared_void_view_cases_hold() {
        use crate::h2_wire::{H2Decide, H2NewView, H2PrepareQc, H2TimeoutCertificate};
        use n42_consensus::void_views::VoidViews;
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/void_views_vectors.json"
        );
        let cases: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let texts = |kind: &str| {
            let list = cases["setting"][kind].as_array().unwrap();
            list.iter()
                .map(|text| text.as_str().unwrap())
                .collect::<Vec<_>>()
        };
        let (good, bad) = (texts("good"), texts("bad"));
        assert_eq!((good.len(), bad.len()), (3, 16));
        for text in &good {
            assert_eq!(text.parse::<VoidViews>().unwrap().to_string(), *text);
        }
        for text in bad {
            assert!(text.parse::<VoidViews>().is_err(), "{text:?}");
        }
        let range: VoidViews = good[0].parse().unwrap();
        for case in cases["views"].as_array().unwrap() {
            let void = case["void"].as_bool().unwrap();
            assert_eq!(range.covers(case["view"].as_u64().unwrap()), void, "{case}");
        }
        let messages = cases["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 44);
        let block_hash = B256::repeat_byte(1);
        for case in messages {
            let at = |name: &str| case[name].as_u64();
            let view = at("view").unwrap();
            let tc = || {
                at("tc").map(|of| H2TimeoutCertificate {
                    view: of,
                    aggregate_signature: vec![1; 96],
                    signers_bitmap: vec![4, 0, 0x0f],
                    high_qc: qc(at("tc_high_qc").unwrap()),
                })
            };
            let voted = || H2Vote {
                view,
                block_hash,
                voter: 1,
                signature: signature(),
                high_tc: tc().map_or(H2HighTc::Absent, H2HighTc::Certificate),
            };
            let message = match case["kind"].as_str().unwrap() {
                "proposal" => H2Message::Proposal(H2Proposal {
                    view,
                    block_hash,
                    justify_qc: qc(at("justify").unwrap()),
                    proposer: 1,
                    signature: signature(),
                    prepare_qc: None,
                    tx_root_hash: B256::ZERO,
                }),
                "vote" => H2Message::Vote(voted()),
                "commit_vote" => H2Message::CommitVote(voted()),
                "prepare_qc" => H2Message::PrepareQc(H2PrepareQc {
                    view,
                    block_hash,
                    qc: qc(at("qc").unwrap()),
                }),
                "decide" => H2Message::Decide(H2Decide {
                    view,
                    block_hash,
                    commit_qc: qc(at("qc").unwrap()),
                }),
                "timeout" => H2Message::Timeout(H2Timeout {
                    view,
                    high_qc: qc(at("high_qc").unwrap()),
                    sender: 1,
                    signature: signature(),
                    high_tc: H2HighTc::Absent,
                }),
                "new_view" => H2Message::NewView(H2NewView {
                    view,
                    timeout_certificate: tc().unwrap(),
                    leader: 1,
                    signature: signature(),
                }),
                other => panic!("no such kind: {other}"),
            };
            let refused = void_view_in(&range, &message).is_some();
            assert_eq!(refused, case["refused"].as_bool().unwrap(), "{case}");
        }
    }

    #[test]
    fn a_void_certificate_is_seen_in_every_message() {
        let range = n42_consensus::void_views::TEST_RANGE;
        n42_consensus::void_views::set(range).unwrap();
        let (l, f) = (range.after, range.through);
        for (cert, void) in [(l, false), (l + 1, true), (f, true), (f + 1, false)] {
            for (road, message) in roads(f + 8, cert) {
                let expected = void.then_some(cert);
                assert_eq!(
                    void_view(&message),
                    expected,
                    "{road}, certificate of {cert}"
                );
            }
        }
        // Messages of a void view itself: only those that make a certificate for a block.
        for (road, message) in roads(f, l) {
            let refused = road.starts_with("proposal") || road.ends_with("vote, TC beside");
            assert_eq!(
                void_view(&message).is_some(),
                refused,
                "{road} of a void view"
            );
        }
    }

    const fn known(hand_up: bool, pass_on: bool) -> Before {
        Before::Known(After {
            hand_up,
            pass_on,
            pass_on_again: false,
        })
    }
    const NOTHING: Before = known(false, false);
    const PASS: Before = known(false, true);
    const UP: After = After {
        hand_up: true,
        pass_on: true,
        pass_on_again: false,
    };
    /// The engine is in the messages' view, locked at 5.
    const AT: Engine = Engine { view: 10, lock: 5 };

    fn proposal(justify: u64, prepare: Option<u64>) -> H2Message {
        H2Message::Proposal(H2Proposal {
            view: 10,
            block_hash: B256::repeat_byte(1),
            justify_qc: qc(justify),
            proposer: 1,
            signature: signature(),
            prepare_qc: prepare.map(qc),
            tx_root_hash: B256::ZERO,
        })
    }

    /// Another HighTC makes no new message; the other topic gets its copy
    /// without a check, a direct stream nothing.
    #[test]
    fn a_vote_is_checked_once_whatever_its_high_tc() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        let (first, changed) = (
            vote(1, H2HighTc::Absent),
            vote(1, H2HighTc::Malformed(vec![9])),
        );
        assert_eq!(
            counted.before(&first, Road::H2V4Topic, AT, now),
            Before::Check
        );
        assert_eq!(counted.after(&first, Road::H2V4Topic, AT, now), UP);
        assert_eq!(counted.before(&changed, Road::H2V4Topic, AT, now), NOTHING);
        assert_eq!(counted.before(&changed, Road::Direct, AT, now), NOTHING);
        assert_eq!(counted.before(&changed, Road::Gov5Topic, AT, now), NOTHING);
        assert_eq!(counted.before(&first, Road::Gov5Topic, AT, now), PASS);
        assert_eq!(counted.before(&first, Road::Gov5Topic, AT, now), NOTHING);
    }

    fn with_malformed(mut message: H2Message) -> H2Message {
        match &mut message {
            H2Message::Vote(H2Vote { high_tc, .. })
            | H2Message::Timeout(H2Timeout { high_tc, .. }) => {
                *high_tc = H2HighTc::Malformed(vec![9]);
            }
            _ => {}
        }
        message
    }

    /// As the service does: a check if one is asked for, all of them good.
    fn hear(counted: &mut Counted, message: &H2Message, road: Road, now: Instant) -> After {
        hear_at(counted, message, road, AT, now)
    }

    fn hear_at(
        counted: &mut Counted,
        message: &H2Message,
        road: Road,
        engine: Engine,
        now: Instant,
    ) -> After {
        match counted.before(message, road, engine, now) {
            Before::Known(after) => after,
            Before::Check => counted.after(message, road, engine, now),
        }
    }

    /// A copy with a higher true justify lifts this node's lock. The leader's
    /// own copy reaches the engine and goes on all the same (amendment 9).
    #[test]
    fn a_lock_lifted_by_an_altered_proposal_does_not_hide_the_leaders() {
        let lifted = Engine { lock: 8, ..AT };
        for first in [proposal(8, None), proposal(0, None)] {
            for topic in [Road::H2V4Topic, Road::Gov5Topic] {
                let (mut counted, now) = (Counted::default(), Instant::now());
                assert_eq!(hear(&mut counted, &first, topic, now), UP);
                let leaders = proposal(7, None);
                assert_eq!(hear_at(&mut counted, &leaders, topic, lifted, now), UP);
                // Below the lock of the first copy: nothing.
                let low = proposal(4, None);
                assert_eq!(counted.before(&low, topic, lifted, now), NOTHING);
            }
        }
    }

    /// A low copy at the right moment uses up no turn of the genuine one: what
    /// goes up and on in its place is the best copy.
    #[test]
    fn a_low_copy_has_the_best_one_said_again() {
        let (mut counted, mut now) = (Counted::default(), Instant::now());
        let (genuine, low) = (timeout(6), timeout(0));
        hear(&mut counted, &genuine, Road::H2V4Topic, now);
        assert!(counted.better(&genuine).is_none());
        now += TIMEOUT_REPEAT;
        let after = hear(&mut counted, &low, Road::Request, now);
        assert!(after.hand_up && after.pass_on_again);
        let better = counted.better(&low).unwrap();
        assert_eq!(content_id(&better), content_id(&genuine));
        // Also when both are below the lock, and the genuine one comes later.
        let (mut counted, mut now) = (Counted::default(), Instant::now());
        hear(&mut counted, &timeout(0), Road::H2V4Topic, now);
        for copy in [timeout(4), timeout(0), timeout(3)] {
            now += TIMEOUT_REPEAT;
            assert!(hear(&mut counted, &copy, Road::Request, now).pass_on_again);
            let said = counted.better(&copy).unwrap_or(copy);
            assert_eq!(content_id(&said), content_id(&timeout(4)));
        }
        // Of a proposal each copy has its own turn.
        let (mut counted, mut now) = (Counted::default(), Instant::now());
        let (genuine, low) = (proposal(6, None), proposal(0, None));
        hear(&mut counted, &genuine, Road::H2V4Topic, now);
        now += HAND_UP_AGAIN;
        assert!(hear(&mut counted, &low, Road::Direct, now).hand_up);
        assert!(!hear(&mut counted, &low, Road::Direct, now).hand_up);
        assert!(counted.better(&low).is_none());
        assert!(hear(&mut counted, &genuine, Road::Direct, now).hand_up);
    }

    /// What is kept to be said again has no HighTC, and of the other kinds
    /// nothing but a hash is kept: a stranger can put 4 KB beside each.
    #[test]
    fn no_unchecked_bytes_are_kept() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        let of_a_vote = with_malformed(vote(1, H2HighTc::Absent));
        hear(&mut counted, &of_a_vote, Road::Direct, now);
        hear(&mut counted, &proposal(6, None), Road::Direct, now);
        let contents = |c: &Counted| -> Vec<_> {
            let entries = c.views.values().flat_map(HashMap::values);
            let kept = entries.flat_map(|e| &e.kept);
            kept.map(|k| k.message.clone()).collect()
        };
        assert_eq!(contents(&counted), [None, None]);
        let mut counted = Counted::default();
        hear(&mut counted, &with_malformed(timeout(6)), Road::Direct, now);
        assert_eq!(contents(&counted), [Some(timeout(6))]);
    }

    /// Whatever altered good copies come first, by whatever road, the genuine
    /// one goes on, once by each topic.
    #[test]
    fn altered_copies_keep_no_genuine_one_back() {
        let new_view = |high| {
            H2Message::NewView(crate::h2_wire::H2NewView {
                view: 10,
                timeout_certificate: crate::h2_wire::H2TimeoutCertificate {
                    view: 9,
                    aggregate_signature: vec![1; 96],
                    signers_bitmap: vec![4, 0, 0x0f],
                    high_qc: qc(high),
                },
                leader: 1,
                signature: signature(),
            })
        };
        let absent = || vote(1, H2HighTc::Absent);
        let cases: Vec<(Vec<H2Message>, H2Message)> = vec![
            (vec![with_malformed(absent())], absent()),
            (vec![with_malformed(absent()); 3], absent()),
            // The certificate equals the lock, the usual case.
            (vec![timeout(0)], timeout(5)),
            (vec![new_view(0)], new_view(5)),
            (vec![with_malformed(timeout(9)), timeout(0)], timeout(6)),
            (vec![with_malformed(timeout(6)), timeout(6)], timeout(7)),
            (
                vec![timeout(0), timeout(1), timeout(2), timeout(3)],
                timeout(5),
            ),
            (vec![new_view(0), new_view(1), new_view(2)], new_view(6)),
            (
                (1..5).map(|j| proposal(j, None)).collect(),
                proposal(6, None),
            ),
            (
                (1..5).map(|p| proposal(8, Some(p))).collect(),
                proposal(6, None),
            ),
        ];
        let roads = [
            Road::H2V4Topic,
            Road::Gov5Topic,
            Road::Direct,
            Road::Request,
        ];
        for (altered, genuine) in &cases {
            for road in roads {
                // In a row, or all in check at the same time.
                for burst in [false, true] {
                    let (mut counted, now) = (Counted::default(), Instant::now());
                    for copy in altered {
                        if burst {
                            counted.after(copy, road, AT, now);
                        } else {
                            hear(&mut counted, copy, road, now);
                        }
                    }
                    for topic in [Road::H2V4Topic, Road::Gov5Topic] {
                        let case = format!("{altered:?} by {road:?}, burst {burst}");
                        assert!(hear(&mut counted, genuine, topic, now).pass_on, "{case}");
                        assert!(!hear(&mut counted, genuine, topic, now).pass_on, "{case}");
                        // Too late for gossip's cache: the next copy goes.
                        counted.not_passed_on(genuine, topic);
                        assert!(hear(&mut counted, genuine, topic, now).pass_on, "{case}");
                    }
                }
            }
        }
        // Copies that stayed here, of whatever certificate, are no measure.
        for (stayed, went, genuine) in [
            (vec![timeout(6), timeout(9)], timeout(0), timeout(6)),
            (
                (6..10).map(|j| proposal(j, None)).collect(),
                proposal(0, None),
                proposal(5, None),
            ),
        ] {
            let (mut counted, now) = (Counted::default(), Instant::now());
            for copy in &stayed {
                hear(&mut counted, copy, Road::Direct, now);
            }
            assert!(hear(&mut counted, &went, Road::H2V4Topic, now).pass_on);
            assert!(hear(&mut counted, &genuine, Road::H2V4Topic, now).pass_on);
        }
        // The second block of a double signature.
        let (mut counted, now) = (Counted::default(), Instant::now());
        counted.after(&absent(), Road::H2V4Topic, AT, now);
        let second = vote(2, H2HighTc::Absent);
        let after = counted.after(&with_malformed(second.clone()), Road::H2V4Topic, AT, now);
        assert!(after.hand_up && !after.pass_on, "used, not passed on");
        let after = hear(&mut counted, &second, Road::H2V4Topic, now);
        assert!(!after.hand_up && after.pass_on);
        assert_eq!(counted.before(&second, Road::H2V4Topic, AT, now), NOTHING);
    }

    /// No row of good copies makes more than the bound go on by one topic,
    /// beside a first one below the lock.
    #[test]
    fn no_row_of_copies_exceeds_the_bound() {
        for direct_first in [false, true] {
            let timeouts: Vec<_> = (0..20).map(timeout).collect();
            let proposals: Vec<_> = (0..20)
                .flat_map(|j| [None, Some(2), Some(3)].map(|p| proposal(j, p)))
                .collect();
            for (copies, bound) in [(timeouts, RISING_COPIES), (proposals, PROPOSAL_COPIES)] {
                let (mut counted, now) = (Counted::default(), Instant::now());
                if direct_first {
                    for copy in &copies {
                        hear(&mut counted, copy, Road::Direct, now);
                    }
                }
                let went = (0..3)
                    .flat_map(|_| &copies)
                    .filter(|copy| hear(&mut counted, copy, Road::H2V4Topic, now).pass_on)
                    .count();
                assert_eq!(went, 1 + bound, "direct first {direct_first}");
            }
        }
    }

    /// Good messages of views no longer counted cost no check, unless their
    /// certificate is above the lock.
    #[test]
    fn a_message_of_a_view_long_left_costs_no_check() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        let far = Engine {
            view: 11 + COUNTED_VIEWS_BACK,
            lock: 5,
        };
        assert_eq!(
            counted.before(&timeout(6), Road::H2V4Topic, far, now),
            Before::Check
        );
        for message in [timeout(5), vote(1, H2HighTc::Absent)] {
            assert_eq!(counted.before(&message, Road::H2V4Topic, far, now), NOTHING);
            let near = Engine {
                view: far.view - 1,
                ..far
            };
            assert_eq!(
                counted.before(&message, Road::H2V4Topic, near, now),
                Before::Check
            );
        }
    }

    /// A member stuck in a view this node left is answered by view and
    /// signature alone. An altered copy with a higher true certificate, said
    /// first and again and again, never keeps its Timeouts from the engine for
    /// longer than the pause.
    #[test]
    fn an_altered_copy_does_not_silence_a_member_that_is_behind() {
        let left = Engine { view: 14, lock: 5 };
        let (altered, genuine) = (timeout(9), timeout(6));
        let (mut counted, mut now) = (Counted::default(), Instant::now());
        assert!(counted.after(&altered, Road::Direct, left, now).hand_up);
        for _ in 0..3 {
            now += HAND_UP_AGAIN;
            assert_eq!(
                counted.before(&genuine, Road::Direct, left, now),
                Before::Check
            );
            assert!(counted.after(&genuine, Road::Direct, left, now).hand_up);
            now += HAND_UP_AGAIN;
            assert_eq!(
                counted.before(&altered, Road::Direct, left, now),
                known(true, false)
            );
        }
    }

    /// A second block of the same signer, view and kind is evidence: checked
    /// and handed up once, and not used up by one whose check fails.
    #[test]
    fn a_double_signature_is_handed_up_once() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        counted.after(&vote(1, H2HighTc::Absent), Road::H2V4Topic, AT, now);
        let second = vote(2, H2HighTc::Absent);
        for _ in 0..3 {
            // Forged ones: checked, never counted.
            assert_eq!(
                counted.before(&second, Road::H2V4Topic, AT, now),
                Before::Check
            );
        }
        assert_eq!(counted.after(&second, Road::H2V4Topic, AT, now), UP);
        assert_eq!(
            counted.before(&vote(3, H2HighTc::Absent), Road::H2V4Topic, AT, now),
            NOTHING
        );
    }

    /// When a repeat of the good Timeout would be handed up and passed on, one
    /// with another signature or another high QC of the same view is not.
    #[test]
    fn a_changed_signature_or_certificate_never_rides_on_the_good_copy() {
        let (mut counted, start) = (Counted::default(), Instant::now());
        let good = timeout(6);
        counted.after(&good, Road::H2V4Topic, AT, start);
        let (mut signed, mut certified) = (good.clone(), good.clone());
        if let (H2Message::Timeout(s), H2Message::Timeout(c)) = (&mut signed, &mut certified) {
            s.signature = n42_primitives::BlsSecretKey::key_gen(&[7; 32])
                .unwrap()
                .sign(b"other");
            c.high_qc.aggregate_signature[0] ^= 1;
        }
        let now = start + TIMEOUT_REPEAT;
        for changed in [&signed, &certified] {
            assert_eq!(
                counted.before(changed, Road::H2V4Topic, AT, now),
                Before::Check
            );
        }
        assert_eq!(
            counted.before(&good, Road::H2V4Topic, AT, now),
            Before::Known(After {
                hand_up: true,
                pass_on: false,
                pass_on_again: true,
            })
        );
    }

    #[test]
    fn a_timeout_counts_again_only_with_a_higher_certificate_above_the_lock() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        assert_eq!(counted.after(&timeout(3), Road::H2V4Topic, AT, now), UP);
        assert_eq!(
            counted.before(&timeout(4), Road::H2V4Topic, AT, now),
            NOTHING
        );
        // The same when both were in check at once.
        let after = counted.after(&timeout(4), Road::H2V4Topic, AT, now);
        assert!(!after.hand_up && !after.pass_on);
        for (raise, high) in (6..11).enumerate() {
            assert_eq!(
                counted.before(&timeout(high), Road::H2V4Topic, AT, now),
                Before::Check
            );
            assert_eq!(
                counted.after(&timeout(high), Road::H2V4Topic, AT, now),
                After {
                    hand_up: true,
                    pass_on: raise < RISING_COPIES,
                    pass_on_again: false,
                }
            );
            assert_eq!(
                counted.before(&timeout(high - 1), Road::H2V4Topic, AT, now),
                NOTHING
            );
            // Every message comes by both topics.
            let other = if raise < RISING_COPIES { PASS } else { NOTHING };
            assert_eq!(
                counted.before(&timeout(high), Road::Gov5Topic, AT, now),
                other
            );
        }
    }

    /// A copy with another good certificate came first: the member's repeats
    /// make its Timeout go on all the same, once in 30 s for all the copies
    /// together, with the highest certificate.
    #[test]
    fn a_changed_copy_does_not_stop_the_members_repeats() {
        let (mut counted, start) = (Counted::default(), Instant::now());
        counted.after(&timeout(3), Road::H2V4Topic, AT, start);
        let own = timeout(2);
        let mut now = start;
        for _ in 0..3 {
            now += TIMEOUT_REPEAT;
            assert_eq!(counted.before(&own, Road::Request, AT, now), Before::Check);
            assert!(counted.after(&own, Road::Request, AT, now).pass_on_again);
            assert!(!counted.after(&own, Road::Request, AT, now).pass_on_again);
            let better = counted.better(&own).unwrap();
            assert_eq!(content_id(&better), content_id(&timeout(3)));
            assert!(!hear(&mut counted, &timeout(3), Road::Request, now).pass_on_again);
        }
        // One that adds something goes on by request too, when it is due.
        now += TIMEOUT_REPEAT;
        assert!(
            counted
                .after(&timeout(6), Road::Request, AT, now)
                .pass_on_again
        );
        let left = Engine { view: 11, lock: 5 };
        now += TIMEOUT_REPEAT;
        assert!(!counted.after(&own, Road::Request, left, now).pass_on_again);
    }

    /// Real older PrepareQCs beside the same proposal do not hide the highest
    /// from the engine; only the passing on is limited.
    #[test]
    fn a_rising_row_of_prepare_qcs_does_not_hide_the_highest() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        counted.after(&proposal(6, None), Road::H2V4Topic, AT, now);
        for (raise, prepare) in (1..9).enumerate() {
            let copy = proposal(6, Some(prepare));
            assert_eq!(
                counted.before(&copy, Road::H2V4Topic, AT, now),
                Before::Check
            );
            let after = counted.after(&copy, Road::H2V4Topic, AT, now);
            assert!(after.hand_up);
            // One place stays free for another justify.
            assert_eq!(after.pass_on, raise + 2 < PROPOSAL_COPIES);
        }
    }

    /// The same Timeout is passed on again after 30 s, whatever road brings the
    /// repeat, once for all roads, until its view is left; that uses up none
    /// of the raises, and gossip passes it on the first time only.
    #[test]
    fn an_unchanged_timeout_is_passed_on_again_until_its_view_is_left() {
        let again = Before::Known(After {
            hand_up: true,
            pass_on: false,
            pass_on_again: true,
        });
        let (mut counted, start) = (Counted::default(), Instant::now());
        counted.after(&timeout(3), Road::H2V4Topic, AT, start);
        assert_eq!(
            counted.before(&timeout(3), Road::Gov5Topic, AT, start),
            PASS
        );
        let mut now = start;
        for road in [
            Road::H2V4Topic,
            Road::Gov5Topic,
            Road::Direct,
            Road::Request,
        ] {
            let early = now + TIMEOUT_REPEAT - Duration::from_millis(1);
            assert_eq!(
                counted.before(&timeout(3), road, AT, early),
                known(true, false)
            );
            now += TIMEOUT_REPEAT + HAND_UP_AGAIN;
            assert_eq!(counted.before(&timeout(3), road, AT, now), again);
            for other in [Road::H2V4Topic, Road::Request] {
                assert_eq!(counted.before(&timeout(3), other, AT, now), NOTHING);
            }
        }
        let left = Engine { view: 11, lock: 5 };
        let later = now + TIMEOUT_REPEAT;
        assert_eq!(
            counted.before(&timeout(3), Road::Request, left, later),
            known(true, false)
        );
        assert_eq!(counted.after(&timeout(6), Road::H2V4Topic, AT, now), UP);
        // A vote is not passed on again.
        let vote = vote(1, H2HighTc::Absent);
        counted.after(&vote, Road::H2V4Topic, AT, start);
        assert_eq!(
            counted.before(&vote, Road::H2V4Topic, AT, now),
            known(true, false)
        );
    }

    /// A Timeout that came by request first is passed on by gossip when its
    /// gossip copy comes, and is not handed up twice.
    #[test]
    fn a_timeout_of_a_request_is_counted_for_gossip_too() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        let first = counted.after(&timeout(3), Road::Request, AT, now);
        assert!(first.hand_up && !first.pass_on);
        assert_eq!(counted.before(&timeout(3), Road::H2V4Topic, AT, now), PASS);
        assert_eq!(
            counted.before(&timeout(3), Road::H2V4Topic, AT, now),
            NOTHING
        );
    }

    /// What the engine may have lost is handed up again when it is repeated,
    /// with a pause; of a view long left only the Timeout of a member that is
    /// stuck there.
    #[test]
    fn a_repeat_is_handed_up_again_with_a_pause() {
        let (mut counted, start) = (Counted::default(), Instant::now());
        let vote = vote(1, H2HighTc::Absent);
        counted.after(&vote, Road::H2V4Topic, AT, start);
        counted.after(&timeout(3), Road::H2V4Topic, AT, start);
        let mut now = start;
        for _ in 0..3 {
            let early = now + HAND_UP_AGAIN - Duration::from_millis(1);
            assert_eq!(counted.before(&vote, Road::Direct, AT, early), NOTHING);
            now += HAND_UP_AGAIN;
            assert_eq!(
                counted.before(&vote, Road::Direct, AT, now),
                known(true, false)
            );
            assert_eq!(counted.before(&vote, Road::Direct, AT, now), NOTHING);
        }
        // Another good certificate of the same view: checked, then handed up.
        let mut other = timeout(3);
        if let H2Message::Timeout(t) = &mut other {
            t.high_qc.aggregate_signature = vec![2; 96];
        }
        assert_eq!(
            counted.before(&other, Road::Direct, AT, start),
            NOTHING,
            "not yet"
        );
        assert_eq!(counted.before(&other, Road::Direct, AT, now), Before::Check);
        assert!(counted.after(&other, Road::Direct, AT, now).hand_up);
        assert!(!counted.after(&other, Road::Direct, AT, now).hand_up);

        let gone = Engine { view: 30, lock: 20 };
        now += HAND_UP_AGAIN;
        assert_eq!(counted.before(&vote, Road::Direct, gone, now), NOTHING);
        assert_eq!(
            counted.before(&timeout(3), Road::Direct, gone, now),
            known(true, false)
        );
        let mut later = timeout(8);
        if let H2Message::Timeout(t) = &mut later {
            t.view = 12;
        }
        counted.after(&later, Road::Direct, gone, now);
        now += HAND_UP_AGAIN;
        assert_eq!(
            counted.before(&timeout(3), Road::Direct, gone, now),
            NOTHING,
            "the member has left the view"
        );
    }

    /// Nobody signs the certificates of a proposal: a copy with another justify
    /// that came first does not hide the leader's, whatever stands beside it.
    #[test]
    fn a_swapped_justify_does_not_hide_the_leaders_proposal() {
        let now = Instant::now();
        for (forged, leaders) in [
            (proposal(6, None), proposal(7, None)),
            (proposal(6, Some(9)), proposal(9, None)),
            (proposal(6, Some(9)), proposal(9, Some(9))),
            (proposal(8, Some(9)), proposal(5, None)),
        ] {
            let mut counted = Counted::default();
            counted.after(&forged, Road::H2V4Topic, AT, now);
            assert_eq!(
                counted.before(&leaders, Road::H2V4Topic, AT, now),
                Before::Check
            );
            assert_eq!(counted.after(&leaders, Road::H2V4Topic, AT, now), UP);
            assert_eq!(counted.before(&leaders, Road::H2V4Topic, AT, now), NOTHING);
        }
        // Below the lock the engine can't vote on it.
        let mut counted = Counted::default();
        counted.after(&proposal(6, None), Road::H2V4Topic, AT, now);
        assert_eq!(
            counted.before(&proposal(4, None), Road::H2V4Topic, AT, now),
            NOTHING
        );
    }

    /// The number of copies is bounded, and rising ones do not use it up for this
    /// node's engine. Passed on are the first four.
    #[test]
    fn the_highest_justify_is_let_in_after_any_number_of_lower_ones() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        let far = |justify| {
            let mut p = proposal(justify, None);
            if let H2Message::Proposal(p) = &mut p {
                p.view = 40;
            }
            p
        };
        for (copy, justify) in (5..39).enumerate() {
            assert_eq!(
                counted.before(&far(justify), Road::H2V4Topic, AT, now),
                Before::Check
            );
            let after = counted.after(&far(justify), Road::H2V4Topic, AT, now);
            assert!(after.hand_up);
            assert_eq!(after.pass_on, copy < PROPOSAL_COPIES, "copy {copy}");
        }
        assert_eq!(counted.before(&far(20), Road::H2V4Topic, AT, now), NOTHING);
        let entry = counted
            .views
            .values()
            .next()
            .unwrap()
            .values()
            .next()
            .unwrap();
        assert_eq!(entry.kept.len(), PROPOSAL_COPIES);
    }

    #[test]
    fn counted_views_are_pruned_by_the_engines_view_only() {
        let (mut counted, now) = (Counted::default(), Instant::now());
        counted.after(&timeout(3), Road::H2V4Topic, AT, now);
        counted.prune(10 + COUNTED_VIEWS_BACK);
        assert_eq!(counted.len(), 1);
        counted.prune(11 + COUNTED_VIEWS_BACK);
        assert!(counted.is_empty());
    }

    #[test]
    fn a_budget_refills_and_is_kept_per_peer() {
        let (mut budget, now) = (Budget::new(4, 2.0), Instant::now());
        let (bad, good) = (PeerId::random(), PeerId::random());
        for _ in 0..4 {
            budget.fail(bad, now);
        }
        assert!(!budget.spent(&bad, now));
        budget.fail(bad, now);
        assert!(budget.spent(&bad, now));
        assert!(!budget.spent(&good, now));
        assert!(!budget.spent(&bad, now + Duration::from_secs(1)));
    }

    /// Nothing is dropped by a push; a full member is paused until half of its
    /// queue is served, a full stranger is cut.
    #[test]
    fn a_full_member_is_paused_and_a_full_stranger_cut() {
        let caps = QueueCaps {
            member: 4,
            stranger: 2,
            strangers: 3,
        };
        let mut queues = PeerQueues::new(caps);
        let (member, s1, s2) = (PeerId::random(), PeerId::random(), PeerId::random());
        for n in 0..3 {
            assert_eq!(queues.push(member, true, n, false), Admit::Queued);
        }
        assert_eq!(queues.push(member, true, 3, false), Admit::Pause);
        assert_eq!(
            queues.push(member, true, 4, false),
            Admit::Queued,
            "paused once"
        );
        assert_eq!(queues.push(s1, false, 10, false), Admit::Queued);
        assert_eq!(queues.push(s1, false, 11, false), Admit::Cut);
        assert_eq!(
            queues.push(s2, false, 12, false),
            Admit::Cut,
            "all strangers"
        );
        for left in [4, 3] {
            queues.pop(|peer| *peer != member).unwrap();
            assert_eq!(queues.waiting(&member), left);
            assert!(queues.resumed().is_empty());
        }
        queues.pop(|peer| *peer != member).unwrap();
        assert_eq!(queues.resumed(), [member]);
        assert_eq!(queues.paused(), 0);
        let rest = std::iter::from_fn(|| queues.pop(|_| false)).count();
        assert_eq!(rest, 2 + 3, "what the cut ones left is served");
        assert!(queues.is_empty());
    }

    /// An endless flood by others leaves a peer over its budget every fourth
    /// message.
    #[test]
    fn a_spent_peer_is_served_during_an_endless_flood() {
        let mut queues = PeerQueues::new(QueueCaps::default());
        let (flood, spent) = (PeerId::random(), PeerId::random());
        for n in 0..10 {
            queues.push(spent, false, n, false);
        }
        let mut served = 0;
        for n in 0..40 {
            queues.push(flood, true, n, false);
            let (peer, _, _) = queues.pop(|p| *p == spent).unwrap();
            served += usize::from(peer == spent);
        }
        assert_eq!(served, 10);
    }

    /// Peers take turns, and one over its budget has every fourth message while
    /// others wait.
    #[test]
    fn peers_are_served_in_turn_and_a_spent_one_after_them() {
        let mut queues = PeerQueues::new(QueueCaps::default());
        let (a, b, bad) = (PeerId::random(), PeerId::random(), PeerId::random());
        for n in 0..3 {
            queues.push(bad, true, n, false);
            queues.push(a, true, n, false);
        }
        queues.push(b, true, 0, false);
        let order: Vec<_> =
            std::iter::from_fn(|| queues.pop(|p| *p == bad).map(|(p, _, _)| p)).collect();
        assert_eq!(order, [a, b, a, bad, a, bad, bad]);
    }

    /// A false certificate beside a right signature takes no turn; a good one
    /// makes the signer wait a second.
    #[test]
    fn a_far_message_with_a_false_certificate_takes_no_turn() {
        let (mut far, now) = (Far::default(), Instant::now());
        let (bad, good) = (PeerId::random(), PeerId::random());
        for _ in 0..4 {
            assert_eq!(far.wait(1, bad, 1000, "false"), None);
        }
        assert_eq!(far.wait(1, good, 1000, "true"), None);
        assert_eq!(far.wait(1, bad, 1000, "last"), Some("last"));
        for _ in 0..4 {
            assert_eq!(far.next(now), Some("false"));
            assert_eq!(far.next(now), None, "one at a time");
            far.finished(1, 1000, false, now);
        }
        assert_eq!(far.next(now), Some("true"));
        assert_eq!(far.wait(1, good, 1200, "next"), None);
        assert_eq!(far.wait(1, good, 999, "lower"), None);
        assert_eq!(far.wait(2, good, 1000, "other"), None);
        far.finished(1, 1000, true, now);
        assert_eq!(far.next(now), Some("other"), "signers wait for themselves");
        assert_eq!(far.next(now + Duration::from_millis(999)), None);
        assert_eq!(far.next(now + FAR_CHECK_EVERY), Some("next"));
        far.finished(1, 1200, false, now);
        assert_eq!(far.next(now + FAR_CHECK_EVERY), None);
    }

    /// An urgent message comes first, whoever brought it. A peer over its budget has its
    /// turn as before, whatever it brought. It takes a place of the peer.
    #[test]
    fn an_urgent_message_comes_first() {
        let (a, b, spent) = (PeerId::random(), PeerId::random(), PeerId::random());
        let mut queues = PeerQueues::new(QueueCaps {
            member: 3,
            ..QueueCaps::default()
        });
        queues.push(spent, true, 30, true);
        queues.push(a, true, 10, false);
        queues.push(b, true, 20, false);
        queues.push(b, true, 21, false);
        assert_eq!(queues.push(b, true, 22, true), Admit::Pause);
        assert_eq!(queues.waiting(&b), 3);
        let order: Vec<_> =
            std::iter::from_fn(|| queues.pop(|peer| *peer == spent).map(|(_, _, n)| n)).collect();
        assert_eq!(order, [22, 10, 20, 30, 21]);
    }
}
