//! Seal-level equivocation (mxcp1 / mxcp1s, view 14,702,201): the leader
//! built, sealed and published a block in a view its engine then refused to
//! propose in, once after its own Timeout (E7a) and once after a restart at
//! or below its floors (AM38 / operator floor). The leader path is now:
//! `may_propose` -> durable reservation -> build -> seal permit -> seal ->
//! `BlockReady` (the engine signs the Proposal) -> publish permit -> publish.

use super::*;
use crate::persistence::{FileVoteLog, load_vote_log};
use alloy_primitives::U256;
use n42_consensus::{ProposeRefusal, VoteLogWriter};

const PARENT: B256 = B256::repeat_byte(0xA1);
/// Validator 2 of four leads view 2 (and every view `v` with `v % 4 == 2`).
const ME: u8 = 2;

/// A vote log that appends every durable write to the mock execution
/// layer's call log, so one sequence shows the reservation and the build.
#[derive(Debug)]
struct SharedJournal {
    calls: Arc<Mutex<Vec<(&'static str, B256)>>>,
}

impl SharedJournal {
    fn push(&self, kind: &'static str, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        self.calls
            .lock()
            .unwrap()
            .push((kind, B256::from(U256::from(view))));
        Ok(())
    }
}

impl VoteLogWriter for SharedJournal {
    fn record_vote(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        self.push("journal_vote", view)
    }
    fn record_commit_vote(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        self.push("journal_commit_vote", view)
    }
    fn record_timeout(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        self.push("journal_timeout", view)
    }
    fn record_vote_floor(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        self.push("journal_vote_floor", view)
    }
}

fn validator_set() -> ValidatorSet {
    let validators: Vec<_> = (0..4u8)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: test_key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&validators, 1)
}

/// Validator 2 of four in `view`, locked on [`PARENT`], restored with
/// `last_voted` as a restart restores the vote log.
fn engine_at(
    view: u64,
    last_voted: u64,
    vote_log: Arc<dyn VoteLogWriter>,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    engine_on(PARENT, view, last_voted, vote_log)
}

/// [`engine_at`] locked on `parent`.
fn engine_on(
    parent: B256,
    view: u64,
    last_voted: u64,
    vote_log: Arc<dyn VoteLogWriter>,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut locked_qc = QuorumCertificate::genesis();
    locked_qc.view = 1;
    locked_qc.block_hash = parent;
    let engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(ME),
        test_key(ME),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        view,
        locked_qc,
        QuorumCertificate::genesis(),
        0,
        last_voted,
        last_voted,
        vote_log,
    );
    (engine, output_rx)
}

struct Leader {
    orch: ConsensusService,
    el: Arc<MockExecutionLayer>,
    network: Arc<MockConsensusNetwork>,
}

fn leader(engine: ConsensusEngine, output_rx: mpsc::Receiver<EngineOutput>) -> Leader {
    let network = Arc::new(MockConsensusNetwork::default());
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    let mut orch = ConsensusService::new(engine, network.clone(), net_event_rx, output_rx);
    let el = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    orch.el = Some(el.clone());
    orch.head_block_hash = PARENT;
    Leader { orch, el, network }
}

fn journal_leader(view: u64, last_voted: u64) -> Leader {
    let el = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    let journal = Arc::new(SharedJournal {
        calls: el.calls.clone(),
    });
    let (engine, output_rx) = engine_at(view, last_voted, journal);
    let mut leader = leader(engine, output_rx);
    leader.orch.el = Some(el.clone());
    leader.el = el;
    leader
}

fn context(view: u64) -> PayloadBuildContext {
    PayloadBuildContext {
        view,
        parent_hash: PARENT,
    }
}

fn ready(view: u64, block: B256, kind: ReadyKind) -> PayloadBuildReady {
    PayloadBuildReady {
        context: context(view),
        block_hash: block,
        kind,
    }
}

fn view_key(view: u64) -> B256 {
    B256::from(U256::from(view))
}

fn proposals(orch: &mut ConsensusService) -> Vec<(u64, B256)> {
    std::iter::from_fn(|| orch.output_rx.try_recv().ok())
        .filter_map(|output| match output {
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(p)) => {
                Some((p.view, p.block_hash))
            }
            _ => None,
        })
        .collect()
}

/// How the emit path runs: the default is the plain path (no H2, no seal).
#[derive(Default)]
struct EmitRoute {
    /// H2 participant with a Profile-1 seal key.
    profile1_h2: bool,
    /// Runs on the orchestrator right after the seal permit is answered.
    after_seal: Option<fn(&mut ConsensusService)>,
    /// Profile 1: the payload's parent, whose execution result the test
    /// files itself (late). `None`: [`PARENT`], filed before the emit.
    late_parent: Option<B256>,
    /// The QC the leader embeds in the sealed header.
    header_qc: Option<n42_network::Gov5HeaderQc>,
}

/// What the emit path did.
struct Emitted {
    /// Every body copy that left the node.
    published: Vec<&'static str>,
    /// The leader's own copy was fed back to the orchestrator.
    fed_back: bool,
    /// Seal permits asked: (built hash, granted).
    seals: Vec<(B256, bool)>,
    /// The hash the block was published (or refused) under.
    hash: Option<B256>,
}

/// The QMDB normalization of a Profile-1 build, as reth's cache keeps it.
struct Profile1Cache;

