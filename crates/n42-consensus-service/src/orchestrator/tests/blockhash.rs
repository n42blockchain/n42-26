//! The orchestrator's side of an unknown BLOCKHASH (reth patch 23). A node
//! that does not hold a hash of the 256-block window cannot execute the block
//! that asks for it; the engine answers `newPayload` with an error, not with
//! INVALID (`n42-node`'s `tests/blockhash_unknown.rs`). Every import road
//! must take that as "not executed here": the block is not remembered as bad,
//! nothing halts, nothing is reported imported (the only thing that releases
//! a Round-1 vote), the head stays, and the block imports once it can.

use super::*;
use crate::range_catchup::ReadyBlock;
use n42_chainspec::profile1::profile1_chain_spec;
use std::collections::HashSet;

/// The engine's answer, as `tests/blockhash_unknown.rs` reads it there.
const UNKNOWN_HASH: &str = "internal EVM error occurred when executing transaction \
     0x46731aa0fc490654218da454af793dd0504c8b4ae670997bf8182b0d4a05d8eb: \
     database error: no header found for Number(1)";

/// An execution layer that cannot execute the blocks in `unknown`.
pub(super) struct UnknownHash {
    inner: Arc<dyn ExecutionLayer>,
    unknown: Mutex<HashSet<B256>>,
    /// No block can be executed.
    every: bool,
    /// The blocks answered with the error, in order.
    refused: Mutex<Vec<B256>>,
}

