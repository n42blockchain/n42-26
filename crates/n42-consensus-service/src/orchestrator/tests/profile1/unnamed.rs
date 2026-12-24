//! Several valid blocks of one view are pushed at a member; the tests count
//! what its execution layer starts.

use super::*;
use crate::orchestrator::unnamed::HeldBody;
use n42_chainspec::profile1::profile1_extra;
use n42_consensus::LeaderSchedule;
use n42_primitives::BlsSecretKey;
use n42_primitives::consensus::Proposal;

/// Blocks ahead of the clock.
mod early;

/// An execution layer that records the start of every `new_payload` and, when
/// closed, does not finish it. `checks` holds up the look at the bytes. As
/// reth does, it answers Syncing for a block whose parent it has not finished.
struct CountingEl {
    finished: Mutex<HashSet<B256>>,
    syncing: Mutex<Vec<B256>>,
    started: Mutex<Vec<B256>>,
    open: tokio::sync::watch::Sender<bool>,
    checks: tokio::sync::watch::Sender<bool>,
}

impl CountingEl {
    fn new(open: bool) -> Arc<Self> {
        Arc::new(Self {
            finished: Mutex::new([identity().genesis_hash].into()),
            syncing: Mutex::default(),
            started: Mutex::default(),
            open: tokio::sync::watch::channel(open).0,
            checks: tokio::sync::watch::channel(true).0,
        })
    }

    fn started(&self) -> Vec<B256> {
        self.started.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ExecutionLayer for CountingEl {
    async fn new_payload(
        &self,
        payload: ExecutionData,
    ) -> Result<PayloadStatus, crate::el::ElError> {
        let hash = payload.payload.block_hash();
        self.started.lock().unwrap().push(hash);
        let parent = payload.payload.parent_hash();
        if !self.finished.lock().unwrap().contains(&parent) {
            self.syncing.lock().unwrap().push(hash);
            return Ok(PayloadStatus::from_status(PayloadStatusEnum::Syncing));
        }
        let _ = self.open.subscribe().wait_for(|open| *open).await;
        self.finished.lock().unwrap().insert(hash);
        Ok(PayloadStatus::from_status(PayloadStatusEnum::Valid))
    }

    /// As `DeferredChecker::is_its_block`, which knows `declared`'s bytes by
    /// their header.
    async fn payload_is_its_block(&self, payload: &ExecutionData) -> bool {
        let _ = self.checks.subscribe().wait_for(|open| *open).await;
        payload.payload.timestamp() != FORGED_TIME
    }

    async fn fork_choice_updated(
        &self,
        _state: ForkchoiceState,
    ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
        Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
    }

    async fn fork_choice_updated_with_attrs(
        &self,
        _state: ForkchoiceState,
        _attrs: PayloadAttributes,
    ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
        Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
    }

    async fn resolve_payload(
        &self,
        _id: PayloadId,
        _kind: crate::el::ResolveKind,
    ) -> Option<Result<crate::el::BuiltBlock, crate::el::ElError>> {
        None
    }
}

/// Member 3 of the V1 committee in `view`, and the leaders' keys.
struct Fleet {
    f: V1,
    keys: Vec<BlsSecretKey>,
    addresses: Vec<Address>,
    genesis: Profile1Header,
    tenure: u64,
    orch: ConsensusService,
    network: MockConsensusNetwork,
    el: Arc<CountingEl>,
    peer: PeerId,
}

const ME: u32 = 3;
/// The time in a payload that only declares its block's hash.
const FORGED_TIME: u64 = 0x29a;

/// V1's genesis, so that a block on it extends the genesis certificate.
fn identity() -> n42_network::h2_v4::H2V4ChainIdentity {
    let (_, _, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
    n42_network::h2_v4::H2V4ChainIdentity {
        chain_id: 42,
        genesis_hash: genesis.hash(),
    }
}

fn fleet(view: u64, tenure: u64, el_open: bool) -> Fleet {
    let (f, gate) = v1();
    let (_, _, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
    let members = f.vector["validators"].as_array().unwrap();
    let keys: Vec<_> = members
        .iter()
        .map(|member| {
            let key: [u8; 32] = raw(&member["blsSecretKey"]).try_into().unwrap();
            BlsSecretKey::from_bytes(&key).unwrap()
        })
        .collect();
    let addresses: Vec<Address> = members
        .iter()
        .map(|member| member["address"].as_str().unwrap().parse().unwrap())
        .collect();
    let infos: Vec<_> = keys
        .iter()
        .zip(&addresses)
        .map(|(key, address)| ValidatorInfo {
            address: *address,
            bls_public_key: key.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut engine = ConsensusEngine::with_recovered_state(
        ME,
        keys[ME as usize].clone(),
        EpochManager::new(ValidatorSet::new(&infos, 1)),
        60_000,
        120_000,
        output_tx,
        view,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        0,
    );
    engine.set_leader_schedule(LeaderSchedule {
        tenure,
        rotate_on_timeout_from: None,
    });
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    let network = MockConsensusNetwork::default();
    let (_tx, net_rx) = mpsc::channel(64);
    let mut orch = ConsensusService::new(engine, Arc::new(network.clone()), net_rx, output_rx)
        .with_h2_v4_participant(identity())
        .with_profile1_gate(gate);
    let el = CountingEl::new(el_open);
    orch.el = Some(el.clone());
    orch.head_block_hash = genesis.hash();
    let peer = PeerId::random();
    orch.connected_peers.insert(peer);
    Fleet {
        f,
        keys,
        addresses,
        genesis,
        tenure,
        orch,
        network,
        el,
        peer,
    }
}

impl Fleet {
    /// The `n`th block of `view` on `parent`, sealed by the leader the header
    /// rules name (tenure 1 in V1's genesis).
    fn block(&self, parent: &Profile1Header, view: u64, n: u64) -> Profile1Header {
        let leader = (view % 4) as usize;
        let mut block = Profile1Header::decode(&self.f.block2).unwrap();
        let h = &mut block.header;
        h.parent_hash = parent.hash();
        h.number = parent.header.number + 1;
        h.slot_number = Some(h.number);
        h.timestamp = parent.header.timestamp + 8;
        h.beneficiary = self.addresses[leader];
        // The body is empty, so the blocks differ in the claimed state alone.
        h.transactions_root = alloy_consensus::constants::EMPTY_ROOT_HASH;
        h.state_root = B256::from(U256::from(n + 1));
        let reward = |address| n42_consensus::Gov5Reward {
            address,
            amount: U256::from(1_000_000_000_000_000_000_u64),
        };
        h.withdrawals_root = Some(n42_consensus::gov5_native_rewards_root(&[
            reward(h.beneficiary),
            reward(
                "0x42e9819036f61bF665D5f727E8C03121f12f586e"
                    .parse()
                    .unwrap(),
            ),
        ]));
        h.base_fee_per_gas = Some(alloy_eips::eip1559::calc_next_block_base_fee(
            parent.header.gas_used,
            parent.header.gas_limit,
            parent.header.base_fee_per_gas.unwrap(),
            alloy_eips::eip1559::BaseFeeParams::ethereum(),
        ));
        h.extra_data = profile1_extra(view, &[]);
        block.seal(&self.keys[leader]).unwrap();
        block
    }

    fn blocks(&self, view: u64, count: u64) -> Vec<Profile1Header> {
        (0..count)
            .map(|n| self.block(&self.genesis, view, n))
            .collect()
    }

    /// A peer pushes the block as native block data.
    async fn push(&mut self, block: &Profile1Header) {
        let view = block.extra().unwrap().view;
        let (_, data) = block_data(&block.encode(), view);
        self.push_data(data).await;
    }

    async fn push_data(&mut self, data: BlockDataBroadcast) {
        let source = self.peer;
        self.orch
            .handle_network_event(NetworkEvent::BlockAnnouncement {
                source,
                data: bincode::serialize(&data).unwrap().into(),
            })
            .await;
    }

    /// A peer sends the block as a Gov5 block, asked for by hash or not.
    async fn gov5(&mut self, block: &Profile1Header, asked: bool) {
        let rlp = gov5_wire_block(&block.encode(), block.header.beneficiary).into();
        let source = self.peer;
        if asked {
            self.network
                .gov5_delivered
                .lock()
                .unwrap()
                .insert(block.hash());
        }
        let event = if asked {
            NetworkEvent::Gov5BlockFetched {
                source,
                requested_hash: block.hash(),
                rlp,
            }
        } else {
            NetworkEvent::Gov5Block { source, rlp }
        };
        self.orch.handle_network_event(event).await;
    }

    /// A certificate of `view` for `block_hash` by members 0, 1 and 2.
    fn qc(&self, view: u64, block_hash: B256) -> QuorumCertificate {
        let message =
            n42_primitives::consensus::h2_v4_vote_signing_message(identity(), view, block_hash);
        let signatures: Vec<_> = self.keys[..3]
            .iter()
            .map(|key| key.sign_h2_v4(&message))
            .collect();
        let refs: Vec<_> = signatures.iter().collect();
        QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
            signers: (0..4).map(|i| i < 3).collect(),
        }
    }

    /// A proposal that carries the certificate of its block's parent.
    async fn propose_on(&mut self, view: u64, block_hash: B256, justify: QuorumCertificate) {
        let mut proposal = self.proposal(view, block_hash, None);
        proposal.justify_qc = justify;
        self.message(ConsensusMessage::Proposal(proposal)).await;
    }

    /// Sends every body asked for, until nothing more is asked.
    async fn serve(&mut self, blocks: &[Profile1Header]) {
        let mut served = 0;
        loop {
            self.settle().await;
            let asked = self.fetches();
            if served == asked.len() {
                break;
            }
            for hash in &asked[served..] {
                if let Some(block) = blocks.iter().find(|block| block.hash() == *hash) {
                    self.gov5(block, true).await;
                }
            }
            served = asked.len();
        }
    }

    fn voted(&mut self, block_hash: B256) -> bool {
        std::iter::from_fn(|| self.orch.output_rx.try_recv().ok()).any(|output| {
            matches!(output, EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote))
                if vote.block_hash == block_hash)
        })
    }

    fn proposal(&self, view: u64, block_hash: B256, signer: Option<u32>) -> Proposal {
        let proposer = ((view / self.tenure) % 4) as u32;
        let profile = self.orch.engine.signing_profile();
        let message = profile.proposal_message(view, block_hash, &None);
        Proposal {
            view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer,
            signature: profile.sign(&self.keys[signer.unwrap_or(proposer) as usize], &message),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        }
    }

    async fn message(&mut self, message: ConsensusMessage) {
        let source = self.peer;
        let _ = self
            .orch
            .process_consensus_message(source, Box::new(message), None)
            .await;
    }

    async fn propose(&mut self, view: u64, block_hash: B256) {
        let proposal = self.proposal(view, block_hash, None);
        self.message(ConsensusMessage::Proposal(proposal)).await;
    }

    /// PrepareQC(`view`) for `block_hash` by members 0, 1 and 2.
    async fn certify(&mut self, view: u64, block_hash: B256) {
        let qc = self.qc(view, block_hash);
        self.message(ConsensusMessage::PrepareQC(
            n42_primitives::consensus::PrepareQC {
                view,
                block_hash,
                qc,
            },
        ))
        .await;
    }

    /// Lets the import tasks run and hands their reports to the service.
    async fn settle(&mut self) {
        for _ in 0..200 {
            tokio::task::yield_now().await;
            // In the order of the select loop, which is biased.
            while let Ok((hash, time, parent, number, staking, diff)) =
                self.orch.eager_import_done_rx.try_recv()
            {
                self.orch
                    .handle_eager_import_done(hash, time, parent, number, staking, diff)
                    .await;
            }
            self.orch.drain_run_ends();
            self.orch.release_waiting_bodies().await;
        }
    }

    fn fetches(&self) -> Vec<B256> {
        self.network.gov5_fetches.lock().unwrap().clone()
    }

    /// The blocks given to the execution layer, in order. One that comes there
    /// again is not executed again: reth answers for a block it has.
    fn executed(&self) -> Vec<B256> {
        let mut seen = HashSet::new();
        let mut started = self.el.started();
        started.retain(|hash| seen.insert(*hash));
        started
    }
}

/// (a) 100 sealed blocks of one view, pushed, sent as Gov5 blocks, and both:
/// one execution. The block the proposal names came last and its body was
/// dropped: it is fetched by hash and executed.
#[tokio::test]
async fn a_hundred_sealed_blocks_of_one_view_give_one_execution() {
    for road in ["pushed", "gov5", "mixed"] {
        let mut t = fleet(1, 1, true);
        let blocks = t.blocks(1, 100);
        for (n, block) in blocks.iter().enumerate() {
            if road == "pushed" || (road == "mixed" && n % 2 == 0) {
                t.push(block).await;
            } else {
                t.gov5(block, false).await;
            }
        }
        t.settle().await;
        let first = if road == "gov5" {
            vec![]
        } else {
            vec![blocks[0].hash()]
        };
        assert_eq!(t.executed(), first, "{road}");
        assert!(t.orch.waiting_unnamed().len() <= 2, "{road}");
        assert!(
            t.fetches().is_empty(),
            "{road}: an unnamed block fetches nothing"
        );

        // Name the last pushed one: its body was dropped.
        let named = &blocks[if road == "mixed" { 98 } else { 99 }];
        t.propose(1, named.hash()).await;
        t.settle().await;
        if road != "gov5" {
            assert_eq!(t.fetches(), vec![named.hash()], "{road}");
            t.gov5(named, true).await;
            t.settle().await;
        }
        let mut want = first;
        want.push(named.hash());
        assert_eq!(t.executed(), want, "{road}");
    }
}

/// (b) An unnamed block beyond the near views and one below the current view
/// are not executed; a certificate for them has them executed.
#[tokio::test]
async fn b_an_unnamed_block_of_a_view_that_is_not_near_is_not_executed() {
    // Views 5 and 6 are near.
    for view in [7, 4] {
        let mut t = fleet(5, 1, true);
        let block = t.block(&t.genesis, view, 0);
        t.push(&block).await;
        t.settle().await;
        assert!(t.executed().is_empty(), "view {view}");
        assert!(t.fetches().is_empty(), "view {view}");
        t.certify(view, block.hash()).await;
        t.settle().await;
        assert_eq!(
            t.fetches(),
            vec![block.hash()],
            "view {view}: no list holds the drop"
        );
        t.push(&block).await;
        t.settle().await;
        assert_eq!(t.executed(), vec![block.hash()], "view {view}");
    }
}

/// (c) A proposal of the current view names a block built in a view below it.
#[tokio::test]
async fn c_a_reproposed_block_of_a_lower_view_is_executed() {
    let mut t = fleet(5, 1, true);
    let block = t.block(&t.genesis, 1, 0);
    t.propose(5, block.hash()).await;
    t.push(&block).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![block.hash()]);
}

/// (d) A block the gate refuses, and bytes that are not the block of the
/// header they come with, take no place.
#[tokio::test]
async fn d_a_block_that_fails_its_check_takes_no_place() {
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(1, 3);
    let mut unsealed = blocks[0].clone();
    unsealed.seal(&t.keys[2]).unwrap();
    t.push(&unsealed).await;
    t.settle().await;
    assert!(t.executed().is_empty());

    // A true header with another block's payload.
    let (_, mut forged) = block_data(&blocks[1].encode(), 1);
    forged.payload_json = block_data(&blocks[2].encode(), 1).1.payload_json;
    t.push_data(forged).await;
    t.settle().await;
    assert!(t.executed().is_empty());

    t.push(&blocks[0]).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[0].hash()]);
}