impl crate::exec_cache::ExecutionOutputCache for Profile1Cache {
    fn take_serialized(&self, _hash: B256) -> Option<Vec<u8>> {
        None
    }
    fn take_gov5_normalization(&self, _execution: &ExecutionData) -> Option<(B256, B256)> {
        Some((B256::repeat_byte(0x5A), B256::repeat_byte(0x5B)))
    }
    fn inject(&self, _hash: B256, _compressed: &[u8], _source: &'static str) -> bool {
        false
    }
    fn evict(&self, _hash: B256) {}
}

/// A Cancun-shaped payload on [`PARENT`], as a Profile-1 builder returns it.
fn profile1_payload(parent: B256, block: B256) -> ExecutionData {
    use alloy_rpc_types_engine::{
        CancunPayloadFields, ExecutionPayload, ExecutionPayloadSidecar, ExecutionPayloadV2,
        ExecutionPayloadV3,
    };
    let ExecutionPayload::V1(mut v1) = test_execution_data(parent, block).payload else {
        unreachable!("the test payload is V1");
    };
    // Distinct builds seal to distinct headers (the header registry is
    // process-wide and tests run in parallel).
    v1.gas_limit += u64::from(block[0]);
    ExecutionData::new(
        ExecutionPayload::V3(ExecutionPayloadV3 {
            payload_inner: ExecutionPayloadV2 {
                payload_inner: v1,
                withdrawals: Vec::new(),
            },
            blob_gas_used: 0,
            excess_blob_gas: 0,
        }),
        ExecutionPayloadSidecar::v3(CancunPayloadFields::new(B256::ZERO, Vec::new())),
    )
}

/// Files `parent`'s execution result (A10/AM25) as its import would.
fn file_parent_result(parent: B256) {
    n42_consensus::remember_executed_fields(
        parent,
        n42_consensus::ExecutedFields {
            state_root: B256::repeat_byte(0x31),
            receipts_root: B256::repeat_byte(0x32),
            logs_bloom: Default::default(),
            gas_used: 0,
            requests_hash: B256::repeat_byte(0x33),
        },
    )
    .unwrap();
}

/// Runs the leader's emit path for `block` (built on [`PARENT`] for `view`)
/// while the orchestrator answers its permit requests, as the main loop
/// does.
async fn emit_with(
    orch: &mut ConsensusService,
    network: &Arc<MockConsensusNetwork>,
    view: u64,
    block: B256,
    route: EmitRoute,
) -> Emitted {
    let execution_data = if route.profile1_h2 {
        // A10/AM25: the parent's execution result is filed before the seal.
        if route.late_parent.is_none() {
            file_parent_result(PARENT);
        }
        profile1_payload(route.late_parent.unwrap_or(PARENT), block)
    } else {
        test_execution_data(PARENT, block)
    };
    let built = crate::el::BuiltBlock {
        hash: block,
        number: 1,
        timestamp: 1,
        tx_count: 0,
        execution_data,
        blob_tx_hashes: Vec::new(),
    };
    let cache: Option<Arc<dyn crate::exec_cache::ExecutionOutputCache>> =
        route.profile1_h2.then(|| Arc::new(Profile1Cache) as _);
    let seal_key = route.profile1_h2.then(|| Some(Arc::new(test_key(ME))));
    let (leader_payload_tx, mut leader_payload_rx) = mpsc::channel(8);
    let task = tokio::spawn(execution_bridge::handle_built_payload(
        built,
        orch.el.clone().unwrap(),
        network.clone(),
        orch.block_ready_tx.clone(),
        leader_payload_tx,
        view,
        route.profile1_h2,
        None,
        cache,
        orch.bad_blocks.clone(),
        orch.eager_import_done_tx.clone(),
        None,
        orch.eager_import_block_guard.clone(),
        Instant::now(),
        PayloadBuildContext {
            view,
            parent_hash: route.late_parent.unwrap_or(PARENT),
        },
        route.header_qc.clone(),
        seal_key,
        None,
        orch.publish_gate.clone(),
    ));
    let mut seals = Vec::new();
    let mut hash = None;
    // Answer permit requests until the task ends.
    while !task.is_finished() {
        match tokio::time::timeout(Duration::from_millis(20), orch.block_ready_rx.recv()).await {
            Ok(Some(ready)) if ready.kind == ReadyKind::Payload => {
                hash = Some(ready.block_hash);
                if route.profile1_h2 {
                    // Sealed, not yet proposed: the node reads its own
                    // header, no serving interface does.
                    assert!(n42_consensus::gov5_native_header_rlp(&ready.block_hash).is_some());
                    assert!(
                        n42_consensus::servable_gov5_native_header_rlp(&ready.block_hash).is_none(),
                        "a sealed header is served before the publish permit"
                    );
                }
                // Nothing is reported imported before the publish permit.
                assert!(
                    orch.eager_import_done_rx.try_recv().is_err(),
                    "an import completion was reported before the publish permit"
                );
                assert!(
                    network.block_publishes.lock().unwrap().is_empty(),
                    "a copy left before the publish permit"
                );
                orch.handle_payload_build_ready(ready);
            }
            Ok(Some(ready))
                if matches!(
                    ready.kind,
                    ReadyKind::SealConfirmed | ReadyKind::SealAborted
                ) =>
            {
                orch.handle_seal_report(ready);
            }
            Ok(Some(ready)) if ready.kind == ReadyKind::SealCheck => {
                seals.push((ready.block_hash, orch.handle_seal_check(ready)));
                if let Some(after_seal) = route.after_seal {
                    after_seal(orch);
                }
            }
            _ => {}
        }
    }
    task.await.unwrap();
    // The seal permit's report is sent as the task ends.
    while let Ok(ready) = orch.block_ready_rx.try_recv() {
        if matches!(
            ready.kind,
            ReadyKind::SealConfirmed | ReadyKind::SealAborted
        ) {
            orch.handle_seal_report(ready);
        }
    }
    // A delayed gossip fallback is spawned; give it its turn.
    tokio::time::sleep(Duration::from_millis(50)).await;
    Emitted {
        published: network.block_publishes.lock().unwrap().clone(),
        fed_back: leader_payload_rx.try_recv().is_ok(),
        seals,
        hash,
    }
}

