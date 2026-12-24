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

    /// Each body asked for since `served` comes once.
    async fn answer(&mut self, served: &mut usize, blocks: &[Profile1Header]) {
        loop {
            self.act().await;
            self.settle().await;
            let asked = self.fetches();
            let Some(hash) = asked.get(*served) else {
                break;
            };
            *served += 1;
            if let Some(block) = blocks.iter().find(|block| block.hash() == *hash) {
                self.gov5(block, true).await;
            }
        }
        self.act().await;
    }

    /// The loop's timer for the early block, if it is due.
    async fn tick(&mut self, served: &mut usize, blocks: &[Profile1Header]) {
        let due = self.orch.early_block_deadline();
        if due.is_some_and(|due| due <= tokio::time::Instant::now()) {
            self.orch.look_at_early_block();
        }
        self.answer(served, blocks).await;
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

/// A block three seconds ahead of this member's clock is refused. Once its time
/// has come in the same view it is imported, and one vote leaves.
#[tokio::test]
async fn an_early_block_is_taken_up_when_its_time_has_come() {
    for road in [
        "push",
        "gov5 push",
        "both",
        "push after the proposal",
        "fetch",
    ] {
        let (mut t, block) = member(0, -3_000);
        let blocks = std::slice::from_ref(&block);
        let (hash, time) = (block.hash(), block.header.timestamp * 1000);
        let mut served = 0;
        if matches!(road, "push" | "both") {
            t.push(&block).await;
        }
        if matches!(road, "gov5 push" | "both") {
            t.gov5(&block, false).await;
        }
        t.propose(1, hash).await;
        if road == "push after the proposal" {
            t.push(&block).await;
        }
        t.answer(&mut served, blocks).await;
        for early in [3_000, 2_500, 2_001] {
            set_true_time(time - early);
            t.tick(&mut served, blocks).await;
            assert!(t.executed().is_empty(), "{road}: {early} ms early");
            assert_eq!(t.votes(), 0, "{road}: {early} ms early");
            t.orch.look_at_early_block();
            assert!(t.orch.early_block_deadline().is_some(), "it waits on");
        }
        for early in [2_000, 1_000, 0] {
            set_true_time(time - early);
            t.tick(&mut served, blocks).await;
            assert_eq!(t.executed(), [hash], "{road}");
            assert_eq!(t.votes(), 1, "{road}");
        }
        assert_eq!(t.orch.engine.current_view(), 1, "{road}");
        assert!(t.orch.early_block_deadline().is_none(), "{road}");
    }
}

/// The body is not here any more when its time comes: it is asked for again.
#[tokio::test]
async fn an_early_block_whose_body_is_gone_is_fetched_again() {
    let (mut t, block) = member(0, -3_000);
    let blocks = std::slice::from_ref(&block);
    let mut served = 0;
    t.propose(1, block.hash()).await;
    t.answer(&mut served, blocks).await;
    assert_eq!(t.fetches(), [block.hash()]);
    t.orch.h2_v4_catchup_blocks.clear();
    set_true_time((block.header.timestamp - 2) * 1000);
    t.tick(&mut served, blocks).await;
    assert_eq!(t.fetches(), [block.hash(), block.hash()]);
    assert_eq!(t.votes(), 1);
}

/// The view has passed when the time comes: nothing is imported for it.
#[tokio::test]
async fn an_early_block_of_a_passed_view_is_not_taken_up() {
    let (mut t, block) = member(0, -3_000);
    let blocks = std::slice::from_ref(&block);
    let mut served = 0;
    t.propose(1, block.hash()).await;
    t.answer(&mut served, blocks).await;
    t.certify(5, B256::repeat_byte(0x77)).await;
    assert_ne!(t.orch.engine.current_view(), 1);
    set_true_time(block.header.timestamp * 1000);
    t.tick(&mut served, blocks).await;
    assert!(t.executed().is_empty());
    assert_eq!(t.votes(), 0);
    assert!(t.orch.early_block_deadline().is_none());
}

/// Through `run()`: its own timer takes the block up.
#[tokio::test]
async fn the_loop_takes_an_early_block_up() {
    let (mut t, block) = member(0, -3_000);
    let (_events, net_rx) = mpsc::channel(8);
    t.orch.net_event_rx = net_rx;
    t.propose(1, block.hash()).await;
    let mut served = 0;
    t.answer(&mut served, std::slice::from_ref(&block)).await;
    assert_eq!(t.votes(), 0);
    let Fleet { orch, network, .. } = t;
    let run = tokio::spawn(orch.run());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(network.h2_v4_broadcasts.lock().unwrap().is_empty());
    set_true_time((block.header.timestamp - 2) * 1000);
    let vote = async {
        while network.h2_v4_broadcasts.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), vote)
        .await
        .expect("the vote leaves");
    run.abort();
}