/// (d) Bytes that are not the block, while the true one waits behind them.
#[tokio::test]
async fn d_the_place_of_forged_bytes_goes_to_the_block_that_waits() {
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(1, 3);
    let (_, mut forged) = block_data(&blocks[1].encode(), 1);
    forged.payload_json = block_data(&blocks[2].encode(), 1).1.payload_json;
    t.push_data(forged).await;
    t.push(&blocks[0]).await;
    assert_eq!(t.orch.waiting_unnamed(), vec![(1, blocks[0].hash())]);
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[0].hash()]);
}

/// (e) One unnamed block executes and does not end, every place and every
/// waiting place is taken: a named block starts at once, held or not.
#[tokio::test]
async fn e_a_named_block_does_not_wait_for_unnamed_ones() {
    let mut t = fleet(1, 8, false);
    let mut first = Vec::new();
    // Views 1 to 15 are near under tenure 8.
    for view in 1..=15 {
        let blocks = t.blocks(view, 4);
        for block in &blocks {
            t.push(block).await;
        }
        first.push(blocks);
    }
    t.settle().await;
    assert_eq!(
        t.executed(),
        vec![first[0][0].hash()],
        "one unnamed run at a time"
    );
    let waiting = t.orch.waiting_unnamed();
    assert_eq!(waiting.len(), 16);
    assert_eq!(waiting.last().unwrap().0, 8, "the farthest views gave way");

    let held = first[0][1].hash();
    t.propose(1, held).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![first[0][0].hash(), held]);

    let fresh = t.block(&t.genesis, 2, 9);
    t.propose(2, fresh.hash()).await;
    t.push(&fresh).await;
    t.settle().await;
    assert_eq!(t.executed().last(), Some(&fresh.hash()));
    assert_eq!(t.executed().len(), 3, "no further unnamed block started");

    // The unnamed ones go on one after another once the first one ends.
    t.el.open.send_replace(true);
    t.settle().await;
    assert_eq!(t.executed().len(), 3 + 14);
}

/// (f) The view's block was executed, the view changes: the next leader's
/// block starts at once.
#[tokio::test]
async fn f_the_next_leaders_block_starts_at_once() {
    let mut t = fleet(1, 1, true);
    let old = t.block(&t.genesis, 1, 0);
    let new = t.block(&t.genesis, 3, 0);
    t.push(&old).await;
    t.settle().await;
    t.push(&new).await;
    t.settle().await;
    assert_eq!(
        t.executed(),
        vec![old.hash()],
        "view 3 is not near in view 1"
    );
    // A certificate of view 2 moves the engine to view 3.
    t.certify(2, old.hash()).await;
    assert_eq!(t.orch.engine.current_view(), 3);
    t.push(&new).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![old.hash(), new.hash()]);
}