/// [`emit_with`] on the plain route: `(published, fed_back)`.
async fn emit(
    orch: &mut ConsensusService,
    network: &Arc<MockConsensusNetwork>,
    view: u64,
    block: B256,
) -> (Vec<&'static str>, bool) {
    let emitted = emit_with(orch, network, view, block, EmitRoute::default()).await;
    (emitted.published, emitted.fed_back)
}

// ── run 1: a Timeout already sent in the view ──────────────────────────────

/// mxcp1s 07:45:04Z: key 3 timed out in view 14,702,201, then built, sealed
/// and published 0x8d5d1afa... in it at 07:45:06Z.
#[tokio::test]
async fn run1_a_timeout_in_the_view_means_no_build_no_seal_no_publication() {
    let Leader {
        mut orch,
        el,
        network,
    } = journal_leader(2, 1);
    assert!(orch.engine.is_current_leader());
    orch.engine.on_timeout().unwrap();
    assert_eq!(orch.engine.current_view(), 2, "no TC yet: still in view 2");
    assert!(matches!(
        orch.engine.may_propose(2),
        Err(ProposeRefusal::TimedOut { timeout_view: 2 })
    ));

    // No build.
    orch.do_trigger_payload_build(None).await;
    assert!(
        el.build_parents().is_empty(),
        "no build in a timed-out view"
    );
    assert!(
        !el.calls().iter().any(|(kind, _)| *kind == "journal_vote"),
        "no reservation in a timed-out view"
    );
    assert!(
        orch.timeout_view_diags
            .get(&2)
            .and_then(|diag| diag.build_start)
            .is_none(),
        "the engine was asked before the build started"
    );
    assert!(orch.next_build_at.is_none(), "no build retry is armed");

    // No seal.
    let pre_seal = B256::repeat_byte(0x8D);
    let mut answer = orch.publish_gate.register(pre_seal);
    assert!(!orch.handle_seal_check(ready(2, pre_seal, ReadyKind::SealCheck)));
    assert_eq!(answer.try_recv(), Ok(false), "the seal permit is refused");

    // No publication, no proposal: the emit path of a block built anyway.
    let (published, fed_back) = emit(&mut orch, &network, 2, B256::repeat_byte(0x8E)).await;
    assert!(published.is_empty(), "nothing left the node: {published:?}");
    assert!(!fed_back);
    assert!(proposals(&mut orch).is_empty());
    assert!(
        !el.new_payload_hashes().contains(&B256::repeat_byte(0x8E)),
        "the refused block is not imported (plain route: no local validation)"
    );
}

/// Control for run 1: without the Timeout the same leader builds, reserves
/// first, proposes and publishes.
#[tokio::test]
async fn control_a_fresh_leader_view_reserves_builds_proposes_and_publishes() {
    let Leader {
        mut orch,
        el,
        network,
    } = journal_leader(2, 1);
    orch.do_trigger_payload_build(None).await;
    assert_eq!(el.build_parents(), vec![PARENT]);
    assert_eq!(orch.engine.proposal_reserved_view(), 2);

    let block = B256::repeat_byte(0xC2);
    let (published, fed_back) = emit(&mut orch, &network, 2, block).await;
    assert!(published.contains(&"block_data"), "{published:?}");
    assert!(fed_back);
    assert_eq!(proposals(&mut orch), vec![(2, block)]);
    assert!(
        el.new_payload_hashes().contains(&block),
        "imported after the proposal"
    );
}

// ── the durable reservation precedes the build and the seal ────────────────

#[tokio::test]
async fn the_durable_reservation_precedes_the_build_and_the_proposal() {
    let Leader {
        mut orch,
        el,
        network,
    } = journal_leader(2, 1);
    orch.do_trigger_payload_build(None).await;
    let block = B256::repeat_byte(0xC3);
    let (published, _) = emit(&mut orch, &network, 2, block).await;
    assert!(!published.is_empty());
    let calls = el.calls();
    let position = |kind: &str, key: B256| calls.iter().position(|call| *call == (kind, key));
    let reserved = position("journal_vote", view_key(2)).expect("view 2 reserved");
    let built = position("build", PARENT).expect("built");
    let imported = position("new_payload", block).expect("imported");
    assert!(reserved < built, "reservation before the build: {calls:?}");
    assert!(built < imported, "{calls:?}");
    assert_eq!(
        calls
            .iter()
            .filter(|(kind, _)| *kind == "journal_vote")
            .count(),
        1,
        "the self-vote's durable record is the reservation: {calls:?}"
    );

    // Without the reservation the seal permit is refused.
    let Leader { mut orch, .. } = journal_leader(2, 1);
    let original = B256::repeat_byte(0x5E);
    let mut answer = orch.publish_gate.register(original);
    assert!(!orch.handle_seal_check(ready(2, original, ReadyKind::SealCheck)));
    assert_eq!(answer.try_recv(), Ok(false));
    assert!(orch.reserve_leader_view(2));
    let mut answer = orch.publish_gate.register(original);
    assert!(orch.handle_seal_check(ready(2, original, ReadyKind::SealCheck)));
    assert_eq!(answer.try_recv(), Ok(true));
}

