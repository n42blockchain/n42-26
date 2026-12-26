//! One range of views in which this chain has no certificate for a block.
//!
//! The operator gives it as `--consensus.void-views NUMBER:HASH:L:F`: the start head, the
//! view of the CommitQC on it, and the vote floor. A QC, a vote or a block of a view
//! above `L` and up to `F` is refused by every road, without a halt and without a charge to
//! the peer. Timeouts, NewViews and TCs of these views are not, as long as their high QC is of a
//! view outside the range. Nothing changes for any other view, or without the setting.

use alloy_primitives::B256;
use n42_primitives::consensus::ConsensusMessage;
use std::collections::VecDeque;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// The range, as `NUMBER:HASH:L:F`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoidViews {
    /// The height of the start head.
    pub number: u64,
    pub hash: B256,
    /// `L`, the view of the CommitQC on the start head: the last view before the range.
    pub after: u64,
    /// `F`, the last view of the range.
    pub through: u64,
}

impl VoidViews {
    pub const fn covers(&self, view: u64) -> bool {
        self.after < view && view <= self.through
    }

    /// Whether `hash` may stand at height `number`: at the start head's only the start head.
    pub fn admits_at(&self, number: u64, hash: B256) -> bool {
        number != self.number || hash == self.hash
    }

    /// Whether the header of block `hash`, of `view`, shows that `L` is wrong: it is the start
    /// head, and no certificate on a block is of an earlier view than the block.
    pub fn refuted_by_header(&self, hash: B256, view: u64) -> bool {
        hash == self.hash && view > self.after
    }
}

impl fmt::Display for VoidViews {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            number,
            hash,
            after,
            through,
        } = self;
        write!(f, "{number}:{hash:#x}:{after}:{through}")
    }
}

impl FromStr for VoidViews {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let wrong = |why: &str| format!("{text:?} is no NUMBER:HASH:L:F: {why}");
        let parts: Vec<_> = text.split(':').collect();
        let [number, hash, after, through] = parts[..] else {
            return Err(wrong("it needs four parts"));
        };
        let view = |part: &str, name: &str| {
            part.parse::<u64>()
                .map_err(|error| wrong(&format!("{name}: {error}")))
        };
        let range = Self {
            number: view(number, "NUMBER")?,
            hash: hash
                .parse()
                .map_err(|error| wrong(&format!("HASH: {error}")))?,
            after: view(after, "L")?,
            through: view(through, "F")?,
        };
        if range.number == 0 || range.after == 0 || range.hash.is_zero() {
            return Err(wrong("the head needs a CommitQC, so it is not genesis"));
        }
        if range.after >= range.through || range.through == u64::MAX {
            return Err(wrong("L must be below F, and F below the last view"));
        }
        // One spelling: no sign, no leading zero, no space, the hash with its 0x.
        if range.to_string() != text.to_ascii_lowercase() {
            return Err(wrong("it is not written plainly"));
        }
        Ok(range)
    }
}

/// The range of the unit tests: one per process is in force, and no other test comes near.
#[doc(hidden)]
pub const TEST_RANGE: VoidViews = VoidViews {
    number: 7_000_000_000,
    hash: B256::repeat_byte(0x7e),
    after: 8_000_000_000,
    through: 8_000_000_128,
};

static IN_FORCE: OnceLock<VoidViews> = OnceLock::new();

/// Puts the range in force for this process, before the network opens. `Err` names the one
/// that is in force already, when it is another.
pub fn set(range: VoidViews) -> Result<(), VoidViews> {
    let held = *IN_FORCE.get_or_init(|| range);
    if held == range { Ok(()) } else { Err(held) }
}

pub fn in_force() -> Option<VoidViews> {
    IN_FORCE.get().copied()
}

/// Whether `view` lies in the range in force.
pub fn is_void(view: u64) -> bool {
    in_force().is_some_and(|range| range.covers(view))
}

/// Whether the view of the CommitQC on the start head was held against `L`.
static HEAD_CHECKED: AtomicBool = AtomicBool::new(false);

