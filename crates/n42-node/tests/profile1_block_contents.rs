//! Profile 1: block data that comes with a block's own header and other
//! contents (rewards or transactions) leaves nothing behind for the block's
//! hash. The consensus service runs with reth's engine validator and the
//! deferred check as the node uses them; the block itself, pushed before or
//! after such data, is imported and gets this member's Round-1 vote in its
//! view.

use alloy_consensus::Header;
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256};
use alloy_rpc_types_engine::{
    ExecutionData, ForkchoiceState, ForkchoiceUpdated, PayloadAttributes, PayloadId, PayloadStatus,
    PayloadStatusEnum,
};
use n42_chainspec::{
    ValidatorInfo,
    profile1::{Profile1Config, Profile1Header, profile1_chain_spec},
};
use n42_consensus::{
    ConsensusEngine, EpochManager, LeaderSchedule, N42HeaderProfile, ValidatorSet, VoteRules,
};
use n42_consensus_service::{
    ConsensusService,
    consensus_state::SharedConsensusState,
    deferred_check::DeferredCheck,
    el::{BuiltBlock, ElError, ExecutionLayer, ResolveKind},
    net_port::ConsensusNetwork,
    orchestrator::BlockDataBroadcast,
    profile1_header::Profile1ImportGate,
};
use n42_network::{
    BlockSyncRequest, BlockSyncResponse, NetworkError, NetworkEvent, PeerId,
    h2_v4::{H2V4ChainIdentity, H2V4Envelope},
    h2_wire::H2Message,
};
use n42_node::{
    el::DeferredChecker, engine_types::N42EngineTypes, engine_validator::N42EngineValidator,
    qmdb_state_root::Gov5QmdbStateRootStore,
};
use n42_primitives::{
    BlsSecretKey, ConsensusMessage,
    consensus::{Proposal, QuorumCertificate},
};
use n42_tx_types::N42TxEnvelope;
use reth_chainspec::ChainSpec;
use reth_engine_tree::tree::{
    EngineApiTreeState, TreeConfig,
    payload_validator::{BasicEngineValidator, BlockOrPayload, TreeCtx},
};
use reth_primitives_traits::SealedHeader;
use reth_provider::{
    StateProviderFactory as _, providers::BlockchainProvider,
    test_utils::create_test_provider_factory_with_node_types,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    time::Duration,
};
use tokio::sync::mpsc;

/// This member; the leader of view 1 is member 1.
const ME: u32 = 3;