// ── the engine refuses after the build ─────────────────────────────────────

/// The view was allowed when the build started; the Timeout fires while the
/// block is being built. Nothing is sealed or published.
#[tokio::test]
async fn the_engine_refusing_after_the_build_publishes_nothing() {
    let Leader {
        mut orch,
        el,
        network,
    } = journal_leader(2, 1);
    orch.do_trigger_payload_build(None).await;
    assert_eq!(el.build_parents(), vec![PARENT], "the build started");
    orch.engine.on_timeout().unwrap();

    let original = B256::repeat_byte(0x5F);
    let mut answer = orch.publish_gate.register(original);
    assert!(!orch.handle_seal_check(ready(2, original, ReadyKind::SealCheck)));
    assert_eq!(answer.try_recv(), Ok(false), "no seal after the timeout");

    let block = B256::repeat_byte(0xD2);
    let (published, fed_back) = emit(&mut orch, &network, 2, block).await;
    assert!(published.is_empty(), "nothing broadcast: {published:?}");
    assert!(!fed_back);
    assert!(proposals(&mut orch).is_empty());
    assert!(
        !el.new_payload_hashes().contains(&block),
        "not imported (plain route: no local validation)"
    );
    assert_eq!(orch.publish_gate.pending(), 0);
}

// ── run 2: restart from a journal with a reservation in V, floor F > V ────

/// mxcp1 09:07:22Z: restarted with the operator floor 14,702,208 and the
/// snapshot at view 14,702,201, key 3 built, sealed and published
/// 0x9b2d5d65... in view 14,702,201 again.
#[tokio::test]
async fn run2_restart_never_seals_at_or_below_the_journal_and_floor_and_proceeds_above() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    // ---- Before the crash: view 2 reserved (and its block sealed). ----
    {
        let vote_log = Arc::new(FileVoteLog::open(path.clone()).unwrap());
        let (engine, output_rx) = engine_at(2, 1, vote_log);
        let Leader { mut orch, el, .. } = leader(engine, output_rx);
        orch.do_trigger_payload_build(None).await;
        assert_eq!(el.build_parents(), vec![PARENT]);
    }
    let record = load_vote_log(&path).unwrap();
    assert_eq!(record.last_voted_view, 2, "the reservation is durable");

    // ---- Restart as bin/n42-node does: snapshot view 2, floor F = 9. ----
    let floor = 9;
    let restore = |view: u64| {
        let vote_log = Arc::new(FileVoteLog::open(path.clone()).unwrap());
        let (mut engine, output_rx) = engine_at(view, record.last_voted_view, vote_log);
        engine.set_proposal_floor(2);
        engine.set_timeout_floor(record.last_timeout_view);
        engine.set_vote_floor(floor);
        leader(engine, output_rx)
    };
    let Leader {
        mut orch,
        el,
        network,
    } = restore(2);
    assert!(orch.engine.may_propose(2).is_err());
    orch.do_trigger_payload_build(None).await;
    assert!(
        el.build_parents().is_empty(),
        "no build at V after the restart"
    );
    let mut answer = orch.publish_gate.register(B256::repeat_byte(0x9B));
    assert!(!orch.handle_seal_check(ready(2, B256::repeat_byte(0x9B), ReadyKind::SealCheck)));
    assert_eq!(answer.try_recv(), Ok(false), "no seal at V");
    let (published, _) = emit(&mut orch, &network, 2, B256::repeat_byte(0x9C)).await;
    assert!(published.is_empty(), "no publication at V: {published:?}");
    assert!(proposals(&mut orch).is_empty());
    assert_eq!(load_vote_log(&path).unwrap(), record, "nothing journalled");

    // The leader's views up to F stay refused (view 6 <= F = 9) ...
    let Leader { mut orch, el, .. } = restore(6);
    assert!(matches!(
        orch.engine.may_propose(6),
        Err(ProposeRefusal::BelowVoteFloor { floor: 9 })
    ));
    orch.do_trigger_payload_build(None).await;
    assert!(el.build_parents().is_empty());

    // ... and the next leader view above F (10) proceeds.
    let Leader {
        mut orch,
        el,
        network,
    } = restore(10);
    assert_eq!(orch.engine.may_propose(10), Ok(()));
    orch.do_trigger_payload_build(None).await;
    assert_eq!(el.build_parents(), vec![PARENT]);
    assert_eq!(
        load_vote_log(&path).unwrap().last_voted_view,
        10,
        "reserved"
    );
    let block = B256::repeat_byte(0x10);
    let (published, _) = emit(&mut orch, &network, 10, block).await;
    assert!(published.contains(&"block_data"), "{published:?}");
    assert_eq!(proposals(&mut orch), vec![(10, block)]);
}

// ── the leader's self-vote ─────────────────────────────────────────────────