/// The start held `L` against what is stored, or cannot.
pub fn note_head_checked() {
    HEAD_CHECKED.store(true, Ordering::Relaxed);
}

/// Whether a QC of `view` for `hash` speaks against `L`: it names the start head with another
/// view, and nothing has shown yet that `L` is right. If it verifies, [`stop_on_wrong_head`].
pub fn speaks_against_head(view: u64, hash: B256) -> bool {
    in_force().is_some_and(|range| {
        range.hash == hash && range.after != view && !HEAD_CHECKED.load(Ordering::Relaxed)
    })
}

/// Something was refused.
static ANY_REFUSED: AtomicBool = AtomicBool::new(false);
/// The start head's header was read.
static HEAD_READ: AtomicBool = AtomicBool::new(false);

/// The start head's hash when something was refused and nothing has shown yet that `L` is
/// right. The sender is on another chain, or `L` is too low and the start head's own header
/// tells it: it is asked for by hash, for the blocks below it may be refused, too.
pub fn head_to_ask_for() -> Option<B256> {
    let is = |flag: &AtomicBool| flag.load(Ordering::Relaxed);
    in_force()
        .filter(|_| is(&ANY_REFUSED) && !is(&HEAD_READ) && !is(&HEAD_CHECKED))
        .map(|range| range.hash)
}

/// The view that showed that `L` is wrong; 0 before.
static WRONG_HEAD: AtomicU64 = AtomicU64::new(0);

/// A header with this hash was read: that of the start head is held against `L`. `true` when
/// `L` is wrong; the node stops within a second ([`wrong_head_found`]).
pub fn header_refutes(hash: B256, view: u64) -> bool {
    let Some(range) = in_force().filter(|range| range.hash == hash) else {
        return false;
    };
    HEAD_READ.store(true, Ordering::Relaxed);
    let refuted = range.refuted_by_header(hash, view);
    if refuted {
        WRONG_HEAD.store(view, Ordering::Relaxed);
    }
    refuted
}

/// Looked at by a critical task: what finds the fault may run in a task whose panic ends
/// nothing.
pub fn wrong_head_found() -> Option<u64> {
    Some(WRONG_HEAD.load(Ordering::Relaxed)).filter(|view| *view != 0)
}

/// A verified CommitQC for `hash`: the first one for the start head settles `L`.
pub fn note_verified_commit(view: u64, hash: B256) {
    if in_force().is_some_and(|range| range.hash == hash && range.after == view) {
        note_head_checked();
    }
}

/// The start of the line of a node that found its start head's commit in another view.
pub const WRONG_START_HEAD: &str = "void views: the CommitQC of the start head is of view";

type Listener = Box<dyn Fn(&str) + Send + Sync>;
/// Told of the line before the node ends.
pub static NOTE_WRONG_HEAD: std::sync::OnceLock<Listener> = std::sync::OnceLock::new();

/// `L` of the setting is wrong: this node can follow no chain with it. The panic ends the
/// node, here in a critical task or in the one that looks at [`wrong_head_found`].
pub fn stop_on_wrong_head(view: u64) -> ! {
    WRONG_HEAD.store(view, Ordering::Relaxed);
    let range = in_force().map_or_else(String::new, |range| range.to_string());
    let line = format!(
        "{WRONG_START_HEAD} {view}, and the setting --consensus.void-views {range} names another one; this node stops. It needs a new data directory and the right setting"
    );
    tracing::error!(target: "n42::cl::void_views", "{line}");
    if let Some(note) = NOTE_WRONG_HEAD.get() {
        note(&line);
    }
    panic!("{line}");
}

/// Hashes of refused blocks, the newest ones.
const VOID_BLOCKS: usize = 4096;
static BLOCKS: Mutex<VecDeque<B256>> = Mutex::new(VecDeque::new());