/// How many of ten blocks in a row a member votes for whose clock stays
/// `behind_ms` behind, when each comes `after_ms` after its time, and how much
/// later than that the votes leave (the least and the most).
async fn ten_views(behind_ms: u64, after_ms: u64) -> (usize, u64, u64) {
    // Views 3, 7 and 11 are its own: their blocks come in time.
    let (mut t, _) = member(behind_ms, 0);
    let blocks = chain(&t, 13, |n| n + 1);
    let mut served = 0;
    let mut later = Vec::new();
    for (block, view) in blocks.iter().zip(1..) {
        let time = block.header.timestamp * 1000;
        let own = view % 4 == u64::from(ME);
        let arrives = if own { 7_000 } else { after_ms };
        set_true_time(time + arrives);
        t.push(block).await;
        if own {
            t.certify(view, block.hash()).await;
        } else {
            let justify = match view {
                1 => QuorumCertificate::genesis(),
                _ => t.qc(view - 1, block.header.parent_hash),
            };
            t.propose_on(view, block.hash(), justify).await;
        }
        let before = t.votes();
        t.answer(&mut served, &blocks).await;
        for now in (arrives..7_900).step_by(100) {
            set_true_time(time + now);
            t.tick(&mut served, &blocks).await;
            if t.votes() > before {
                assert_eq!(t.votes(), before + 1);
                later.push(now - arrives);
                break;
            }
        }
    }
    (
        later.len(),
        later.iter().copied().min().unwrap_or(0),
        later.iter().copied().max().unwrap_or(0),
    )
}

/// A member whose clock stays behind votes in every view, as soon as the time
/// of the block has come by its clock.
#[tokio::test]
async fn a_member_whose_clock_stays_behind_votes_in_every_view() {
    let mut table = Vec::new();
    for behind_ms in [2_500, 3_000, 5_000] {
        for after_ms in [100, 1_000] {
            let votes = ten_views(behind_ms, after_ms).await;
            table.push((behind_ms, after_ms, votes));
        }
    }
    let want = [
        (2_500, 100, (10, 400, 400)),
        (2_500, 1_000, (10, 0, 0)),
        (3_000, 100, (10, 900, 900)),
        (3_000, 1_000, (10, 0, 0)),
        (5_000, 100, (10, 2_900, 2_900)),
        (5_000, 1_000, (10, 2_000, 2_000)),
    ];
    assert_eq!(table, want);
}

/// The parent of the early block is missing too. A body that waits for its parent
/// is taken up like any other. One that the reverse walk staged with its parent is
/// imported without a clock: the engine then votes at once, that vote is withheld,
/// and none leaves in the view.
#[tokio::test]
async fn an_early_block_above_a_missing_parent() {
    for (road, imported, votes) in [("fetch", 1, 1), ("push", 1, 1), ("gov5 push", 2, 0)] {
        let (mut t, _) = member(0, 0);
        let blocks = chain(&t, 2, |n| n + 1);
        let time = blocks[1].header.timestamp * 1000;
        set_true_time(time - 3_000);
        match road {
            "push" => t.push(&blocks[1]).await,
            "gov5 push" => t.gov5(&blocks[1], false).await,
            _ => {}
        }
        let justify = t.qc(1, blocks[0].hash());
        t.propose_on(2, blocks[1].hash(), justify).await;
        let mut served = 0;
        t.answer(&mut served, &blocks).await;
        assert_eq!(t.executed().len(), imported, "{road}");
        assert_eq!(t.votes(), 0, "{road}");
        set_true_time(time - 2_000);
        t.tick(&mut served, &blocks).await;
        assert_eq!(t.executed().len(), 2, "{road}");
        assert_eq!(t.votes(), votes, "{road}");
    }
}