#[tokio::test]
async fn the_self_vote_obeys_the_floor_and_follows_the_reservation() {
    // At the floor: no build, no proposal, no self-vote, nothing journalled.
    let Leader { mut orch, el, .. } = journal_leader(2, 1);
    orch.engine.set_vote_floor(2);
    orch.do_trigger_payload_build(None).await;
    assert!(el.build_parents().is_empty());
    assert!(!orch.handle_payload_build_ready(ready(
        2,
        B256::repeat_byte(0xF2),
        ReadyKind::Payload
    )));
    assert_eq!(
        orch.engine.last_voted_view(),
        1,
        "no self-vote at the floor"
    );
    assert!(!el.calls().iter().any(|(kind, _)| *kind == "journal_vote"));

    // Above the floor: the self-vote follows the durable reservation.
    let Leader { mut orch, el, .. } = journal_leader(2, 1);
    orch.engine.set_vote_floor(1);
    orch.do_trigger_payload_build(None).await;
    let reserved = el.calls().len();
    assert!(orch.handle_payload_build_ready(ready(2, B256::repeat_byte(0xF3), ReadyKind::Payload)));
    assert_eq!(orch.engine.last_voted_view(), 2, "the leader self-voted");
    assert_eq!(
        el.calls().len(),
        reserved,
        "no second vote write after the reservation"
    );
}

// ── H2 + Profile 1: the sealed path ───────────────────────────────────────

fn h2_p1() -> EmitRoute {
    EmitRoute {
        profile1_h2: true,
        after_seal: None,
        late_parent: None,
        header_qc: None,
    }
}

/// The leader's own validation cannot execute the sealed block (a hash that
/// BLOCKHASH asks for is not held here): no proposal, no copy leaves, nothing
/// is reported imported, and the block is not remembered as bad.
#[tokio::test]
async fn h2_p1_a_sealed_block_this_node_cannot_execute_is_not_proposed() {
    let Leader {
        mut orch,
        el,
        network,
    } = journal_leader(2, 1);
    orch.do_trigger_payload_build(None).await;
    let unknown = super::blockhash::UnknownHash::on_every_block(el);
    orch.el = Some(unknown.clone());
    let emitted = emit_with(&mut orch, &network, 2, B256::repeat_byte(0xE7), h2_p1()).await;
    let [sealed] = unknown.refused()[..] else {
        panic!("validated once: {:?}", unknown.refused());
    };
    assert_eq!(emitted.hash, None, "no proposal was asked for");
    assert!(emitted.published.is_empty(), "{:?}", emitted.published);
    assert!(!emitted.fed_back);
    assert!(proposals(&mut orch).is_empty());
    assert!(orch.eager_import_done_rx.try_recv().is_err());
    assert!(!orch.bad_blocks.should_skip(sealed, "test"));
}

/// Control: the sealed block is validated locally, proposed, then
/// published (Gov5 copy included) and reported imported.
#[tokio::test]
async fn h2_p1_a_sealed_block_is_published_and_reported_only_after_the_proposal() {
    let Leader {
        mut orch,
        el,
        network,
    } = journal_leader(2, 1);
    orch.do_trigger_payload_build(None).await;
    let emitted = emit_with(&mut orch, &network, 2, B256::repeat_byte(0xE1), h2_p1()).await;
    assert_eq!(emitted.seals, vec![(B256::repeat_byte(0xE1), true)]);
    let sealed = emitted
        .hash
        .expect("the sealed block asked for its proposal");
    assert_ne!(sealed, B256::repeat_byte(0xE1), "the header was sealed");
    assert_eq!(proposals(&mut orch), vec![(2, sealed)]);
    assert!(
        emitted.published.contains(&"block_data"),
        "{:?}",
        emitted.published
    );
    assert!(
        emitted.published.contains(&"gov5_block"),
        "{:?}",
        emitted.published
    );
    assert!(
        el.new_payload_hashes().contains(&sealed),
        "validated locally"
    );
    let reported = orch
        .eager_import_done_rx
        .try_recv()
        .expect("reported after the permit");
    assert_eq!(reported.0, sealed);
    assert!(
        n42_consensus::servable_gov5_native_header_rlp(&sealed).is_some(),
        "served once proposed"
    );
}

/// The Timeout fires between the seal and the proposal: the sealed block
/// sits only in the local tree. Nothing leaves (no block data, no Gov5
/// copy, so it never enters the by-hash serving cache), nothing reports it
/// imported, and it is never made canonical (no forkchoice names it), so the
/// canonical-only by-hash and range readers cannot serve it either.
#[tokio::test]
async fn h2_p1_a_refused_sealed_block_never_leaves_is_never_reported_or_served() {
    let Leader {
        mut orch,
        el,
        network,
    } = journal_leader(2, 1);
    orch.do_trigger_payload_build(None).await;
    let route = EmitRoute {
        profile1_h2: true,
        after_seal: Some(|orch| {
            orch.engine.on_timeout().unwrap();
        }),
        late_parent: None,
        header_qc: None,
    };
    let emitted = emit_with(&mut orch, &network, 2, B256::repeat_byte(0xE2), route).await;
    assert_eq!(emitted.seals, vec![(B256::repeat_byte(0xE2), true)]);
    let sealed = emitted
        .hash
        .expect("the sealed block asked for its proposal");
    assert!(
        el.new_payload_hashes().contains(&sealed),
        "validated locally"
    );
    assert!(
        emitted.published.is_empty(),
        "nothing left: {:?}",
        emitted.published
    );
    assert!(!emitted.fed_back);
    assert!(proposals(&mut orch).is_empty());
    assert!(
        orch.eager_import_done_rx.try_recv().is_err(),
        "the refused block is not reported imported"
    );
    assert!(!el.fcu_heads().contains(&sealed), "never canonical");
    assert!(
        !el.build_forkchoices()
            .iter()
            .any(|(head, _, _)| *head == sealed),
        "never a build head"
    );
}