/// (g) Three sealed headers of a view: one pair is kept, and the member votes
/// for the block that is named.
#[tokio::test]
async fn g_two_sealed_headers_are_kept_and_the_vote_leaves() {
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(1, 3);
    for block in &blocks {
        t.push(block).await;
    }
    t.settle().await;
    let pairs = t.orch.sealed_pairs();
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].view, 1);
    for (kept, block) in pairs[0].headers.iter().zip(&blocks) {
        assert_eq!(kept.hash, block.hash());
        assert_eq!(kept.header[..], block.encode()[..]);
    }
    assert!(pairs[0].headers[0].first_seen <= pairs[0].headers[1].first_seen);

    let named = blocks[1].hash();
    t.propose(1, named).await;
    t.settle().await;
    assert!(t.voted(named), "the vote for the named block leaves");
}

/// (h) 100 signed different proposals of one view with their blocks: two
/// executions. The second proposal's block runs once a certificate names it.
#[tokio::test]
async fn h_a_hundred_signed_proposals_give_two_executions() {
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(1, 100);
    t.push(&blocks[99]).await;
    for block in &blocks[..99] {
        t.propose(1, block.hash()).await;
        t.push(block).await;
    }
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[99].hash(), blocks[0].hash()]);
    assert!(!t.fetches().contains(&blocks[1].hash()));

    t.certify(1, blocks[1].hash()).await;
    t.push(&blocks[1]).await;
    t.settle().await;
    assert_eq!(
        t.executed(),
        vec![blocks[99].hash(), blocks[0].hash(), blocks[1].hash()]
    );
}

/// (i) A signed proposal for the next view, before the engine enters it, has
/// the second block of that view executed at once. One with a bad signature
/// names nothing.
#[tokio::test]
async fn i_a_proposal_held_for_a_near_view_names_its_block() {
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(2, 2);
    for block in &blocks {
        t.push(block).await;
    }
    let forged = t.proposal(2, blocks[1].hash(), Some(0));
    t.message(ConsensusMessage::Proposal(forged)).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[0].hash()]);
    t.propose(2, blocks[1].hash()).await;
    t.settle().await;
    assert_eq!(t.orch.engine.current_view(), 1);
    assert_eq!(t.executed(), vec![blocks[0].hash(), blocks[1].hash()]);
}

/// (i) A proposal held for a view that is not near names its block when the
/// view becomes near.
#[tokio::test]
async fn i_a_proposal_held_for_a_far_view_names_its_block_once_it_is_near() {
    let mut t = fleet(1, 1, true);
    let block = t.block(&t.genesis, 4, 0);
    t.propose(4, block.hash()).await;
    t.settle().await;
    assert!(t.fetches().is_empty());
    let certified = B256::repeat_byte(2);
    t.certify(2, certified).await;
    assert_eq!(t.orch.engine.current_view(), 3);
    assert!(t.fetches().contains(&block.hash()));
}

/// (j) A waiting block whose parent this node does not hold fetches nothing.
/// Named: the parent is fetched, and first.
#[tokio::test]
async fn j_a_waiting_block_fetches_its_parent_only_when_named() {
    let mut t = fleet(1, 1, true);
    let parents = t.blocks(1, 4);
    for parent in &parents {
        t.push(parent).await;
    }
    // The fourth found no room; only its header is known.
    let parent = &parents[3];
    let other = t.block(&t.genesis, 2, 0);
    let child = t.block(parent, 2, 1);
    t.push(&other).await;
    t.push(&child).await;
    t.settle().await;
    assert!(t.orch.waiting_unnamed().contains(&(2, child.hash())));
    assert!(t.fetches().is_empty());

    let justify = t.qc(1, parent.hash());
    t.propose_on(2, child.hash(), justify).await;
    t.settle().await;
    assert_eq!(t.fetches(), vec![parent.hash(), child.hash()]);
    t.gov5(&child, true).await;
    t.gov5(parent, true).await;
    t.settle().await;
    let executed = t.executed();
    let at = |hash| executed.iter().position(|started| *started == hash);
    assert!(at(parent.hash()).is_some(), "the parent is executed");
    assert!(at(parent.hash()) < at(child.hash()), "{executed:?}");
}

/// (j) The parent waits here too: it runs first, the child when it ended.
#[tokio::test]
async fn j_a_waiting_parent_runs_before_its_named_child() {
    let mut t = fleet(1, 1, false);
    let parents = t.blocks(1, 2);
    let other = t.block(&t.genesis, 2, 0);
    let child = t.block(&parents[1], 2, 1);
    for block in [&parents[0], &parents[1], &other, &child] {
        t.push(block).await;
    }
    t.settle().await;
    assert_eq!(t.executed(), vec![parents[0].hash()]);
    let justify = t.qc(1, parents[1].hash());
    t.propose_on(2, child.hash(), justify).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![parents[0].hash(), parents[1].hash()]);
    t.el.open.send_replace(true);
    t.settle().await;
    let executed = t.executed();
    assert_eq!(executed.len(), 4);
    assert!(executed.contains(&child.hash()));
    assert!(t.fetches().is_empty());
}

/// (k) An honest leader's blocks, each pushed ahead of its proposal: each
/// runs on arrival and none waits.
#[tokio::test]
async fn k_honest_blocks_run_on_arrival() {
    let mut t = fleet(1, 8, true);
    let mut parent = t.genesis.clone();
    let mut want = Vec::new();
    for view in 1..=3 {
        let block = t.block(&parent, view, 0);
        t.push(&block).await;
        t.settle().await;
        want.push(block.hash());
        assert_eq!(t.executed(), want, "view {view} runs before its proposal");
        if view == 1 {
            t.propose(view, block.hash()).await;
        } else {
            let justify = t.qc(view - 1, parent.hash());
            t.propose_on(view, block.hash(), justify).await;
        }
        t.settle().await;
        parent = block;
    }
    assert_eq!(t.executed(), want);
    assert!(t.orch.waiting_unnamed().is_empty());
    assert!(t.fetches().is_empty());
}

/// `count` blocks, each on the one before, the `n`th one of `view(n)`.
fn chain(t: &Fleet, count: u64, view: impl Fn(u64) -> u64) -> Vec<Profile1Header> {
    let mut blocks: Vec<Profile1Header> = Vec::new();
    for n in 0..count {
        let block = t.block(blocks.last().unwrap_or(&t.genesis), view(n), n);
        blocks.push(block);
    }
    blocks
}

/// (l), (m) Of a chain of 100 blocks, in one view or over several, only the
/// last is proposed: two executions in a view at most. A proposal does not name its block's parent.
#[tokio::test]
async fn l_m_a_sealed_chain_is_not_executed_for_its_proposed_tip() {
    // Tenure 8 in the engine, so all views here are near.
    for spread in [false, true] {
        for down in [false, true] {
            for road in ["pushed", "gov5"] {
                let case = format!("spread {spread} down {down} {road}");
                let mut t = fleet(1, 8, true);
                let blocks = chain(&t, 100, |n| if spread { 1 + n * 7 / 100 } else { 1 });
                let views = if spread { 7 } else { 1 };
                let tip = blocks.last().unwrap();
                // The gate knows a header only after its parent's.
                for block in &blocks {
                    t.push(block).await;
                }
                let order: Vec<_> = if down {
                    blocks.iter().rev().collect()
                } else {
                    blocks.iter().collect()
                };
                t.propose(views, tip.hash()).await;
                for block in order {
                    if road == "pushed" {
                        t.push(block).await;
                    } else {
                        t.gov5(block, false).await;
                    }
                }
                t.serve(&blocks).await;
                let executed = t.executed();
                assert_eq!(executed[0], blocks[0].hash(), "{case}");
                for view in 1..=views {
                    let count = blocks
                        .iter()
                        .filter(|block| block.extra().unwrap().view == view)
                        .filter(|block| executed.contains(&block.hash()))
                        .count();
                    assert!(count <= 2, "{case}: {count} of view {view}");
                }
            }
        }
    }
}

/// (n) A certificate for the last block of a chain of 10 whose bodies are
/// missing: a quorum executed them all, so they are fetched and executed.
#[tokio::test]
async fn n_a_certified_tip_brings_its_whole_chain() {
    let mut t = fleet(1, 1, true);
    let blocks = chain(&t, 10, |n| n + 1);
    t.certify(10, blocks[9].hash()).await;
    t.serve(&blocks).await;
    let want: Vec<_> = blocks.iter().map(Profile1Header::hash).collect();
    assert_eq!(t.executed(), want);
}

/// (o), (p) An honest proposal, of a new block or of one built in an earlier
/// view, whose parent this node lacks: its justify names the parent, which is
/// fetched and executed, and the vote leaves.
#[tokio::test]
async fn o_p_an_honest_proposals_parent_is_fetched_and_the_vote_leaves() {
    for view in [2, 5] {
        for pushed in [false, true] {
            let mut t = fleet(view, 1, true);
            let parent = t.block(&t.genesis, 1, 0);
            let child = t.block(&parent, 2, 0);
            if pushed {
                t.push(&child).await;
            }
            let justify = t.qc(1, parent.hash());
            t.propose_on(view, child.hash(), justify).await;
            t.serve(&[parent.clone(), child.clone()]).await;
            assert_eq!(
                t.executed(),
                vec![parent.hash(), child.hash()],
                "view {view} pushed {pushed}"
            );
            assert!(t.voted(child.hash()), "view {view} pushed {pushed}");
        }
    }
}