fn read_json(path: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn hex_bytes(value: &Value) -> Vec<u8> {
    alloy_primitives::hex::decode(value.as_str().unwrap()).unwrap()
}

type Judged = (B256, Result<(), String>);
type Import = (
    ExecutionData,
    tokio::sync::oneshot::Sender<Result<(), String>>,
);

/// reth's engine validator on its own thread, and the node's deferred check.
struct RealEl {
    payloads: Mutex<std_mpsc::Sender<Import>>,
    checker: DeferredChecker,
    judged: Mutex<Vec<Judged>>,
    /// The payloads that reached the import, as JSON.
    seen: Mutex<Vec<Vec<u8>>>,
}

impl RealEl {
    fn new(spec: Arc<ChainSpec>) -> eyre::Result<Self> {
        let factory =
            create_test_provider_factory_with_node_types::<n42_node::N42Node>(spec.clone());
        let genesis_hash = reth_db_common::init::init_genesis(&factory)?;
        let overlay = factory.overlay_manager().clone();
        let provider = BlockchainProvider::new(factory)?;
        let tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)?;
        let directory = tempfile::tempdir()?;
        let store = Arc::new(Gov5QmdbStateRootStore::persistent(
            genesis_hash,
            B256::from(tree.root()),
            tree.snapshot(),
            100,
            directory.path().join("state.bin"),
        )?);
        let pool = n42_consensus::shared_committee_pool(
            &n42_consensus::CommitteePoolConfig::from_genesis(&spec.genesis)?.unwrap(),
        )?;
        let checker = DeferredChecker::new(spec.clone(), {
            let provider = provider.clone();
            move |hash| provider.state_by_block_hash(hash).ok()
        });
        let (tx, rx) = std_mpsc::channel::<Import>();
        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _runtime = runtime.enter();
            let _directory = directory;
            let genesis: SealedHeader<Header> = spec.sealed_genesis_header();
            let config = TreeConfig::default();
            let mut state = EngineApiTreeState::new(
                10,
                10,
                config.invalid_header_hit_eviction_threshold(),
                genesis.num_hash(),
                reth_engine_tree::engine::EngineApiKind::Ethereum,
                overlay.clone(),
            );
            let canonical = provider.canonical_in_memory_state();
            let mut engine = BasicEngineValidator::new(
                provider.clone(),
                Arc::new(
                    n42_consensus::N42Consensus::new(spec.clone())
                        .with_header_profile(N42HeaderProfile::Gov5H2)
                        .with_profile1_header_gate(
                            n42_node::profile1_header_gate(&spec.genesis)
                                .unwrap()
                                .unwrap(),
                        )
                        .with_committee_pool(pool),
                ),
                n42_execution::N42EvmConfig::new(spec.clone()),
                N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2),
                config,
                Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
                overlay,
                reth_tasks::Runtime::test(),
            )
            .with_state_root_strategy(Arc::new(
                n42_node::qmdb_state_root::Gov5QmdbStateRootStrategy::new(store)
                    .with_chain_spec(spec),
            ));
            for (payload, reply) in rx {
                let result = engine
                    .validate_block_with_state::<N42EngineTypes>(
                        BlockOrPayload::Payload(payload),
                        TreeCtx::new(&mut state, &canonical),
                    )
                    .map(drop)
                    .map_err(|error| error.to_string());
                let _ = reply.send(result);
            }
        });
        Ok(Self {
            payloads: Mutex::new(tx),
            checker,
            judged: Mutex::default(),
            seen: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl ExecutionLayer for RealEl {
    async fn new_payload(&self, payload: ExecutionData) -> Result<PayloadStatus, ElError> {
        let hash = payload.block_hash();
        let bytes = serde_json::to_vec(&payload).unwrap();
        self.seen.lock().unwrap().push(bytes);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.payloads.lock().unwrap().send((payload, tx)).unwrap();
        let result = rx.await.unwrap();
        self.judged.lock().unwrap().push((hash, result.clone()));
        Ok(match result {
            Ok(()) => PayloadStatus::new(PayloadStatusEnum::Valid, Some(hash)),
            Err(validation_error) => {
                PayloadStatus::from_status(PayloadStatusEnum::Invalid { validation_error })
            }
        })
    }

    async fn fork_choice_updated(&self, _: ForkchoiceState) -> Result<ForkchoiceUpdated, ElError> {
        Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
    }

    async fn fork_choice_updated_with_attrs(
        &self,
        _: ForkchoiceState,
        _: PayloadAttributes,
    ) -> Result<ForkchoiceUpdated, ElError> {
        Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
    }

    async fn resolve_payload(
        &self,
        _: PayloadId,
        _: ResolveKind,
    ) -> Option<Result<BuiltBlock, ElError>> {
        None
    }

    async fn deferred_check(&self, payload: &ExecutionData) -> DeferredCheck {
        self.checker.check(payload)
    }

    async fn payload_is_its_block(&self, payload: &ExecutionData) -> bool {
        self.checker.is_its_block(payload)
    }

    fn runs_deferred_check(&self) -> bool {
        true
    }
}

/// A network that keeps the messages this member sends.
#[derive(Default)]
struct Sent(Mutex<Vec<H2Message>>);

impl Sent {
    /// The views of this member's Round-1 votes for `block_hash`.
    fn votes(&self, block_hash: B256) -> Vec<u64> {
        let sent = self.0.lock().unwrap();
        sent.iter()
            .filter_map(|message| match message {
                H2Message::Vote(vote) if vote.block_hash == block_hash => Some(vote.view),
                _ => None,
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl ConsensusNetwork for Sent {
    fn broadcast_consensus(&self, _: ConsensusMessage) -> Result<(), NetworkError> {
        Ok(())
    }
    fn broadcast_h2_v4(&self, envelope: H2V4Envelope) -> Result<(), NetworkError> {
        self.0.lock().unwrap().push(envelope.message);
        Ok(())
    }
    fn validator_peer(&self, _: u32) -> Option<PeerId> {
        None
    }
    fn send_direct(&self, _: PeerId, _: ConsensusMessage) -> Result<(), NetworkError> {
        Ok(())
    }
    fn all_validator_peers(&self) -> Vec<(u32, PeerId)> {
        Vec::new()
    }
    fn forward_tx_batch(&self, _: PeerId, _: Vec<Vec<u8>>) -> Result<(), NetworkError> {
        Ok(())
    }
    fn publish_gov5_transactions(&self, _: Vec<Vec<u8>>) -> Result<(), NetworkError> {
        Ok(())
    }
    fn request_sync(&self, _: PeerId, _: BlockSyncRequest) -> Result<(), NetworkError> {
        Ok(())
    }
    fn request_gov5_block_by_hash(&self, _: PeerId, _: B256) -> Result<(), NetworkError> {
        Ok(())
    }
    fn request_gov5_range(&self, _: PeerId, _: u64, _: u64) -> Result<(), NetworkError> {
        Ok(())
    }
    async fn cancel_gov5_block_fetch_reliable(&self, _: B256) -> Result<(), NetworkError> {
        Ok(())
    }
    fn rearm_gov5_block_fetch(&self, _: B256) -> Result<(), NetworkError> {
        Ok(())
    }
    fn broadcast_blob_sidecar(&self, _: Vec<u8>) -> Result<(), NetworkError> {
        Ok(())
    }
    async fn announce_block_reliable(&self, _: Vec<u8>) -> Result<(), NetworkError> {
        Ok(())
    }
    async fn broadcast_gov5_block_reliable(&self, _: Vec<u8>) -> Result<(), NetworkError> {
        Ok(())
    }
    async fn send_block_direct_reliable(
        &self,
        _: PeerId,
        _: Arc<Vec<u8>>,
    ) -> Result<(), NetworkError> {
        Ok(())
    }
    async fn send_sync_response_reliable(
        &self,
        _: u64,
        _: BlockSyncResponse,
    ) -> Result<(), NetworkError> {
        Ok(())
    }
    async fn authenticate_validator_peer_reliable(
        &self,
        _: PeerId,
        _: u32,
    ) -> Result<(), NetworkError> {
        Ok(())
    }
    async fn replace_expected_validator_peers_reliable(
        &self,
        _: HashMap<u32, PeerId>,
    ) -> Result<(), NetworkError> {
        Ok(())
    }
    async fn set_validator_context(&self, _: u32, _: u32) {}
}

struct Chain {
    spec: Arc<ChainSpec>,
    config: Profile1Config,
    genesis: Profile1Header,
    keys: Vec<BlsSecretKey>,
    /// V5's block 1 and its transactions.
    block: Profile1Header,
    transactions: Vec<N42TxEnvelope>,
}

fn chain() -> Chain {
    let v5 = read_json("testdata/profile1/gov5/V5/header_validity.json");
    let mut genesis = read_json("../n42-chainspec/testdata/profile1/V1/genesis_8s.json");
    for (who, account) in v5["allocAdditions"].as_object().unwrap() {
        genesis["alloc"][who] = account.clone();
    }
    let (spec, config, genesis) = profile1_chain_spec(&genesis).unwrap();
    let v1 = read_json("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json");
    let keys = v1["validators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|validator| {
            let key: [u8; 32] = hex_bytes(&validator["blsSecretKey"]).try_into().unwrap();
            BlsSecretKey::from_bytes(&key).unwrap()
        });
    let block = &v5["blocks"][0];
    let transactions = block["transactions"].as_array().unwrap().iter();
    Chain {
        spec: Arc::new(spec),
        config,
        keys: keys.collect(),
        block: Profile1Header::decode(&hex_bytes(&block["rlp"])).unwrap(),
        transactions: transactions
            .map(|raw| N42TxEnvelope::decode_2718(&mut hex_bytes(raw).as_slice()).unwrap())
            .collect(),
        genesis,
    }
}

impl Chain {
    /// Block 1 at slot `n`, so that each case has a block of its own.
    fn block_at(&self, n: u64) -> Profile1Header {
        let mut block = self.block.clone();
        block.header.timestamp += 8 * n;
        block.seal(&self.keys[1]).unwrap();
        block
    }

    fn payload(&self, header: &Profile1Header) -> ExecutionData {
        let rewards = [header.header.beneficiary, self.config.dev_faucet_address].map(|address| {
            n42_consensus::Gov5Reward {
                address,
                amount: self.config.dev_block_reward,
            }
        });
        let wire = n42_network::encode_profile1_block_rlp(header, &self.transactions, &rewards);
        let decoded = n42_network::decode_profile1_block_rlp(&wire).unwrap();
        n42_consensus_service::replay_import::build_gov5_gossip_execution_data(&decoded).unwrap()
    }
}

fn block_data(header: &Profile1Header, payload: &ExecutionData) -> Vec<u8> {
    bincode::serialize(&BlockDataBroadcast {
        block_hash: header.hash(),
        view: header.extra().unwrap().view,
        payload_json: serde_json::to_vec(payload).unwrap(),
        timestamp: header.header.timestamp,
        execution_output: None,
        leader_ready_unix_ms: 0,
        native_header_rlp: Some(header.encode()),
    })
    .unwrap()
}

/// Changes the contents of a payload; its header fields and hash stay.
type Change = fn(&mut ExecutionData);

async fn case(
    chain: &Chain,
    n: u64,
    name: &str,
    change: Change,
    other_first: bool,
) -> eyre::Result<()> {
    let block = chain.block_at(n);
    let hash = block.hash();
    let infos: Vec<_> = chain
        .keys
        .iter()
        .map(|key| ValidatorInfo {
            address: Address::ZERO,
            bls_public_key: key.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    let validators = ValidatorSet::new(&infos, 1);
    let (output_tx, output_rx) = mpsc::channel(1024);
    let mut engine = ConsensusEngine::with_recovered_state(
        ME,
        chain.keys[ME as usize].clone(),
        EpochManager::new(validators.clone()),
        60_000,
        120_000,
        output_tx,
        1,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        0,
    );
    engine.set_leader_schedule(LeaderSchedule {
        tenure: 1,
        rotate_on_timeout_from: None,
    });
    engine.set_vote_rules(VoteRules::PROFILE1);
    let identity = H2V4ChainIdentity {
        chain_id: chain.config.chain_id,
        genesis_hash: chain.genesis.hash(),
    };
    let network = Arc::new(Sent::default());
    let el = Arc::new(RealEl::new(chain.spec.clone())?);
    let (consensus_tx, consensus_rx) = mpsc::channel(64);
    let (_net_tx, net_rx) = mpsc::channel(64);
    let service = ConsensusService::with_execution_layer(
        engine,
        network.clone(),
        consensus_rx,
        net_rx,
        output_rx,
        el.clone(),
        Arc::new(SharedConsensusState::new(validators)),
        chain.genesis.hash(),
        0,
        Address::ZERO,
    )
    .with_h2_v4_participant(identity)
    .with_profile1_gate(Profile1ImportGate::new(&chain.config, chain.genesis.clone()).unwrap());
    let service = tokio::spawn(service.run());

    let source = PeerId::random();
    let genuine = chain.payload(&block);
    let mut other = genuine.clone();
    change(&mut other);
    assert_ne!(serde_json::to_vec(&genuine)?, serde_json::to_vec(&other)?);
    let mut pushes = [&genuine, &other];
    if other_first {
        pushes.reverse();
    }
    for payload in pushes {
        let data = block_data(&block, payload);
        consensus_tx
            .send(NetworkEvent::BlockAnnouncement {
                source,
                data: data.into(),
            })
            .await?;
        // Whatever these bytes lead to has happened before the next ones come.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let message =
        n42_primitives::consensus::h2_v4_proposal_signing_message(identity, 1, hash, B256::ZERO);
    let proposal = ConsensusMessage::Proposal(Proposal {
        view: 1,
        block_hash: hash,
        justify_qc: QuorumCertificate::genesis(),
        proposer: 1,
        signature: chain.keys[1].sign_h2_v4(&message),
        prepare_qc: None,
        tx_root_hash: None,
        validator_changes: None,
    });
    let envelope = Box::new(n42_network::consensus_to_h2_v4(identity, &proposal)?);
    consensus_tx
        .send(NetworkEvent::H2V4Message { source, envelope })
        .await?;

    for _ in 0..100 {
        if !network.votes(hash).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        network.votes(hash),
        [1],
        "{name}: the vote for the block, once, in its view"
    );
    let judged = el.judged.lock().unwrap().clone();
    assert_eq!(
        judged,
        [(hash, Ok(()))],
        "{name}: only the block itself reaches the import"
    );
    assert!(
        *el.seen.lock().unwrap() == [serde_json::to_vec(&genuine)?],
        "{name}: with its own contents"
    );
    service.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn other_contents_under_a_blocks_header_leave_nothing_behind() -> eyre::Result<()> {
    let chain = chain();
    n42_consensus::remember_gov5_native_header(&chain.genesis.encode());
    let directory = tempfile::tempdir()?;
    n42_consensus::install_executed_fields_log(
        &directory.path().join("executed_fields.log"),
        chain.genesis.hash(),
        &chain.genesis.header,
    )?;
    let rewards: Change = |data| {
        data.payload.as_v2_mut().unwrap().withdrawals[0].amount += 1;
    };
    // Import alone would take these: they are not part of what it executes.
    let reward_index: Change = |data| {
        data.payload.as_v2_mut().unwrap().withdrawals[0].validator_index += 1;
    };
    let transactions: Change = |data| data.payload.as_v1_mut().transactions.clear();
    let mut n = 0;
    for (name, change) in [
        ("rewards", rewards),
        ("reward index", reward_index),
        ("transactions", transactions),
    ] {
        for other_first in [true, false] {
            n += 1;
            let name = format!("{name}, first: {other_first}");
            case(&chain, n, &name, change, other_first).await?;
        }
    }
    Ok(())
}