/// Remembers a block that is refused: its children are, too, and proposals of it.
pub fn note_void_block(hash: B256) {
    let mut blocks = BLOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    if blocks.contains(&hash) {
        return;
    }
    if blocks.len() == VOID_BLOCKS {
        blocks.pop_front();
    }
    blocks.push_back(hash);
}

pub fn is_void_block(hash: &B256) -> bool {
    in_force().is_some() && (BLOCKS.lock().unwrap_or_else(PoisonError::into_inner)).contains(hash)
}

struct Refused {
    count: u64,
    logged: Option<Instant>,
}

static REFUSED: Mutex<Refused> = Mutex::new(Refused {
    count: 0,
    logged: None,
});

/// Counts one refusal; one WARN a minute at most.
pub fn note_refused(view: u64, from: &dyn fmt::Display) {
    metrics::counter!("n42_void_views_refused_total").increment(1);
    let Some(range) = in_force() else { return };
    ANY_REFUSED.store(true, Ordering::Relaxed);
    let mut refused = REFUSED.lock().unwrap_or_else(PoisonError::into_inner);
    refused.count += 1;
    if (refused.logged).is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
        return;
    }
    refused.logged = Some(Instant::now());
    let count = std::mem::take(&mut refused.count);
    drop(refused);
    tracing::warn!(
        target: "n42::cl::void_views",
        "void views: refused {count} certificates or blocks of views {} to {}, the last of view {view} from {from}",
        range.after + 1,
        range.through
    );
}

/// The first view for which `msg` is refused as a whole: that of a vote, of a proposal, or of
/// a QC in it. The own view of a Timeout, a NewView or a TC does not count.
pub fn in_message(msg: &ConsensusMessage) -> Option<u64> {
    let range = in_force()?;
    if let ConsensusMessage::Proposal(p) = msg
        && is_void_block(&p.block_hash)
    {
        return Some(p.view);
    }
    let views = match msg {
        ConsensusMessage::Proposal(p) => [
            Some(p.view),
            Some(p.justify_qc.view),
            p.prepare_qc.as_ref().map(|qc| qc.view),
        ],
        ConsensusMessage::Vote(vote) => [Some(vote.view), None, None],
        ConsensusMessage::CommitVote(vote) => [Some(vote.view), None, None],
        ConsensusMessage::PrepareQC(p) => [Some(p.view), Some(p.qc.view), None],
        ConsensusMessage::Decide(d) => [Some(d.view), Some(d.commit_qc.view), None],
        ConsensusMessage::Timeout(t) => [Some(t.high_qc.view), None, None],
        ConsensusMessage::NewView(n) => [Some(n.timeout_cert.high_qc.view), None, None],
    };
    views.into_iter().flatten().find(|view| range.covers(*view))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn the_text_is_read_and_written_the_same_way() {
        let text = format!("7:{HASH}:9:128");
        let range: VoidViews = text.parse().unwrap();
        assert_eq!(range.to_string(), text);
        assert_eq!(
            [9, 10, 128, 129].map(|view| range.covers(view)),
            [false, true, true, false]
        );
        assert!(range.admits_at(7, range.hash) && range.admits_at(8, B256::ZERO));
        assert!(!range.admits_at(7, B256::ZERO));
        for wrong in [
            String::new(),
            format!("7:{HASH}:9"),
            format!("7:{HASH}:9:128:1"),
            format!("x:{HASH}:9:128"),
            "7:0x11:9:128".to_owned(),
            format!("7:{HASH}:128:128"),
            format!("7:{HASH}:129:128"),
            format!("0:{HASH}:9:128"),
            format!("7:{HASH}:0:128"),
            format!("7:{HASH}:9:{}", u64::MAX),
            format!("07:{HASH}:9:128"),
            format!("7:{HASH}: 9:128"),
            format!("7:{HASH}:9:128\n"),
            format!("7:{}:9:128", &HASH[2..]),
            format!("7:{:#x}:9:128", B256::ZERO),
        ] {
            assert!(wrong.parse::<VoidViews>().is_err(), "{wrong}");
        }
    }
}