/// The certificate for the parent comes after the proposal: the proposed
/// block waits, fetches nothing, and runs then.
#[tokio::test]
async fn a_proposed_block_waits_for_a_certificate_of_its_parent() {
    for held in ["pushed", "gov5", "nothing"] {
        let mut t = fleet(3, 1, true);
        let blocks = chain(&t, 2, |n| n + 2);
        t.propose(3, blocks[1].hash()).await;
        match held {
            "pushed" => t.push(&blocks[1]).await,
            "gov5" => t.gov5(&blocks[1], false).await,
            _ => {}
        }
        t.settle().await;
        assert!(t.executed().is_empty(), "{held}");
        assert!(!t.fetches().contains(&blocks[0].hash()), "{held}");
        t.certify(2, blocks[0].hash()).await;
        t.serve(&blocks).await;
        let want: Vec<_> = blocks.iter().map(Profile1Header::hash).collect();
        assert_eq!(t.executed(), want, "{held}");
    }
}

/// The parent still executes when a commit takes its body out of the pending
/// ones: it is not missing, and its child starts when it ends.
#[tokio::test]
async fn a_parent_that_still_executes_is_not_missing() {
    let mut t = fleet(1, 1, false);
    let blocks = chain(&t, 2, |n| n + 1);
    t.push(&blocks[0]).await;
    t.settle().await;
    t.orch.pending_block_data.remove(&blocks[0].hash());
    let justify = t.qc(1, blocks[0].hash());
    t.push(&blocks[1]).await;
    t.propose_on(2, blocks[1].hash(), justify).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[0].hash()]);
    t.el.open.send_replace(true);
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[0].hash(), blocks[1].hash()]);
    assert!(t.fetches().is_empty(), "{:?}", t.fetches());
}

/// `block`'s true header with a payload that declares its hash and is not it.
fn declared(block: &Profile1Header) -> BlockDataBroadcast {
    fn forge(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                for (key, value) in fields {
                    if key == "timestamp" {
                        *value = format!("{FORGED_TIME:#x}").into();
                    } else {
                        forge(value);
                    }
                }
            }
            serde_json::Value::Array(values) => values.iter_mut().for_each(forge),
            _ => {}
        }
    }
    let (_, mut data) = block_data(&block.encode(), block.extra().unwrap().view);
    let mut payload = serde_json::from_slice(&data.payload_json).unwrap();
    forge(&mut payload);
    data.payload_json = serde_json::to_vec(&payload).unwrap();
    data
}

/// (d) Bytes that declare the hash of the header they come with and are not the
/// block: the named block is fetched, though its true copies were dropped as
/// known; an unnamed one gives its place to the next.
#[tokio::test]
async fn d_bytes_that_only_declare_the_hash_do_not_take_the_blocks_place() {
    for (proposal_first, copy) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut t = fleet(1, 1, true);
        t.el.checks.send_replace(false);
        let block = t.block(&t.genesis, 1, 0);
        t.push_data(declared(&block)).await;
        t.settle().await;
        t.push(&block).await;
        if copy {
            t.gov5(&block, false).await;
        } else {
            // The network's note of a delivery may stand without the service's.
            let mut delivered = t.network.gov5_delivered.lock().unwrap();
            delivered.insert(block.hash());
        }
        if proposal_first {
            t.propose(1, block.hash()).await;
        }
        t.settle().await;
        assert!(t.fetches().is_empty(), "the bytes are still in check");
        t.el.checks.send_replace(true);
        t.settle().await;
        if !proposal_first {
            assert!(t.fetches().is_empty(), "nothing named it");
            t.propose(1, block.hash()).await;
        }
        t.serve(std::slice::from_ref(&block)).await;
        // A Gov5 copy that came meanwhile takes their place.
        assert_eq!(t.fetches(), vec![block.hash(); usize::from(!copy)]);
        assert!(!t.orch.bad_blocks.should_skip(block.hash(), "test"));
        assert_eq!(t.el.started(), vec![block.hash()], "forged bytes never run");
        assert!(t.voted(block.hash()));
    }

    // Twenty of them: none runs.
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(1, 2);
    for _ in 0..20 {
        t.push_data(declared(&blocks[0])).await;
        t.settle().await;
    }
    assert!(t.executed().is_empty());
    t.push_data(declared(&blocks[0])).await;
    t.push(&blocks[1]).await;
    assert_eq!(t.orch.waiting_unnamed(), vec![(1, blocks[1].hash())]);
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[1].hash()]);
}

/// (d) The true bytes came between the refusal of the forged ones and the
/// report of it: they keep the place, and nothing else of the view runs.
#[tokio::test]
async fn d_the_true_bytes_keep_the_place_of_forged_ones() {
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(1, 2);
    t.push_data(declared(&blocks[0])).await;
    t.push(&blocks[1]).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    // The report lies in the channel, unread.
    t.push(&blocks[0]).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[0].hash()]);
    assert_eq!(t.orch.waiting_unnamed(), vec![(1, blocks[1].hash())]);
}

/// (d) The bytes of a parent were forged: its child waits for the true ones.
#[tokio::test]
async fn d_a_child_waits_for_the_true_bytes_of_its_parent() {
    let mut t = fleet(1, 8, true);
    let blocks = chain(&t, 2, |n| n + 1);
    let first = t.block(&t.genesis, 1, 9);
    t.push(&first).await;
    t.push_data(declared(&blocks[0])).await;
    assert_eq!(t.orch.waiting_unnamed(), vec![(1, blocks[0].hash())]);
    t.push(&blocks[1]).await;
    t.certify(2, blocks[1].hash()).await;
    t.serve(&blocks).await;
    let mut executed = vec![first.hash()];
    executed.extend(blocks.iter().map(Profile1Header::hash));
    assert_eq!(t.executed(), executed);
}

/// A held Gov5 body goes with its view. Certified later, the block is asked for
/// at once, though its body came before.
#[tokio::test]
async fn a_dropped_gov5_body_is_fetched_again() {
    let mut t = fleet(3, 1, true);
    let blocks = chain(&t, 2, |n| n + 2);
    t.gov5(&blocks[1], false).await;
    t.propose(3, blocks[1].hash()).await;
    t.settle().await;
    t.certify(3, B256::repeat_byte(9)).await;
    t.settle().await;
    assert!(!t.fetches().contains(&blocks[1].hash()));
    t.certify(4, blocks[1].hash()).await;
    assert!(t.fetches().contains(&blocks[1].hash()));
    t.serve(&blocks).await;
    assert_eq!(t.executed(), vec![blocks[0].hash(), blocks[1].hash()]);
}

/// More Gov5 bodies than are kept: the block that a proposal names is
/// executed, whether its body was kept or not.
#[tokio::test]
async fn a_flood_of_gov5_bodies_hides_no_block() {
    let mut t = fleet(1, 1, true);
    let mut blocks = t.blocks(1, 514);
    blocks.sort_by_key(Profile1Header::hash);
    for block in &blocks {
        t.gov5(block, false).await;
    }
    t.propose(1, blocks[0].hash()).await;
    t.serve(&blocks).await;
    assert_eq!(t.executed(), vec![blocks[0].hash()]);
}

/// A Gov5 body that waits for its unnamed parent goes on when the parent's run
/// ends, without another message.
#[tokio::test]
async fn a_held_gov5_body_goes_on_when_its_parent_has_run() {
    let mut t = fleet(1, 8, false);
    let blocks = chain(&t, 2, |n| n + 1);
    t.push(&blocks[0]).await;
    t.propose(2, blocks[1].hash()).await;
    t.gov5(&blocks[1], false).await;
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[0].hash()]);
    t.el.open.send_replace(true);
    t.settle().await;
    assert_eq!(t.executed(), vec![blocks[0].hash(), blocks[1].hash()]);
}

/// Two proposed blocks above one that nothing names and whose body is not here:
/// the lower waits for that one, the upper for the lower.
async fn two_above_an_unnamed_one() -> (Fleet, [Profile1Header; 3]) {
    let mut t = fleet(1, 8, true);
    let first = t.blocks(1, 4);
    for block in &first {
        t.push(block).await;
    }
    let lowest = first[3].clone();
    let lower = t.block(&lowest, 2, 0);
    let upper = t.block(&lower, 3, 0);
    for (view, block) in [(2, &lower), (3, &upper)] {
        t.propose(view, block.hash()).await;
        t.push(block).await;
    }
    t.settle().await;
    assert_eq!(t.executed(), vec![first[0].hash()]);
    assert_eq!(t.orch.after_parent(), 1);
    (t, [lowest, lower, upper])
}

/// What stands on a dropped block goes with it.
#[tokio::test]
async fn nothing_stays_above_a_dropped_block() {
    let (mut t, _) = two_above_an_unnamed_one().await;
    t.certify(9, B256::repeat_byte(9)).await;
    t.settle().await;
    assert_eq!(t.orch.after_parent(), 0);
}

/// The lower one is executed by the catch-up, which has no run of its own: the
/// upper one goes on all the same.
#[tokio::test]
async fn a_block_above_one_that_the_catch_up_executed_goes_on() {
    let (mut t, blocks) = two_above_an_unnamed_one().await;
    t.certify(1, blocks[0].hash()).await;
    t.serve(&blocks).await;
    let want: Vec<_> = blocks.iter().map(Profile1Header::hash).collect();
    assert_eq!(t.executed()[1..], want);
    assert_eq!(t.orch.after_parent(), 0);
}