impl UnknownHash {
    fn on(inner: Arc<dyn ExecutionLayer>, unknown: impl IntoIterator<Item = B256>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            unknown: Mutex::new(unknown.into_iter().collect()),
            every: false,
            refused: Mutex::default(),
        })
    }

    pub(super) fn on_every_block(inner: Arc<dyn ExecutionLayer>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            unknown: Mutex::default(),
            every: true,
            refused: Mutex::default(),
        })
    }

    /// The header arrived: every block can be executed.
    fn learn(&self) {
        self.unknown.lock().unwrap().clear();
    }

    pub(super) fn refused(&self) -> Vec<B256> {
        self.refused.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ExecutionLayer for UnknownHash {
    async fn new_payload(
        &self,
        payload: ExecutionData,
    ) -> Result<PayloadStatus, crate::el::ElError> {
        let hash = payload.block_hash();
        if self.every || self.unknown.lock().unwrap().contains(&hash) {
            self.refused.lock().unwrap().push(hash);
            return Err(crate::el::ElError(UNKNOWN_HASH.into()));
        }
        self.inner.new_payload(payload).await
    }

    async fn fork_choice_updated(
        &self,
        state: ForkchoiceState,
    ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
        self.inner.fork_choice_updated(state).await
    }

    async fn fork_choice_updated_with_attrs(
        &self,
        state: ForkchoiceState,
        attrs: PayloadAttributes,
    ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
        self.inner
            .fork_choice_updated_with_attrs(state, attrs)
            .await
    }

    async fn resolve_payload(
        &self,
        id: PayloadId,
        kind: crate::el::ResolveKind,
    ) -> Option<Result<crate::el::BuiltBlock, crate::el::ElError>> {
        self.inner.resolve_payload(id, kind).await
    }
}

const HEAD: B256 = B256::repeat_byte(0x5A);

struct Member {
    orch: ConsensusService,
    el: Arc<UnknownHash>,
    mock: Arc<MockExecutionLayer>,
    halt: Arc<crate::halt::Halt>,
}

fn testdata(file: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1")
        .join(file);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A Profile-1 member with a halt latch, its head at [`HEAD`].
fn member(unknown: impl IntoIterator<Item = B256>) -> Member {
    let (_, config, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
    let gate = crate::profile1_header::Profile1ImportGate::new(&config, genesis).unwrap();
    let (engine, output_rx) = make_test_engine();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let halt = Arc::new(crate::halt::Halt::in_memory());
    let mut orch = ConsensusService::new(
        engine,
        Arc::new(MockConsensusNetwork::default()),
        net_event_rx,
        output_rx,
    )
    .with_profile1_gate(gate)
    .with_halt(halt.clone());
    let mock = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    let el = UnknownHash::on(mock.clone(), unknown);
    orch.el = Some(el.clone());
    orch.async_finalize_fcu = false;
    orch.head_block_hash = HEAD;
    Member {
        orch,
        el,
        mock,
        halt,
    }
}

impl Member {
    /// Nothing of `block` is left behind but the wish for it.
    #[track_caller]
    fn assert_no_verdict(&self, block: B256, head: B256) {
        assert!(self.el.refused().contains(&block), "it was tried");
        assert!(
            !self.orch.bad_blocks.should_skip(block, "test"),
            "not remembered as bad"
        );
        assert!(!self.halt.is_halted(), "no halt");
        assert_eq!(self.orch.head_block_hash, head, "the head stays");
        assert!(
            !self.mock.fcu_heads().contains(&block),
            "not made canonical"
        );
    }

    async fn next_import(&mut self) -> Option<ImportDone> {
        tokio::time::timeout(Duration::from_secs(5), self.orch.import_done_rx.recv())
            .await
            .expect("the background import ends")
    }
}

/// V1's block 1 and its parent, the genesis of [`member`]'s gate: a block the
/// header gate admits, whose parent's result is this node's own (so E12 has
/// nothing to say). Returns `(block, parent, block data)`.
fn profile1_block(member: &mut Member) -> (B256, B256, Vec<u8>) {
    let v1 = testdata("header_profile_v1.json");
    let raw = alloy_primitives::hex::decode(v1["headers"][0]["rlp"].as_str().unwrap()).unwrap();
    let header = n42_chainspec::profile1::Profile1Header::decode(&raw).unwrap();
    n42_consensus::remember_gov5_native_header(&raw);
    let parent = header.header.parent_hash;
    n42_consensus::remember_executed_fields(
        parent,
        n42_consensus::ExecutedFields::carried_by(&header.header),
    )
    .unwrap();
    member.orch.head_block_hash = parent;
    let block = header.hash();
    member.el.unknown.lock().unwrap().insert(block);
    let mut broadcast: BlockDataBroadcast =
        bincode::deserialize(&test_block_data(parent, block, 1)).unwrap();
    broadcast.native_header_rlp = Some(raw);
    (block, parent, bincode::serialize(&broadcast).unwrap())
}

/// A live proposal's block: no import is reported, so no Round-1 vote; its
/// data stays for the commit, whose background import tries again.
#[tokio::test]
async fn a_live_block_is_not_voted_for_and_imports_after_its_commit() {
    let block = B256::repeat_byte(0x61);
    let Member {
        mut orch,
        el,
        mock,
        halt,
    } = member([block]);
    // The live road is the same with and without a header gate.
    orch.profile1 = None;
    orch.handle_block_data(test_block_data_at_number(HEAD, block, 1, 1))
        .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while el.refused().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the eager import ran");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), orch.eager_import_done_rx.recv())
            .await
            .is_err(),
        "nothing is reported imported"
    );
    assert!(orch.pending_block_data.contains_key(&block), "kept");
    let mut member = Member {
        orch,
        el,
        mock,
        halt,
    };
    member.assert_no_verdict(block, HEAD);

    member.el.learn();
    // The others' votes committed it.
    member
        .orch
        .handle_block_committed(1, block, test_commit_qc(1, block), None)
        .await;
    member.orch.handle_commit_execution_timeout(1, block);
    let (hash, view, outcome, timestamp) = member.next_import().await.unwrap();
    assert_eq!((hash, view), (block, 1));
    assert!(outcome == ImportOutcome::Valid);
    member
        .orch
        .handle_import_done(hash, view, outcome, timestamp)
        .await;
    assert_eq!(member.orch.head_block_hash, block);
}

/// A committed block on Profile 1: the commit stands, the node neither halts
/// (E12) nor moves its head, and the next import of the block takes it.
#[tokio::test]
async fn a_committed_block_halts_nothing_and_is_imported_by_the_next_try() {
    let mut member = member([]);
    let (block, parent, data) = profile1_block(&mut member);
    member
        .orch
        .pending_block_data
        .insert(block, data.clone().into());
    member
        .orch
        .handle_engine_output(EngineOutput::BlockCommitted {
            view: 1,
            block_hash: block,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;
    member.orch.handle_commit_execution_timeout(1, block);
    let (hash, view, outcome, timestamp) = member.next_import().await.unwrap();
    assert_eq!((hash, view), (block, 1));
    assert!(
        outcome == ImportOutcome::Syncing,
        "retryable, not a verdict"
    );
    member
        .orch
        .handle_import_done(hash, view, outcome, timestamp)
        .await;
    member.assert_no_verdict(block, parent);

    // Catch-up brings it again.
    member.el.learn();
    let again = bincode::deserialize(&data).unwrap();
    assert!(member.orch.import_and_notify(again).await);
    assert_eq!(member.orch.head_block_hash, block);
    assert!(!member.halt.is_halted());
}

/// The sync response's import.
#[tokio::test]
async fn a_synced_block_is_taken_from_the_next_response() {
    let mut member = member([]);
    let (block, parent, data) = profile1_block(&mut member);
    let broadcast = || -> BlockDataBroadcast { bincode::deserialize(&data).unwrap() };
    assert!(!member.orch.import_and_notify(broadcast()).await);
    member.assert_no_verdict(block, parent);
    member.el.learn();
    assert!(member.orch.import_and_notify(broadcast()).await);
    assert_eq!(member.orch.head_block_hash, block);
}

/// The authenticated catch-up import: the ancestry release, the serial range
/// import and the CP1 next block go through it.
#[tokio::test(flavor = "current_thread")]
async fn a_catchup_block_is_taken_when_it_comes_again() {
    let (mut orch, mock, blocks) = epoch_catchup_fixture(1);
    let head = orch.head_block_hash;
    let (block, view, rlp) = blocks[0].clone();
    let el = UnknownHash::on(mock.clone(), [block]);
    orch.el = Some(el.clone());
    for known in [false, true] {
        if known {
            el.learn();
        }
        let imported = orch
            .import_h2_v4_catchup_block(
                n42_network::PeerId::random(),
                n42_network::decode_gov5_block_rlp(&rlp).unwrap(),
                view,
                true,
            )
            .await;
        assert_eq!(imported, known);
        assert!(!orch.bad_blocks.should_skip(block, "test"));
        assert_eq!(orch.head_block_hash, if known { block } else { head });
    }
    assert_eq!(el.refused(), vec![block]);
}

/// A range batch, serial and pipelined: it ends before the block, the blocks
/// below it stay imported, and the rest imports from the block on.
#[tokio::test(flavor = "current_thread")]
async fn a_range_batch_stops_before_the_block_and_goes_on_from_it() {
    for pipelined in [false, true] {
        let (mut orch, mock, blocks) = epoch_catchup_fixture(5);
        let halt = Arc::new(crate::halt::Halt::in_memory());
        orch = orch.with_halt(halt.clone());
        let block = blocks[2].0;
        let el = UnknownHash::on(mock.clone(), [block]);
        orch.el = Some(el.clone());
        let source = n42_network::PeerId::random();
        let mut parent = orch.head_block_hash;
        let ready: Vec<_> = blocks
            .iter()
            .map(|(hash, number, rlp)| ReadyBlock {
                source,
                number: *number,
                hash: *hash,
                parent: std::mem::replace(&mut parent, *hash),
                view: *number,
                rlp: rlp.clone(),
                loose_only: false,
            })
            .collect();
        let rest = ready[2..].to_vec();
        let now = std::time::Instant::now();
        let (end, imported) = if pipelined {
            orch.import_range_batch_pipelined(ready, now).await
        } else {
            orch.import_range_batch_serial(ready, now).await
        };
        assert!(matches!(end, range_import::BatchEnd::Return), "retried");
        assert_eq!(imported, 2, "pipelined {pipelined}");
        assert_eq!(orch.head_block_hash, blocks[1].0);
        assert!(!orch.bad_blocks.should_skip(block, "test"));
        assert!(!halt.is_halted());
        assert_eq!(el.refused(), vec![block]);
        assert!(!mock.new_payload_hashes().contains(&blocks[3].0));

        el.learn();
        let (end, imported) = if pipelined {
            orch.import_range_batch_pipelined(rest, now).await
        } else {
            orch.import_range_batch_serial(rest, now).await
        };
        assert!(matches!(end, range_import::BatchEnd::Done));
        assert_eq!(imported, 3);
        assert_eq!(orch.head_block_hash, blocks[4].0);
    }
}

/// The range client over the whole road: the failed block is fetched again
/// and the head reaches the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_range_client_fetches_the_block_again_and_reaches_the_target() {
    for depth in [0, 4] {
        let engine = Arc::new(TimedEngine::default());
        let (mut orch, network, peer, chain) =
            range_pipeline_orchestrator(100, 1, engine.clone(), depth).await;
        let block = chain[9].0;
        let el = UnknownHash::on(engine, [block]);
        orch.el = Some(el.clone());
        orch.drive_range_catchup().await;
        let requests = network.range_requests.lock().unwrap().clone();
        for (_, start, count) in requests {
            let rlps = chain[(start - 1) as usize..(start - 1 + count) as usize]
                .iter()
                .map(|(_, rlp)| rlp.clone())
                .collect();
            deliver_range_reply(&mut orch, peer, start, rlps).await;
        }
        assert_eq!(el.refused().first(), Some(&block), "depth {depth}");
        assert_eq!(orch.head_block_number, 9);
        assert!(orch.range_catchup.is_active(), "the client goes on");
        assert!(!orch.bad_blocks.should_skip(block, "test"));

        el.learn();
        run_range_catchup(&mut orch, &network, peer, &chain, 100, 200).await;
        assert_eq!(orch.head_block_number, 100, "depth {depth}");
    }
}
