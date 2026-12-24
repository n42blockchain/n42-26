//! Blocks whose time is ahead of this member's clock.

use super::*;
use std::cell::Cell;

thread_local! {
    /// The true time, and how far this member's clock is behind it.
    static TRUE_MS: Cell<u64> = const { Cell::new(0) };
    static BEHIND_MS: Cell<u64> = const { Cell::new(0) };
}

fn own_clock_ms() -> u64 {
    TRUE_MS.with(Cell::get) - BEHIND_MS.with(Cell::get)
}

fn set_true_time(ms: u64) {
    TRUE_MS.with(|cell| cell.set(ms));
}

/// The lines about this host's clock written on this thread.
#[derive(Clone, Default)]
struct ClockLines(Arc<Mutex<Vec<String>>>);

struct Line(String);

impl tracing::field::Visit for Line {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0 += &format!("{}={value:?} ", field.name());
    }
}

impl ClockLines {
    fn listen() -> (Self, tracing::subscriber::DefaultGuard) {
        // With one dispatcher alive, a call site first reached on another test's thread
        // would be off for all of them.
        static ALIVE: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
        ALIVE.get_or_init(|| [(); 2].map(|()| tracing::Dispatch::new(Self::default())));
        let lines = Self::default();
        let guard = tracing::subscriber::set_default(lines.clone());
        (lines, guard)
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl tracing::Subscriber for ClockLines {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = Line(String::new());
        event.record(&mut line);
        if line.0.contains("check this host's clock") {
            self.0.lock().unwrap().push(line.0);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// A member in view 1 whose clock is `behind_ms` behind, `after_ms` after the
/// time of the block it is given.
fn member(behind_ms: u64, after_ms: i64) -> (Fleet, Profile1Header) {
    let mut t = fleet(1, 1, true);
    let gate = t.orch.profile1.take().unwrap();
    t.orch.profile1 = Some(gate.with_clock_ms(own_clock_ms));
    let block = t.block(&t.genesis, 1, 0);
    BEHIND_MS.with(|cell| cell.set(behind_ms));
    set_true_time((block.header.timestamp * 1000).strict_add_signed(after_ms));
    (t, block)
}

impl Fleet {
    /// Acts on what the engine put out, as the loop does.
    async fn act(&mut self) {
        while let Ok(output) = self.orch.output_rx.try_recv() {
            self.orch.handle_engine_output(output).await;
        }
    }

    /// The engine gives out a vote for a block in view 1.
    async fn vote(&mut self, block_hash: B256) {
        let vote = n42_primitives::consensus::Vote {
            view: 1,
            block_hash,
            voter: ME,
            signature: self.keys[ME as usize].sign(b"test"),
        };
        let vote = EngineOutput::SendToValidator(1, ConsensusMessage::Vote(vote));
        self.orch.handle_engine_output(vote).await;
    }

    /// The Round-1 votes that left this member.
    fn votes(&self) -> usize {
        let sent = self.network.h2_v4_broadcasts.lock().unwrap();
        let votes = sent
            .iter()
            .filter(|envelope| envelope.message.kind().as_str() == "vote");
        votes.count()
    }
}

/// The gossiped copy, the pushed one and the vote are refused: one line.
#[tokio::test]
async fn a_proposed_block_ahead_of_the_clock_is_named_once() {
    let (lines, _guard) = ClockLines::listen();
    let (mut t, block) = member(3_400, 100);
    let hash = block.hash();
    t.push(&block).await;
    t.gov5(&block, false).await;
    t.act().await;
    assert!(lines.take().is_empty(), "no proposal yet");
    t.propose(1, hash).await;
    t.settle().await;
    t.act().await;
    t.vote(hash).await;
    let lines = lines.take();
    assert_eq!(lines.len(), 1, "{lines:?}");
    for part in [
        "view=1 ".to_owned(),
        format!("hash={hash}"),
        format!("header_time={} ", block.header.timestamp),
        "ahead_ms=3300 ".to_owned(),
        "bound_ms=2000 ".to_owned(),
    ] {
        assert!(lines[0].contains(&part), "{part} in {}", lines[0]);
    }
    assert!(t.executed().is_empty());
}

/// The network drops a gossiped block that is ahead of the clock. The proposal
/// makes this member fetch it, and that copy is refused.
#[tokio::test]
async fn a_proposed_block_that_gossip_dropped_is_named() {
    let (lines, _guard) = ClockLines::listen();
    let (mut t, block) = member(3_400, 100);
    t.propose(1, block.hash()).await;
    t.act().await;
    assert!(lines.take().is_empty(), "nothing is known of its time");
    t.serve(std::slice::from_ref(&block)).await;
    assert_eq!(lines.take().len(), 1);
}

/// The pushed copy is refused, then the proposal names the block and no other
/// copy comes.
#[tokio::test]
async fn a_block_refused_before_its_proposal_is_named_by_it() {
    let (lines, _guard) = ClockLines::listen();
    let (mut t, block) = member(3_400, 100);
    t.push(&block).await;
    t.propose(1, block.hash()).await;
    assert!(lines.take().is_empty());
    t.act().await;
    assert_eq!(lines.take().len(), 1);
}

/// The catch-up imports without a clock, so only the vote is refused.
#[tokio::test]
async fn a_proposed_block_whose_vote_alone_is_refused_is_named() {
    let (lines, _guard) = ClockLines::listen();
    let (mut t, block) = member(3_400, 100);
    t.propose(1, block.hash()).await;
    t.act().await;
    let raw = block.encode();
    assert!(
        t.orch
            .profile1_admit_hash(block.hash(), Some(&raw), "catchup")
    );
    t.vote(block.hash()).await;
    assert_eq!(lines.take().len(), 1);
    assert_eq!(t.votes(), 0);
}

/// Blocks that no proposal names give no such line, however many come, and do
/// not take more than their places.
#[tokio::test]
async fn blocks_that_no_proposal_names_are_not_named() {
    let (lines, _guard) = ClockLines::listen();
    let (mut t, block) = member(3_400, 100);
    for block in t.blocks(1, 100) {
        t.push(&block).await;
    }
    let mut unsealed = block.clone();
    unsealed.header.state_root = B256::repeat_byte(0x99);
    t.push(&unsealed).await;
    t.propose(1, B256::repeat_byte(0x98)).await;
    t.settle().await;
    t.act().await;
    assert!(lines.take().is_empty());
    assert_eq!(t.orch.early.kept().count(), 64);
    assert!(t.orch.early.kept().all(|hash| hash != unsealed.hash()));
}

/// A proposed block that is not ahead of the bound gives no such line.
#[tokio::test]
async fn a_proposed_block_in_time_is_not_named() {
    let (lines, _guard) = ClockLines::listen();
    let (mut t, block) = member(2_000, 0);
    t.gov5(&block, false).await;
    t.propose(1, block.hash()).await;
    t.settle().await;
    t.act().await;
    assert!(lines.take().is_empty());
    assert_eq!(t.votes(), 1);
}