/// A block proposed before, so bound already, and held for its own parent: the
/// certificate of its child names both.
#[tokio::test]
async fn a_certified_child_releases_a_parent_that_was_proposed() {
    for pushed in [false, true] {
        let mut t = fleet(2, 1, true);
        let blocks = chain(&t, 3, |n| n + 1);
        t.propose(2, blocks[1].hash()).await;
        if pushed {
            t.push(&blocks[1]).await;
        } else {
            t.gov5(&blocks[1], false).await;
        }
        t.settle().await;
        assert!(t.executed().is_empty());
        t.certify(3, blocks[2].hash()).await;
        t.serve(&blocks).await;
        let want: Vec<_> = blocks.iter().map(Profile1Header::hash).collect();
        assert_eq!(t.executed(), want, "pushed {pushed}");
    }
}

/// The rule holds for a member that abstains or catches up, and for a follower
/// without a key, as for a voting member.
#[tokio::test]
async fn every_role_executes_one_unnamed_block_of_a_view() {
    for role in ["abstains", "catches up", "follower"] {
        let mut t = fleet(1, 1, true);
        match role {
            "abstains" => t.orch.engine.abstain_without_vote_floor(),
            "catches up" => t.orch.h2_v4_catchup_active = true,
            _ => t.orch = t.orch.with_follower(),
        }
        let blocks = t.blocks(1, 20);
        for block in &blocks {
            t.push(block).await;
            t.gov5(block, false).await;
        }
        t.settle().await;
        assert_eq!(t.executed(), vec![blocks[0].hash()], "{role}");
        t.propose(1, blocks[9].hash()).await;
        t.serve(&blocks).await;
        assert_eq!(
            t.executed(),
            vec![blocks[0].hash(), blocks[9].hash()],
            "{role}"
        );
    }
}

/// Two above a block that runs: none starts before its parent has run, whether
/// the proposals came or not, and none is started twice.
#[tokio::test]
async fn a_row_of_blocks_runs_in_order_on_a_slow_node() {
    for proposed in 0..=3 {
        let mut t = fleet(1, 8, false);
        let blocks = chain(&t, 3, |n| n + 1);
        for block in &blocks {
            t.push(block).await;
        }
        for block in &blocks[..proposed] {
            let view = block.header.number;
            if view == 1 {
                t.propose(view, block.hash()).await;
            } else {
                let justify = t.qc(view - 1, block.header.parent_hash);
                t.propose_on(view, block.hash(), justify).await;
            }
        }
        // The Gov5 copies of blocks that wait or run.
        for block in &blocks {
            t.gov5(block, false).await;
        }
        t.settle().await;
        assert_eq!(t.el.started(), [blocks[0].hash()], "{proposed} proposed");
        t.el.open.send_replace(true);
        t.settle().await;
        let all: Vec<_> = blocks.iter().map(Profile1Header::hash).collect();
        assert_eq!(t.el.started(), all, "{proposed} proposed");
        assert!(t.el.syncing.lock().unwrap().is_empty());
        assert!(t.fetches().is_empty(), "{:?}", t.fetches());
        assert!(!t.orch.h2_v4_catchup_active);
    }
}

/// The parent of a queued block is its view's second one, which waits: the
/// child starts once the parent was named and has run.
#[tokio::test]
async fn a_child_of_a_waiting_block_does_not_start_before_it() {
    let mut t = fleet(1, 8, true);
    let parents = t.blocks(1, 2);
    let child = t.block(&parents[1], 2, 0);
    for block in [&parents[0], &parents[1], &child] {
        t.push(block).await;
    }
    t.settle().await;
    assert_eq!(t.el.started(), [parents[0].hash()]);
    t.propose(1, parents[1].hash()).await;
    t.settle().await;
    let all = [parents[0].hash(), parents[1].hash(), child.hash()];
    assert_eq!(t.el.started(), all);
    assert!(t.el.syncing.lock().unwrap().is_empty());
}

/// The bytes that came for the parent were not the block: its unnamed child
/// stays queued until the parent's true bytes have run.
#[tokio::test]
async fn a_queued_child_waits_for_the_true_bytes_of_its_parent() {
    let mut t = fleet(1, 8, true);
    let blocks = chain(&t, 2, |n| n + 1);
    t.push_data(declared(&blocks[0])).await;
    t.push(&blocks[1]).await;
    t.settle().await;
    assert!(t.el.started().is_empty());
    t.push(&blocks[0]).await;
    t.settle().await;
    assert_eq!(t.el.started(), [blocks[0].hash(), blocks[1].hash()]);
}

/// The body asked for comes while other bytes under its hash are looked at: it
/// is kept, and runs when those are refused, without a second fetch.
#[tokio::test]
async fn a_fetched_body_is_kept_beside_bytes_still_in_check() {
    let mut t = fleet(1, 8, true);
    let block = t.block(&t.genesis, 1, 0);
    t.propose(1, block.hash()).await;
    t.settle().await;
    let asked = t.fetches();
    assert_eq!(asked, [block.hash()]);
    t.el.checks.send_replace(false);
    t.push_data(declared(&block)).await;
    t.settle().await;
    t.gov5(&block, true).await;
    t.settle().await;
    assert!(t.el.started().is_empty());
    // Not among the bodies that every message goes through.
    assert!(t.orch.h2_v4_unbound_blocks.is_empty());
    t.el.checks.send_replace(true);
    t.settle().await;
    assert_eq!(t.el.started(), [block.hash()]);
    assert_eq!(t.fetches(), asked);
}

/// The true header with another list of rewards under it comes first, alone or
/// beside native bytes still in check, and again after the block, pushed or
/// fetched: the block is taken and voted for, and is not asked for again.
#[tokio::test]
async fn another_body_under_the_header_takes_no_place() {
    for (native_first, asked) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut t = fleet(1, 8, true);
        let block = t.block(&t.genesis, 1, 0);
        let other = gov5_wire_block(&block.encode(), alloy_primitives::Address::repeat_byte(9));
        assert!(n42_network::decode_block_rlp_for(&other, true).is_err());
        if native_first {
            t.el.checks.send_replace(false);
            t.push_data(declared(&block)).await;
            t.settle().await;
        }
        let source = t.peer;
        let wrong = || NetworkEvent::Gov5Block {
            source,
            rlp: other.clone().into(),
        };
        t.orch.handle_network_event(wrong()).await;
        t.orch.handle_network_event(wrong()).await;
        t.gov5(&block, asked).await;
        t.orch.handle_network_event(wrong()).await;
        t.propose(1, block.hash()).await;
        t.el.checks.send_replace(true);
        t.settle().await;
        let case = format!("native first {native_first}, asked {asked}");
        assert!(
            !t.orch.bad_blocks.should_skip(block.hash(), "test"),
            "{case}"
        );
        assert_eq!(t.el.started(), [block.hash()], "{case}");
        assert!(t.fetches().is_empty(), "{case}");
        assert!(t.voted(block.hash()), "{case}");
    }
}

/// A Gov5 body whose parent still runs stays though its view passes.
#[tokio::test]
async fn a_body_above_a_running_block_outlives_its_view() {
    let mut t = fleet(1, 8, false);
    let blocks = chain(&t, 2, |n| n + 1);
    t.push(&blocks[0]).await;
    let justify = t.qc(1, blocks[0].hash());
    t.propose_on(2, blocks[1].hash(), justify).await;
    t.settle().await;
    let asked = t.fetches();
    t.gov5(&blocks[1], false).await;
    t.settle().await;
    // No reverse walk begins for a parent that is only not ready yet.
    assert!(t.orch.unnamed.holds(&blocks[1].hash()));
    assert!(!t.orch.h2_v4_catchup_active);
    t.certify(4, B256::repeat_byte(4)).await;
    t.settle().await;
    assert!(t.orch.engine.current_view() > 2);
    assert_eq!(t.executed(), [blocks[0].hash()]);
    t.el.open.send_replace(true);
    t.settle().await;
    assert_eq!(t.executed(), [blocks[0].hash(), blocks[1].hash()]);
    let again = t.fetches()[asked.len()..].contains(&blocks[1].hash());
    assert!(!again, "{:?}", t.fetches());
}

/// The parent is executed by a background import: its child, named or not,
/// starts when that is done and the head has moved.
#[tokio::test]
async fn a_child_waits_for_the_background_import_of_its_parent() {
    for named in [false, true] {
        let mut t = fleet(1, 8, true);
        let blocks = chain(&t, 2, |n| n + 1);
        let parent = blocks[0].hash();
        t.push(&blocks[0]).await;
        t.settle().await;
        // All that is known of it: its header, and that it is being imported.
        t.orch.pending_block_data.remove(&parent);
        t.orch.eager_import_block_guard = Default::default();
        t.orch.eager_execution_validated.clear();
        t.orch.h2_v4_block_numbers.remove(&parent);
        t.orch.bg_import_hashes.insert(parent);
        t.push(&blocks[1]).await;
        if named {
            let justify = t.qc(1, parent);
            t.propose_on(2, blocks[1].hash(), justify).await;
        }
        t.settle().await;
        assert_eq!(t.el.started(), [parent], "named {named}");
        t.orch
            .handle_import_done(parent, 1, ImportOutcome::Valid, 0)
            .await;
        t.settle().await;
        assert_eq!(t.el.started(), [parent, blocks[1].hash()], "named {named}");
        assert!(t.fetches().is_empty(), "named {named}");
    }
}