/// One seal per key per view, within the process too: the first sealed
/// block's emit fails after the seal (its local validation is not Valid),
/// and a rebuild in the same view is neither started nor sealed.
#[tokio::test]
async fn h2_p1_a_failed_emit_after_the_seal_never_seals_a_second_block_in_the_view() {
    let el = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Invalid {
            validation_error: "test".to_string(),
        },
        PayloadStatusEnum::Valid,
    ));
    let journal = Arc::new(SharedJournal {
        calls: el.calls.clone(),
    });
    let (engine, output_rx) = engine_at(2, 1, journal);
    let Leader {
        mut orch, network, ..
    } = leader(engine, output_rx);
    orch.el = Some(el.clone());
    orch.do_trigger_payload_build(None).await;
    let first = B256::repeat_byte(0xB1);
    let emitted = emit_with(&mut orch, &network, 2, first, h2_p1()).await;
    assert_eq!(emitted.seals, vec![(first, true)], "B1 was sealed");
    assert_eq!(emitted.hash, None, "B1's emit ended before its proposal");
    assert!(emitted.published.is_empty());
    assert_eq!(orch.engine.sealed_in(2), Some(first));

    // The same-view rebuild (build-timer retry, deferred-finalization
    // trigger) does not start ...
    orch.building_on_parent = None;
    orch.next_build_at = None;
    let builds = el.build_parents().len();
    orch.do_trigger_payload_build(None).await;
    assert_eq!(
        el.build_parents().len(),
        builds,
        "no rebuild in a sealed view"
    );
    // ... and a second built block is not sealed.
    let second = B256::repeat_byte(0xB2);
    let emitted = emit_with(&mut orch, &network, 2, second, h2_p1()).await;
    assert_eq!(
        emitted.seals,
        vec![(second, false)],
        "no second seal in view 2"
    );
    assert_eq!(emitted.hash, None);
    assert!(emitted.published.is_empty());
    assert!(proposals(&mut orch).is_empty());
}

/// Refused view: the sealed hash is not obtainable from this node by any
/// interface the harness reaches.
/// - network: no block data (direct or gossip), no blob sidecar, no Gov5
///   copy, which is the only way this node's own block enters the
///   `block_by_hash/1` serving cache;
/// - canonical readers (`block_by_hash/1` fallback, `bodies_by_range/2`,
///   `commit_qc/1`, eth_getBlockByHash/Number, debug_*): the block is never a
///   forkchoice head, and they serve canonical blocks only;
/// - `n42_nativeHeader` and every other lookup of the header: forgotten;
/// - state sync (committed blocks), the block journal (fed only by the
///   leader's own copy), the received-block-data cache: absent.
#[tokio::test]
async fn refused_view_the_sealed_hash_is_not_obtainable_by_any_interface() {
    let Leader {
        mut orch,
        el,
        network,
    } = journal_leader(2, 1);
    orch.do_trigger_payload_build(None).await;
    let route = EmitRoute {
        profile1_h2: true,
        after_seal: Some(|orch| {
            orch.engine.on_timeout().unwrap();
        }),
        late_parent: None,
        header_qc: None,
    };
    let emitted = emit_with(&mut orch, &network, 2, B256::repeat_byte(0xE3), route).await;
    let sealed = emitted.hash.expect("sealed");
    assert!(emitted.published.is_empty(), "{:?}", emitted.published);
    assert!(!emitted.fed_back, "the block journal never received it");
    assert!(!el.fcu_heads().contains(&sealed));
    assert!(
        !el.build_forkchoices()
            .iter()
            .any(|(head, _, _)| *head == sealed)
    );
    assert!(n42_consensus::servable_gov5_native_header_rlp(&sealed).is_none());
    assert!(
        n42_consensus::gov5_native_header_rlp(&sealed).is_none(),
        "the sealed header is forgotten"
    );
    assert!(
        !orch
            .committed_blocks
            .iter()
            .any(|block| block.block_hash == sealed)
    );
    assert!(!orch.pending_block_data.contains_key(&sealed));
    assert!(proposals(&mut orch).is_empty());
}