/// Bytes under the parent's hash are refused, and nothing names the parent: a
/// body held for it goes when its view has passed.
#[tokio::test]
async fn a_body_above_refused_bytes_goes_with_its_view() {
    let mut t = fleet(1, 8, true);
    let blocks = chain(&t, 2, |n| n + 1);
    t.el.checks.send_replace(false);
    t.push_data(declared(&blocks[0])).await;
    t.propose(2, blocks[1].hash()).await;
    t.gov5(&blocks[1], false).await;
    t.settle().await;
    assert!(t.orch.unnamed.holds(&blocks[1].hash()));
    t.el.checks.send_replace(true);
    t.settle().await;
    assert!(t.orch.unnamed.holds(&blocks[1].hash()));
    t.certify(4, B256::repeat_byte(4)).await;
    t.settle().await;
    assert!(!t.orch.unnamed.holds(&blocks[1].hash()));
    assert!(t.el.started().is_empty());
}

/// So does one whose parent waits for the run of its own parent.
#[tokio::test]
async fn a_body_above_a_waiting_block_outlives_its_view() {
    let mut t = fleet(1, 8, false);
    let blocks = chain(&t, 3, |n| n + 1);
    t.push(&blocks[0]).await;
    t.push(&blocks[1]).await;
    let justify = t.qc(1, blocks[0].hash());
    t.propose_on(2, blocks[1].hash(), justify).await;
    let justify = t.qc(2, blocks[1].hash());
    t.propose_on(3, blocks[2].hash(), justify).await;
    t.gov5(&blocks[2], false).await;
    t.settle().await;
    t.certify(5, B256::repeat_byte(5)).await;
    t.settle().await;
    assert!(t.orch.engine.current_view() > 3);
    assert_eq!(t.executed(), [blocks[0].hash()]);
    assert!(t.orch.unnamed.holds(&blocks[2].hash()));
    t.el.open.send_replace(true);
    t.settle().await;
    let all: Vec<_> = blocks.iter().map(|block| block.hash()).collect();
    assert_eq!(t.executed(), all);
}

/// Bodies held for a parent: 32 at most, the one of the lowest view goes
/// first, and none with its view while the parent is imported.
#[tokio::test]
async fn held_bodies_are_bounded_and_wait_for_an_import() {
    let mut t = fleet(1, 8, false);
    let parent = B256::repeat_byte(0xaa);
    t.orch.bg_import_hashes.insert(parent);
    for n in 1..=33u8 {
        let body = HeldBody::Gov5(PeerId::random(), Vec::new());
        t.orch
            .unnamed
            .hold_child(B256::repeat_byte(n), parent, u64::from(n), body);
    }
    let held = |t: &Fleet| {
        (1..=33)
            .filter(|n| t.orch.unnamed.holds(&B256::repeat_byte(*n)))
            .count()
    };
    assert_eq!(held(&t), 32);
    assert!(!t.orch.unnamed.holds(&B256::repeat_byte(1)));
    t.certify(4, B256::repeat_byte(0xbb)).await;
    t.settle().await;
    assert_eq!(held(&t), 32);
    t.orch.bg_import_hashes.remove(&parent);
    t.certify(5, B256::repeat_byte(0xcc)).await;
    t.settle().await;
    let current = t.orch.engine.current_view();
    assert_eq!(held(&t) as u64, 34 - current);
}

/// A Gov5 copy of a block that waits here is dropped before its decode.
#[tokio::test]
async fn a_gov5_copy_of_a_waiting_block_is_not_kept() {
    let mut t = fleet(1, 8, false);
    let blocks = t.blocks(1, 2);
    for block in &blocks {
        t.push(block).await;
    }
    t.settle().await;
    assert!(t.orch.unnamed.holds(&blocks[1].hash()));
    t.gov5(&blocks[1], false).await;
    t.settle().await;
    assert!(t.orch.h2_v4_unbound_blocks.is_empty());
}

/// The genesis hash passes the header gate, and its header names no view: a
/// push of it takes no place and makes no pair with the leader's block.
#[tokio::test]
async fn the_genesis_block_takes_no_place() {
    let mut t = fleet(1, 1, true);
    let (_, mut data) = block_data(&t.genesis.encode(), 1);
    for header in [None, Some(t.genesis.encode())] {
        data.native_header_rlp = header;
        t.push_data(data.clone()).await;
        t.settle().await;
    }
    let block = t.block(&t.genesis, 1, 0);
    t.push(&block).await;
    t.settle().await;
    assert_eq!(t.el.started(), [block.hash()]);
    assert!(t.orch.sealed_pairs().is_empty());
}

/// Other contents under a block's hash wait for the block's parent; the block
/// itself comes meanwhile. It runs after its parent and is voted for.
#[tokio::test]
async fn the_true_body_comes_while_other_bytes_wait() {
    for road in ["pushed", "gov5", "asked"] {
        let mut t = fleet(1, 8, false);
        let blocks = chain(&t, 2, |n| n + 1);
        t.push(&blocks[0]).await;
        t.push_data(declared(&blocks[1])).await;
        let justify = t.qc(1, blocks[0].hash());
        t.propose_on(2, blocks[1].hash(), justify).await;
        t.settle().await;
        match road {
            "pushed" => t.push(&blocks[1]).await,
            _ => t.gov5(&blocks[1], road == "asked").await,
        }
        t.el.open.send_replace(true);
        t.settle().await;
        // Of native bytes only the first are held.
        let fetches = t.fetches();
        assert_eq!(fetches.len(), usize::from(road == "pushed"), "{road}");
        t.serve(&blocks).await;
        assert_eq!(
            t.el.started(),
            blocks.iter().map(Profile1Header::hash).collect::<Vec<_>>(),
            "{road}"
        );
        assert!(t.voted(blocks[1].hash()), "{road}");
    }
}

/// Names one block as the one the committed-head rule waits for.
#[derive(Debug)]
struct Gap(B256, u64);

impl n42_consensus::committed_head::CommittedHeadResolver for Gap {
    fn verdict(&self, _: B256, _: Option<B256>) -> n42_consensus::committed_head::Verdict {
        n42_consensus::committed_head::Verdict::Allow
    }
    fn child_verdict(&self, _: B256) -> n42_consensus::committed_head::Verdict {
        n42_consensus::committed_head::Verdict::Allow
    }
    fn missing_link(&self, _: B256, _: Option<B256>) -> Option<(B256, u64)> {
        Some((self.0, self.1))
    }
}

/// The block that the committed-head rule asks for is named, by its certificate
/// or by its child: a body held here runs, pushed or sent as a Gov5 block.
#[tokio::test]
async fn the_block_the_committed_head_waits_for_runs_when_it_is_held() {
    for view in [1, 0] {
        for pushed in [true, false] {
            let mut t = fleet(1, 1, false);
            let blocks = t.blocks(1, 2);
            t.push(&blocks[0]).await;
            if pushed {
                t.push(&blocks[1]).await;
                // The first body of a view runs unnamed; the second is dropped or
                // held, so its body is put where one waits for its name.
                let rlp = gov5_wire_block(&blocks[1].encode(), blocks[1].header.beneficiary);
                t.orch.hold_unbound_body(blocks[1].hash(), t.peer, rlp);
            } else {
                t.gov5(&blocks[1], false).await;
            }
            t.settle().await;
            assert_eq!(t.el.started(), [blocks[0].hash()]);
            assert!(t.orch.h2_v4_unbound_blocks.contains_key(&blocks[1].hash()));
            t.orch
                .engine
                .set_committed_head_resolver(Arc::new(Gap(blocks[1].hash(), view)));
            t.orch.fetch_committed_head_gap();
            t.settle().await;
            assert_eq!(
                t.el.started(),
                [blocks[0].hash(), blocks[1].hash()],
                "view {view}, pushed {pushed}"
            );
        }
    }
}

/// Makes the member withhold the certificate of `block` in `view`.
fn withhold(t: &mut Fleet, dir: &std::path::Path, view: u64, block: B256) {
    let (journal, _) =
        crate::block_journal::BlockJournal::open(dir.join("blocks.journal")).unwrap();
    let log = crate::persistence::FileVoteLog::open(dir.join("vote_log.bin"))
        .unwrap()
        .with_block_journal(Arc::new(journal));
    t.orch.engine.set_vote_log(Arc::new(log));
    let entry = n42_consensus::EntryCertificate::Qc(t.qc(view, block));
    t.orch.engine.restore_view_entry(Some(entry), true);
    t.orch.restore_restart_view().unwrap();
    assert!(t.orch.engine.withholds_certificate());
}

/// The block of a withheld certificate is named by it: a body held here runs, and
/// a child that waited for it goes on.
#[tokio::test]
async fn the_block_of_a_withheld_certificate_runs_when_it_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = fleet(1, 1, false);
    let blocks = t.blocks(1, 2);
    t.push(&blocks[0]).await;
    t.gov5(&blocks[1], false).await;
    t.settle().await;
    assert_eq!(t.el.started(), [blocks[0].hash()]);
    withhold(&mut t, dir.path(), 1, blocks[1].hash());
    t.orch.fetch_withheld_block();
    t.settle().await;
    assert_eq!(t.el.started(), [blocks[0].hash(), blocks[1].hash()]);

    let dir = tempfile::tempdir().unwrap();
    let mut t = fleet(2, 1, true);
    let blocks = chain(&t, 2, |n| n + 1);
    t.propose(2, blocks[1].hash()).await;
    t.gov5(&blocks[1], false).await;
    t.settle().await;
    withhold(&mut t, dir.path(), 1, blocks[0].hash());
    assert!(t.orch.unnamed.holds(&blocks[1].hash()));
    t.orch.fetch_withheld_block();
    assert!(!t.orch.unnamed.holds(&blocks[1].hash()));
    assert!(t.fetches().contains(&blocks[0].hash()));
}

/// Blocks like `n` of `view` whose header the leader did not seal.
fn unsealed(t: &Fleet, view: u64, from: u64, count: u64) -> Vec<Profile1Header> {
    let sealed = t.block(&t.genesis, view, 0);
    (from..from + count)
        .map(|n| {
            let mut block = sealed.clone();
            block.header.state_root = B256::from(U256::from(n + 1000));
            block
        })
        .collect()
}

/// Bounds of `total` and `per_peer` bodies as large as `block`'s.
fn bound_bodies(t: &mut Fleet, block: &Profile1Header, total: usize, per_peer: usize) -> usize {
    let size = gov5_wire_block(&block.encode(), block.header.beneficiary).len();
    let limits = &mut t.orch.h2_v4_unbound_blocks.limits;
    limits.bytes = total * size;
    limits.bytes_per_peer = per_peer * size;
    size
}

/// The leader's body of the current view stays, whether the bodies after it come
/// from others or from the peer that sent it, and runs without a fetch.
#[tokio::test]
async fn the_leaders_body_of_the_current_view_stays() {
    for same_peer in [false, true] {
        let mut t = fleet(1, 1, true);
        let leaders = t.block(&t.genesis, 1, 0);
        bound_bodies(&mut t, &leaders, 8, 3);
        t.gov5(&leaders, false).await;
        for from in [0, 20, 40, 60] {
            if !same_peer {
                t.peer = PeerId::random();
            }
            for block in unsealed(&t, 1, from, 20) {
                t.gov5(&block, false).await;
                let bodies = &t.orch.h2_v4_unbound_blocks;
                assert!(bodies.contains_key(&leaders.hash()), "{same_peer}");
                assert!(bodies.contains_key(&block.hash()), "{same_peer}");
            }
        }
        t.propose(1, leaders.hash()).await;
        t.settle().await;
        assert_eq!(t.el.started(), [leaders.hash()], "{same_peer}");
        assert!(t.fetches().is_empty(), "{same_peer}");
    }
}

/// The bounds hold after every body, and room is made by the peer that holds the
/// most: one with a single body keeps it.
#[tokio::test]
async fn unbound_bodies_are_bounded_in_all_and_per_peer() {
    for by_count in [false, true] {
        let mut t = fleet(1, 1, true);
        // Of a view that is not the current one.
        let single = t.block(&t.genesis, 2, 0);
        let size = bound_bodies(&mut t, &single, 8, 3);
        if by_count {
            let limits = &mut t.orch.h2_v4_unbound_blocks.limits;
            (limits.count, limits.bytes) = (6, usize::MAX);
        }
        t.gov5(&single, false).await;
        for from in [0, 10, 20, 30] {
            t.peer = PeerId::random();
            for block in unsealed(&t, 2, from, 10) {
                t.gov5(&block, false).await;
                let bodies = &t.orch.h2_v4_unbound_blocks;
                assert!(bodies.contains_key(&block.hash()));
                assert!(bodies.bytes_of(t.peer) <= 3 * size);
                assert!(bodies.bytes() <= 8 * size);
                assert!(!by_count || bodies.len() <= 6);
            }
        }
        let bodies = &t.orch.h2_v4_unbound_blocks;
        assert_eq!(bodies.len(), if by_count { 6 } else { 8 });
        assert!(bodies.contains_key(&single.hash()), "{by_count}");
    }
}

/// A dropped body is asked for again when its hash is named, though it had been
/// delivered before, and runs.
#[tokio::test]
async fn a_dropped_unbound_body_is_fetched_once_named() {
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(1, 4);
    bound_bodies(&mut t, &blocks[0], 8, 3);
    for block in &blocks {
        t.gov5(block, true).await;
    }
    // Two of the leader's bodies stay for the view, and the one that came last.
    let held: Vec<_> = blocks
        .iter()
        .map(|block| t.orch.h2_v4_unbound_blocks.contains_key(&block.hash()))
        .collect();
    assert_eq!(held, [true, true, false, true]);
    assert!(t.fetches().is_empty());

    t.propose(1, blocks[2].hash()).await;
    t.settle().await;
    assert_eq!(t.fetches(), [blocks[2].hash()]);
    t.gov5(&blocks[2], true).await;
    t.settle().await;
    assert_eq!(t.el.started(), [blocks[2].hash()]);
}

/// A block of which nothing came is asked for as soon as its proposal names it,
/// first from the peer that named it; when that one has it not, from the next at
/// once. The vote leaves in the same view.
#[tokio::test]
async fn a_block_that_never_came_is_fetched_when_named_and_voted_for() {
    let mut t = fleet(1, 1, true);
    t.orch.connected_peers.insert(PeerId::random());
    let block = t.block(&t.genesis, 1, 0);
    let hash = block.hash();
    t.propose(1, hash).await;
    assert_eq!(t.fetches(), [hash]);
    assert_eq!(t.orch.h2_v4_fetch_requested_at[&hash].1, t.peer);
    t.orch
        .handle_network_event(NetworkEvent::Gov5BlockFetchFailed {
            source: t.peer,
            block_hash: hash,
            error: "not here".into(),
            permanent: false,
            wrong_body: false,
        })
        .await;
    assert_eq!(t.fetches(), [hash, hash]);
    assert_ne!(t.orch.h2_v4_fetch_requested_at[&hash].1, t.peer);
    t.gov5(&block, true).await;
    t.settle().await;
    assert!(t.voted(hash));
    assert_eq!(t.orch.engine.current_view(), 1);
}

/// The validators are asked first, whichever peers are connected, then the
/// others; a validator that lately sent a wrong body comes last of all.
#[tokio::test]
async fn validators_are_asked_for_a_block_before_other_peers() {
    let mut t = fleet(1, 8, true);
    let [one, two, faulty]: [PeerId; 3] = std::array::from_fn(|_| PeerId::random());
    let others: HashSet<_> = (0..20).map(|_| PeerId::random()).collect();
    t.orch.connected_peers = others.iter().copied().chain([one, two, faulty]).collect();
    *t.network.peers.write().unwrap() = [(0, one), (1, two), (2, faulty)].into();
    let now = Instant::now();
    t.orch.h2_v4_wrong_body_at.insert(faulty, now);
    let mut asked = HashSet::new();
    let mut order = Vec::new();
    while let Some(peer) = t.orch.next_fetch_peer(Some(&asked), now) {
        asked.insert(peer);
        order.push(peer);
    }
    assert_eq!(order.len(), 23);
    assert_eq!(
        HashSet::from([order[0], order[1]]),
        HashSet::from([one, two])
    );
    assert!(order[2..22].iter().all(|peer| others.contains(peer)));
    assert_eq!(order[22], faulty);
}

/// Two blocks of a view came by the topic; the third, named by a certificate, is
/// fetched by hash and executed.
#[tokio::test]
async fn a_third_block_of_a_view_is_fetched_once_certified() {
    let mut t = fleet(1, 8, true);
    let blocks = t.blocks(1, 3);
    for block in &blocks[..2] {
        t.gov5(block, false).await;
    }
    t.settle().await;
    let third = blocks[2].hash();
    assert!(!t.fetches().contains(&third));
    t.certify(1, third).await;
    t.serve(&blocks).await;
    assert!(t.fetches().contains(&third));
    assert!(t.executed().contains(&third));
}

/// A bound body goes after all others, and is asked for again at once.
#[tokio::test]
async fn a_dropped_bound_body_is_fetched_at_once() {
    let mut t = fleet(1, 1, true);
    let blocks = unsealed(&t, 2, 0, 3);
    bound_bodies(&mut t, &blocks[0], 8, 2);
    let hold = |t: &mut Fleet, block: &Profile1Header| {
        let rlp = gov5_wire_block(&block.encode(), block.header.beneficiary);
        t.orch.hold_unbound_body(block.hash(), t.peer, rlp);
    };
    hold(&mut t, &blocks[0]);
    t.orch.remember_h2_v4_block_view(blocks[0].hash(), 2);
    hold(&mut t, &blocks[1]);
    hold(&mut t, &blocks[2]);
    let bodies = &t.orch.h2_v4_unbound_blocks;
    assert!(bodies.contains_key(&blocks[0].hash()));
    assert!(!bodies.contains_key(&blocks[1].hash()));
    assert!(t.fetches().is_empty());

    t.orch.remember_h2_v4_block_view(blocks[2].hash(), 2);
    hold(&mut t, &blocks[1]);
    assert_eq!(t.fetches(), [blocks[0].hash()]);
}