/// The seal permit of an emit that ends before the seal (the parent's
/// execution result is not filed yet) is released: the retry in the same view
/// once the parent is executed seals exactly one block, which is proposed and
/// published.
#[tokio::test]
async fn h2_p1_a_late_parent_result_releases_the_seal_and_the_retry_seals_once() {
    // Locked on a parent of its own: executed-field filings are
    // process-wide and other tests file PARENT's.
    let late_parent = B256::repeat_byte(0xC4);
    let el = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    let journal = Arc::new(SharedJournal {
        calls: el.calls.clone(),
    });
    let (engine, output_rx) = engine_on(late_parent, 2, 1, journal);
    let Leader {
        mut orch, network, ..
    } = leader(engine, output_rx);
    orch.el = Some(el.clone());
    orch.head_block_hash = late_parent;
    let route = || EmitRoute {
        profile1_h2: true,
        after_seal: None,
        late_parent: Some(late_parent),
        header_qc: None,
    };
    orch.do_trigger_payload_build(None).await;
    let first = B256::repeat_byte(0xC1);
    let emitted = emit_with(&mut orch, &network, 2, first, route()).await;
    assert_eq!(emitted.seals, vec![(first, true)], "the permit was granted");
    assert_eq!(
        emitted.hash, None,
        "nothing sealed without the parent result"
    );
    assert!(emitted.published.is_empty());
    assert_eq!(
        orch.engine.sealed_in(2),
        None,
        "the unused permit is released"
    );

    // The parent is executed; the pacemaker's retry in view 2.
    file_parent_result(late_parent);
    orch.building_on_parent = None;
    orch.next_build_at = None;
    let builds = el.build_parents().len();
    orch.do_trigger_payload_build(None).await;
    assert_eq!(el.build_parents().len(), builds + 1, "the retry builds");
    let second = B256::repeat_byte(0xC2);
    let emitted = emit_with(&mut orch, &network, 2, second, route()).await;
    assert_eq!(emitted.seals, vec![(second, true)]);
    let sealed = emitted.hash.expect("the retry is sealed and proposed");
    assert_eq!(orch.engine.proposed_block(2), Some(sealed));
    assert!(
        emitted.published.contains(&"block_direct") || emitted.published.contains(&"block_data"),
        "{:?}",
        emitted.published
    );
    let proposed = proposals(&mut orch);
    assert_eq!(proposed.len(), 1, "exactly one proposal in view 2");
    // The view's mark is final: it is never released, so no third block is
    // sealed in view 2.
    assert!(!orch.engine.abort_seal(2, second));
    assert_eq!(orch.engine.sealed_in(2), Some(second));
    assert!(orch.engine.grant_seal(2, B256::repeat_byte(0xC3)).is_err());
}

/// The seal mark is confirmed the moment a header signature exists, before
/// the sealed header is remembered anywhere: a signing call that fails
/// right after the signature leaves no header behind it could not confirm.
#[test]
fn the_signature_is_reported_before_the_header_is_remembered() {
    file_parent_result(PARENT);
    let carried = n42_consensus::executed_fields(&PARENT).unwrap();
    let execution = profile1_payload(PARENT, B256::repeat_byte(0xD1));
    let key = test_key(ME);
    let seal = |on_signed: &mut dyn FnMut()| {
        n42_network::seal_built_payload_for_profile1_signed(
            &execution,
            2,
            None,
            &carried,
            B256::ZERO,
            &key,
            on_signed,
        )
    };
    let mut signed = 0;
    let built = seal(&mut || signed += 1).expect("sealed");
    assert_eq!(signed, 1, "reported once");
    // The BLS seal is deterministic: the same inputs sign the same header.
    let hash = built.header.hash();
    n42_consensus::forget_withheld_gov5_native_header(&hash);
    assert!(n42_consensus::gov5_native_header_rlp(&hash).is_none());
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        seal(&mut || panic!("fails right after the signature"))
    }));
    assert!(failed.is_err());
    assert!(
        n42_consensus::gov5_native_header_rlp(&hash).is_none(),
        "the header was remembered before the signature was reported"
    );
}

/// After a confirmed seal no permit is granted in the view again, for the
/// same built block too: its retry would sign a header with the QC current
/// then, a second header in the view.
#[tokio::test]
async fn h2_p1_a_confirmed_seal_is_never_granted_again_for_the_same_built_block() {
    let el = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Invalid {
            validation_error: "test".to_string(),
        },
        PayloadStatusEnum::Valid,
    ));
    let journal = Arc::new(SharedJournal {
        calls: el.calls.clone(),
    });
    let (engine, output_rx) = engine_at(2, 1, journal);
    let Leader {
        mut orch, network, ..
    } = leader(engine, output_rx);
    orch.el = Some(el.clone());
    orch.do_trigger_payload_build(None).await;
    let block = B256::repeat_byte(0xD2);
    let emitted = emit_with(&mut orch, &network, 2, block, h2_p1()).await;
    assert_eq!(emitted.seals, vec![(block, true)], "sealed once");
    assert_eq!(emitted.hash, None, "its emit ended before the proposal");
    assert_eq!(orch.engine.sealed_in(2), Some(block));

    // The same built block again (the same payload, a retry of its emit).
    let emitted = emit_with(&mut orch, &network, 2, block, h2_p1()).await;
    assert_eq!(emitted.seals, vec![(block, false)], "no second seal");
    assert_eq!(emitted.hash, None);
    assert!(emitted.published.is_empty());
    assert!(proposals(&mut orch).is_empty());
}

/// A header QC on [`PARENT`] from view 1, its wire marked by `tag`.
fn parent_qc(tag: u8) -> n42_network::Gov5HeaderQc {
    n42_network::Gov5HeaderQc {
        view: 1,
        block_hash: PARENT,
        wire: vec![tag; 48],
    }
}

/// The leader retries its emit in a sealed view with a different header QC
/// (a newer QC arrived after the first seal): the retry would sign a
/// different header, so the confirmed mark refuses it, for the same built
/// block and for a rebuilt one.
#[tokio::test]
async fn h2_p1_a_retry_with_a_different_qc_is_not_sealed_again() {
    // The two QCs embed into two different headers for the same payload.
    file_parent_result(PARENT);
    let carried = n42_consensus::executed_fields(&PARENT).unwrap();
    let execution = profile1_payload(PARENT, B256::repeat_byte(0xE0));
    let key = test_key(ME);
    let header = |qc: &n42_network::Gov5HeaderQc| {
        let hash = n42_network::seal_built_payload_for_profile1_signed(
            &execution,
            2,
            Some(qc),
            &carried,
            B256::ZERO,
            &key,
            || {},
        )
        .expect("sealed")
        .header
        .hash();
        n42_consensus::forget_withheld_gov5_native_header(&hash);
        hash
    };
    assert_ne!(header(&parent_qc(0xA1)), header(&parent_qc(0xA2)));

    let el = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Invalid {
            validation_error: "test".to_string(),
        },
        PayloadStatusEnum::Valid,
    ));
    let journal = Arc::new(SharedJournal {
        calls: el.calls.clone(),
    });
    let (engine, output_rx) = engine_at(2, 1, journal);
    let Leader {
        mut orch, network, ..
    } = leader(engine, output_rx);
    orch.el = Some(el.clone());
    orch.do_trigger_payload_build(None).await;
    let route = |tag| EmitRoute {
        header_qc: Some(parent_qc(tag)),
        ..h2_p1()
    };
    let block = B256::repeat_byte(0xE1);
    let emitted = emit_with(&mut orch, &network, 2, block, route(0xA1)).await;
    assert_eq!(emitted.seals, vec![(block, true)], "sealed once");
    assert_eq!(emitted.hash, None, "its emit ended before the proposal");
    assert_eq!(orch.engine.sealed_in(2), Some(block));

    // The same built block with a different QC.
    let emitted = emit_with(&mut orch, &network, 2, block, route(0xA2)).await;
    assert_eq!(emitted.seals, vec![(block, false)], "no second signature");
    assert_eq!(emitted.hash, None);
    // A rebuilt block with a different QC.
    let rebuilt = B256::repeat_byte(0xE2);
    let emitted = emit_with(&mut orch, &network, 2, rebuilt, route(0xA3)).await;
    assert_eq!(emitted.seals, vec![(rebuilt, false)], "no second signature");
    assert_eq!(emitted.hash, None);
    assert!(emitted.published.is_empty());
    assert!(proposals(&mut orch).is_empty());
    assert_eq!(orch.engine.sealed_in(2), Some(block), "the first mark stays");
    assert_eq!(
        orch.engine.grant_seal(2, rebuilt),
        Err(ProposeRefusal::AlreadySealed { block })
    );
}

/// A block sealed in one view of a tenure whose proposal was refused there is
/// not proposed in the next view, also when it is reported late: that view
/// seals and proposes a block of its own.
#[tokio::test]
async fn h2_p1_a_block_sealed_in_an_earlier_view_is_not_proposed_again() {
    let (lines, _guard) = super::log_lines::LogLines::listen("own signature kind=seal ");
    let Leader {
        mut orch, network, ..
    } = journal_leader(8, 7);
    // Validator 2 leads views 8 to 11.
    orch.engine
        .set_leader_schedule(n42_consensus::LeaderSchedule {
            tenure: 4,
            rotate_on_timeout_from: None,
        });
    orch.do_trigger_payload_build(None).await;
    let route = EmitRoute {
        after_seal: Some(|orch| orch.engine.on_timeout().unwrap()),
        ..h2_p1()
    };
    let first = B256::repeat_byte(0xA8);
    let emitted = emit_with(&mut orch, &network, 8, first, route).await;
    assert_eq!(emitted.seals, vec![(first, true)]);
    let sealed = emitted
        .hash
        .expect("the sealed block asked for its proposal");
    for sender in [0, 1, 3] {
        let message = n42_consensus::protocol::quorum::timeout_signing_message(8);
        let timeout = n42_primitives::consensus::TimeoutMessage {
            view: 8,
            high_qc: QuorumCertificate::genesis(),
            sender,
            signature: test_key(sender as u8).sign(&message),
        };
        let event = n42_consensus::ConsensusEvent::Message(ConsensusMessage::Timeout(timeout));
        let _ = orch.engine.process_event(event);
    }
    assert_eq!(orch.engine.current_view(), 9);
    assert!(orch.engine.is_current_leader());

    assert!(!orch.handle_payload_build_ready(ready(8, sealed, ReadyKind::Payload)));
    let mut answer = orch.publish_gate.register(first);
    assert!(!orch.handle_seal_check(ready(8, first, ReadyKind::SealCheck)));
    assert_eq!(answer.try_recv(), Ok(false));
    assert!(proposals(&mut orch).is_empty());

    orch.do_trigger_payload_build(None).await;
    let second = B256::repeat_byte(0xA9);
    let emitted = emit_with(&mut orch, &network, 9, second, h2_p1()).await;
    assert_eq!(emitted.seals, vec![(second, true)]);
    let own = emitted.hash.expect("sealed in view 9");
    assert_ne!(own, sealed);
    assert_eq!(proposals(&mut orch), vec![(9, own)]);

    // Each seal has its line, and the refused one has none.
    let lines = lines.take();
    let want = [(8, sealed), (9, own)];
    assert_eq!(lines.len(), want.len(), "{lines:?}");
    for (line, (view, block)) in lines.iter().zip(want) {
        assert!(
            line.contains(&format!("view={view} block={block}")),
            "{line}"
        );
    }
}