/// With the bounds of a running node a largest block has room from any peer,
/// however many bodies are held.
#[tokio::test]
async fn a_largest_block_always_has_room() {
    const LARGEST: usize = n42_network::MAX_GOV5_RANGE_BLOCK_SIZE;
    let mut t = fleet(1, 1, true);
    let limits = t.orch.h2_v4_unbound_blocks.limits;
    let peers: Vec<_> = (0..4).map(|_| PeerId::random()).collect();
    for n in 0..24_u8 {
        let peer = peers[usize::from(n) % peers.len()];
        let hash = B256::repeat_byte(n + 1);
        t.orch.hold_unbound_body(hash, peer, vec![0; LARGEST]);
        let bodies = &t.orch.h2_v4_unbound_blocks;
        assert!(bodies.contains_key(&hash));
        assert!(bodies.bytes() <= limits.bytes);
        assert!(bodies.bytes_of(peer) <= limits.bytes_per_peer);
    }
    assert_eq!(t.orch.h2_v4_unbound_blocks.len(), 8);
}

/// The leader's body stays too when it comes between many others, also with
/// room for few bodies only.
#[tokio::test]
async fn the_leaders_body_stays_when_it_comes_among_others() {
    for count in [512, 4] {
        let mut t = fleet(1, 1, true);
        let leaders = t.block(&t.genesis, 1, 0);
        bound_bodies(&mut t, &leaders, 8, 3);
        t.orch.h2_v4_unbound_blocks.limits.count = count;
        let leaders_peer = std::mem::replace(&mut t.peer, PeerId::random());
        for block in unsealed(&t, 1, 0, 40) {
            t.gov5(&block, false).await;
        }
        let other = std::mem::replace(&mut t.peer, leaders_peer);
        t.gov5(&leaders, false).await;
        t.peer = other;
        for block in unsealed(&t, 1, 40, 40) {
            t.gov5(&block, false).await;
        }
        assert!(t.orch.h2_v4_unbound_blocks.len() <= count);
        t.propose(1, leaders.hash()).await;
        t.settle().await;
        assert_eq!(t.el.started(), [leaders.hash()], "{count}");
        assert!(t.fetches().is_empty(), "{count}");
    }
}

/// However many bodies of the current view come, few seals are checked: two that
/// fail per peer and eight in all. One large body that makes many go adds none.
#[tokio::test]
async fn few_seals_are_checked_in_a_view() {
    for (senders, checks) in [(1, 2), (6, 8)] {
        let mut t = fleet(1, 1, true);
        let leaders = t.block(&t.genesis, 1, 0);
        t.gov5(&leaders, false).await;
        let peers: Vec<_> = (0..senders).map(|_| PeerId::random()).collect();
        for (n, block) in unsealed(&t, 1, 0, 600).iter().enumerate() {
            t.peer = peers[n % peers.len()];
            t.gov5(block, false).await;
        }
        let made = t.orch.h2_v4_unbound_blocks.seal_checks;
        assert!((1..=checks).contains(&made), "{senders}: {made}");

        let large = t.orch.h2_v4_unbound_blocks.limits.bytes_per_peer;
        let hash = B256::repeat_byte(9);
        t.orch.hold_unbound_body(hash, t.peer, vec![0; large]);
        let bodies = &t.orch.h2_v4_unbound_blocks;
        assert_eq!(bodies.bytes_of(t.peer), large, "{senders}");
        assert!(bodies.contains_key(&hash), "{senders}");
        assert!(bodies.contains_key(&leaders.hash()), "{senders}");
        assert!(bodies.seal_checks <= checks, "{senders}");
    }
}

/// A block that the leader made for an earlier view and proposes again in the
/// current one: its body stays and runs without a fetch.
#[tokio::test]
async fn the_body_of_a_block_proposed_again_stays() {
    let mut t = fleet(5, 1, true);
    let block = t.block(&t.genesis, 1, 0);
    bound_bodies(&mut t, &block, 8, 3);
    t.gov5(&block, false).await;
    for other in unsealed(&t, 1, 0, 20) {
        t.gov5(&other, false).await;
    }
    t.propose(5, block.hash()).await;
    t.settle().await;
    assert_eq!(t.el.started(), [block.hash()]);
    assert!(t.fetches().is_empty());
}

/// The body for the next view comes before that view: it stays and runs without
/// a fetch.
#[tokio::test]
async fn the_leaders_body_of_the_next_view_stays() {
    let mut t = fleet(1, 1, true);
    let parent = t.block(&t.genesis, 1, 0);
    t.push(&parent).await;
    t.settle().await;
    let block = t.block(&parent, 2, 0);
    bound_bodies(&mut t, &block, 8, 3);
    t.gov5(&block, false).await;
    for view in [2, 1] {
        for other in unsealed(&t, view, 0, 20) {
            t.gov5(&other, false).await;
        }
    }
    assert!(t.orch.h2_v4_unbound_blocks.contains_key(&block.hash()));
    let justify = t.qc(1, parent.hash());
    t.propose_on(2, block.hash(), justify).await;
    t.settle().await;
    assert_eq!(t.el.started(), [parent.hash(), block.hash()]);
    assert!(!t.fetches().contains(&block.hash()));
}

/// A bound body of the current view goes after the leader's unbound ones.
#[tokio::test]
async fn a_bound_body_of_the_current_view_goes_last() {
    let mut t = fleet(1, 1, true);
    let named = unsealed(&t, 1, 0, 1).remove(0);
    let leaders = t.blocks(1, 2);
    let new = unsealed(&t, 1, 1, 1).remove(0);
    bound_bodies(&mut t, &named, 8, 3);
    t.orch.remember_h2_v4_block_view(named.hash(), 1);
    for block in [&named, &leaders[0], &leaders[1], &new] {
        let rlp = gov5_wire_block(&block.encode(), block.header.beneficiary);
        t.orch.hold_unbound_body(block.hash(), t.peer, rlp);
    }
    let bodies = &t.orch.h2_v4_unbound_blocks;
    assert!(bodies.contains_key(&named.hash()));
    assert!(!bodies.contains_key(&leaders[0].hash()));
    assert!(bodies.contains_key(&leaders[1].hash()));
    assert!(bodies.contains_key(&new.hash()));
}

/// The network's lane is full when a body is dropped, when it is named and when
/// it is asked for: the fetch leaves once the lane has room.
#[tokio::test]
async fn a_fetch_that_finds_the_lane_full_is_sent_later() {
    async fn lane_has_room(t: &mut Fleet) {
        assert!(t.fetches().is_empty());
        *t.network.gov5_lane_full.lock().unwrap() = false;
        tokio::time::sleep(Duration::from_millis(300)).await;
        t.orch.retry_expired_h2_v4_fetches();
    }

    // An unbound body.
    let mut t = fleet(1, 1, true);
    let blocks = t.blocks(1, 4);
    bound_bodies(&mut t, &blocks[0], 8, 3);
    for block in &blocks {
        *t.network.gov5_lane_full.lock().unwrap() = block == &blocks[3];
        t.gov5(block, true).await;
    }
    assert!(!t.orch.h2_v4_unbound_blocks.contains_key(&blocks[2].hash()));
    t.propose(1, blocks[2].hash()).await;
    t.settle().await;
    lane_has_room(&mut t).await;
    assert_eq!(t.fetches(), [blocks[2].hash()]);
    t.gov5(&blocks[2], true).await;
    t.settle().await;
    assert_eq!(t.el.started(), [blocks[2].hash()]);

    // A bound one.
    let mut t = fleet(1, 1, true);
    let blocks = unsealed(&t, 2, 0, 2);
    bound_bodies(&mut t, &blocks[0], 8, 1);
    t.orch.remember_h2_v4_block_view(blocks[0].hash(), 2);
    let delivered = Arc::clone(&t.network.gov5_delivered);
    delivered.lock().unwrap().insert(blocks[0].hash());
    *t.network.gov5_lane_full.lock().unwrap() = true;
    for block in &blocks {
        let rlp = gov5_wire_block(&block.encode(), block.header.beneficiary);
        t.orch.hold_unbound_body(block.hash(), t.peer, rlp);
    }
    lane_has_room(&mut t).await;
    assert_eq!(t.fetches(), [blocks[0].hash()]);

    // A request of its own.
    let mut t = fleet(1, 1, true);
    let hash = B256::repeat_byte(7);
    *t.network.gov5_lane_full.lock().unwrap() = true;
    t.orch.request_h2_v4_gov5_block(t.peer, hash);
    lane_has_room(&mut t).await;
    assert_eq!(t.fetches(), [hash]);
}

/// A reverse walk whose bodies come from one peer and pass its bound together:
/// all of them run.
#[tokio::test]
async fn a_reverse_walk_is_not_cut_by_the_bounds() {
    let mut t = fleet(1, 1, true);
    let blocks = chain(&t, 10, |n| n + 1);
    bound_bodies(&mut t, &blocks[0], 3, 2);
    t.certify(10, blocks[9].hash()).await;
    t.serve(&blocks).await;
    let want: Vec<_> = blocks.iter().map(Profile1Header::hash).collect();
    assert_eq!(t.executed(), want);
}
