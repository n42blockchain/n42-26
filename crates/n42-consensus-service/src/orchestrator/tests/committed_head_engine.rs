//! devlog-283, second review finding 1, through the real engine and the real
//! resolver (no scripted verdicts): a validator rebuilt from an empty
//! datadir (no journal, no lock, no marker) whose chain was filled by sync
//! must not vote on a sibling of a committed block before it holds a
//! verified C (a stored header carries a commit that does not verify here); after a verified CommitQC it votes only on the committed
//! chain.

use super::*;
use crate::committed_head_resolver::{
    EmbeddedQcs, HashBoundLinks, MarkerResolver, SeedInputs, seed_marker,
};
use crate::persistence::FileVoteLog;
use alloy_consensus::Header;
use n42_consensus::ConsensusEvent;
use n42_consensus::committed_head::{ChainView, CommittedHeadResolver, Link, Marker};
use n42_consensus::protocol::quorum::VoteCollector;
use n42_primitives::consensus::{Decide, Proposal};

mod beside;
mod disk_guard;
mod evidence;
mod found_fork;
mod higher_view;
mod late_commits;
mod late_header;
mod passed_by;
mod passed_while_waiting;
mod range_marker;
pub(super) mod restored_lock;
mod sources;
mod stop_lines;
mod waiting_file;

const N: u8 = 7;
const ME: u8 = 3;

fn vset() -> ValidatorSet {
    let validators: Vec<_> = (0..N)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: test_key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&validators, 2)
}

fn identity() -> n42_primitives::consensus::H2V4ChainIdentity {
    n42_primitives::consensus::H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x42),
    }
}

fn genesis() -> Marker {
    Marker::Genesis {
        hash: identity().genesis_hash,
    }
}

/// The store's headers plus the CommitQCs some of them carry.
struct Carrying<L> {
    links: L,
    qcs: HashMap<B256, n42_network::h2_wire::H2QuorumCertificate>,
}

impl<L: ChainView> ChainView for Carrying<L> {
    fn link(&self, block: B256) -> Option<Link> {
        self.links.link(block)
    }
}

impl<L> EmbeddedQcs for Carrying<L> {
    fn embedded_qc(&self, block: B256) -> Option<n42_network::h2_wire::H2QuorumCertificate> {
        self.qcs.get(&block).cloned()
    }
}

/// `qc()`'s certificate as a header carries it.
fn wire(qc: QuorumCertificate) -> n42_network::h2_wire::H2QuorumCertificate {
    n42_network::h2_wire::H2QuorumCertificate {
        view: qc.view,
        block_hash: qc.block_hash,
        aggregate_signature: qc.aggregate_signature.to_bytes().to_vec(),
        signers_bitmap: vec![N, 0, 0b11_0111],
    }
}

fn resolver_at<L: ChainView + EmbeddedQcs + Send + Sync>(
    marker: Marker,
    links: L,
    head: B256,
    height: u64,
) -> MarkerResolver<L> {
    MarkerResolver::new(marker, links)
        .with_reseed(identity(), vset())
        .with_store_head(Box::new(move || Some((height, head))))
}

type Store = Arc<Mutex<HashMap<B256, Arc<[u8]>>>>;

fn put(store: &Store, parent: B256, number: u64, salt: u64) -> B256 {
    let raw = n42_consensus::Gov5NativeHeader::from_header(Header {
        parent_hash: parent,
        number,
        timestamp: salt,
        ..Default::default()
    })
    .encode();
    let hash = alloy_primitives::keccak256(&raw);
    store.lock().unwrap().insert(hash, Arc::from(raw));
    hash
}

/// A Round-1 QC (members 0, 1, 2, 4, 5) or, with `commit`, a CommitQC.
fn qc(engine: &ConsensusEngine, view: u64, block: B256, commit: bool) -> QuorumCertificate {
    let profile = engine.signing_profile();
    let message = if commit {
        profile.commit_message(view, block, B256::ZERO)
    } else {
        profile.vote_message(view, block)
    };
    let mut collector = VoteCollector::new(view, block, u32::from(N));
    for i in [0u8, 1, 2, 4, 5] {
        collector
            .add_vote(u32::from(i), profile.sign(&test_key(i), &message))
            .unwrap();
    }
    collector
        .build_qc_with_profile_message(&vset(), &message, profile)
        .unwrap()
}

fn proposal(
    engine: &ConsensusEngine,
    view: u64,
    block: B256,
    justify: QuorumCertificate,
) -> Proposal {
    let profile = engine.signing_profile();
    let leader = (view % u64::from(N)) as u32;
    let message = profile.proposal_message(view, block, &None);
    Proposal {
        view,
        block_hash: block,
        justify_qc: justify,
        proposer: leader,
        signature: profile.sign(&test_key(leader as u8), &message),
        prepare_qc: None,
        tx_root_hash: None,
        validator_changes: None,
    }
}

fn import(engine: &mut ConsensusEngine, block_hash: B256, parent_hash: B256) {
    engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash,
            parent_hash,
        })
        .unwrap();
}

fn round1_votes(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<(u64, B256)> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|output| match output {
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote))
            | EngineOutput::BroadcastMessage(ConsensusMessage::Vote(vote)) => {
                Some((vote.view, vote.block_hash))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_rebuilt_validator_votes_only_on_the_committed_chain() {
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");

    // Sync filled the chain: blocks 1..=50, and a sibling of block 40.
    let store: Store = Arc::default();
    let mut main = vec![identity().genesis_hash];
    for height in 1..=50 {
        main.push(put(&store, main[height - 1], height as u64, 0));
    }
    let sibling40 = put(&store, main[39], 40, 7);
    let sibling44 = put(&store, main[43], 44, 9);
    // Empty datadir: no marker, no snapshot, no lock, no anchor, and the
    // start saw an empty chain (sync ran afterwards).
    let seed = seed_marker(
        &SeedInputs::default(),
        &links_of(&store),
        identity(),
        &vset(),
    );
    assert_eq!(seed.marker, genesis());
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let links = Carrying {
        links: links_of(&store),
        qcs: HashMap::from([(main[50], wire(qc(&probe, 49, main[49], false)))]),
    };
    let resolver = Arc::new(resolver_at(seed.marker, links, main[50], 50));

    let (output_tx, mut rx) = mpsc::channel(256);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(ME),
        test_key(ME),
        EpochManager::new(vset()),
        60_000,
        120_000,
        output_tx,
        60,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        0,
        0,
        Arc::new(FileVoteLog::open(vote_log).unwrap()),
    );
    engine.enable_h2_v4_signing(identity());
    engine.set_committed_head_resolver(resolver.clone());

    // A proposal for the sibling of block 40 arrives before any Decide.
    let justify = qc(&engine, 59, main[39], false);
    let message = proposal(&engine, 60, sibling40, justify);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
        .unwrap();
    // The import gate (devlog-276) releases the vote once the block is
    // imported on its justify block; the committed-head gate then holds it.
    import(&mut engine, sibling40, main[39]);
    assert!(
        round1_votes(&mut rx).is_empty(),
        "no vote before a verified C"
    );
    assert!(engine.committed_head_holding(), "the vote waits");
    // The store's chain names a commit that does not verify: votes wait for
    // one that does.
    assert_eq!(resolver.marker(), Marker::Unavailable);
    assert_eq!(
        resolver.verdict(sibling40, None).label(),
        "marker_unavailable"
    );
    engine.recheck_committed_head().unwrap();
    assert!(round1_votes(&mut rx).is_empty(), "still no vote");

    // A verified CommitQC for block 45 (Decide of view 60): C = block 45.
    let commit = qc(&engine, 60, main[45], true);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
            view: 60,
            block_hash: main[45],
            commit_qc: commit,
            validator_changes_hash: B256::ZERO,
        })))
        .unwrap();
    assert_eq!(
        resolver.marker(),
        Marker::Committed {
            hash: main[45],
            view: 60
        }
    );
    assert!(
        !engine.committed_head_holding(),
        "the view change dropped the held vote"
    );
    assert!(round1_votes(&mut rx).is_empty());

    // View 61: a block whose header puts it at height 44 off the committed
    // chain is refused, whatever its proposal's justify says.
    let justify = qc(&engine, 60, main[45], false);
    let message = proposal(&engine, 61, sibling44, justify);
    let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)));
    import(&mut engine, sibling44, main[45]);
    assert!(
        round1_votes(&mut rx).is_empty(),
        "a block off the committed chain gets no vote"
    );
    assert!(!engine.committed_head_holding(), "a refusal is not held");

    // View 62: block 46 extends C and gets the vote.
    let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
        view: 61,
        block_hash: main[45],
        commit_qc: qc(&engine, 61, main[45], true),
        validator_changes_hash: B256::ZERO,
    })));
    let _ = round1_votes(&mut rx);
    let justify = qc(&engine, 61, main[45], false);
    let message = proposal(&engine, 62, main[46], justify);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
        .unwrap();
    import(&mut engine, main[46], main[45]);
    assert_eq!(round1_votes(&mut rx), vec![(62, main[46])]);
}

fn engine_at(
    view: u64,
    vote_log: std::path::PathBuf,
    resolver: Arc<dyn CommittedHeadResolver>,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    engine_locked_at(view, QuorumCertificate::genesis(), vote_log, resolver)
}

/// An engine as a restart with `lock` and no commit seen leaves it.
fn engine_locked_at(
    view: u64,
    lock: QuorumCertificate,
    vote_log: std::path::PathBuf,
    resolver: Arc<dyn CommittedHeadResolver>,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    let (output_tx, rx) = mpsc::channel(256);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(ME),
        test_key(ME),
        EpochManager::new(vset()),
        60_000,
        120_000,
        output_tx,
        view,
        lock,
        QuorumCertificate::genesis(),
        0,
        0,
        0,
        Arc::new(FileVoteLog::open(vote_log).unwrap()),
    );
    engine.enable_h2_v4_signing(identity());
    engine.set_committed_head_resolver(resolver);
    (engine, rx)
}

fn links_of(
    store: &Store,
) -> HashBoundLinks<impl Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync + use<>> {
    let store = Arc::clone(store);
    HashBoundLinks::new(move |hash: &B256| store.lock().unwrap().get(hash).cloned())
}

/// Delta review A: an empty-datadir start (Genesis marker) whose store was
/// then filled by a path that sends the engine no import event (range
/// sync) is asked for a sibling of committed block 1. The verdict asks the
/// store: its headers carry the commit of block 1, so the sibling is refused.
/// Negative control: without the store check the sibling, which also stands on
/// genesis, gets the vote.
#[test]
fn a_height_one_sibling_gets_no_vote_while_the_store_names_a_commit() {
    fn run(store_check: bool) -> Vec<(u64, B256)> {
        let dir = tempfile::tempdir().unwrap();
        let store: Store = Arc::default();
        let mut main = vec![identity().genesis_hash];
        for height in 1..=50 {
            main.push(put(&store, main[height - 1], height as u64, 0));
        }
        let sibling1 = put(&store, main[0], 1, 7);
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let links = Carrying {
            links: links_of(&store),
            qcs: HashMap::from([(main[2], wire(qc(&probe, 1, main[1], true)))]),
        };
        let mut resolver = MarkerResolver::new(genesis(), links).with_reseed(identity(), vset());
        if store_check {
            let head = main[50];
            resolver = resolver.with_store_head(Box::new(move || Some((50, head))));
        }
        let resolver = Arc::new(resolver);
        let (mut engine, mut rx) = engine_at(60, dir.path().join("vote_log.bin"), resolver.clone());
        let justify = qc(&engine, 59, main[0], false);
        propose(&mut engine, 60, sibling1, main[0], justify);
        engine.recheck_committed_head().unwrap();
        if store_check {
            let (hash, view) = (main[1], 1);
            assert_eq!(resolver.marker(), Marker::Committed { hash, view });
            assert!(!engine.committed_head_holding(), "refused");
        }
        round1_votes(&mut rx)
    }
    assert!(run(true).is_empty(), "no vote against the stored commit");
    assert_eq!(run(false).len(), 1, "negative control");
}

fn propose(
    engine: &mut ConsensusEngine,
    view: u64,
    block: B256,
    parent: B256,
    justify: QuorumCertificate,
) {
    let message = proposal(engine, view, block, justify);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
        .unwrap();
    import(engine, block, parent);
}

/// Ruling 60, chain 1217: block 1 has a Round-1 certificate, nothing is
/// committed, and block 2 is known. Block 2 gets the vote, and the leader of
/// the next view may build on it. The execution head follows every import, as
/// the node's forkchoice does.
#[test]
fn a_child_of_a_certified_first_block_is_voted_for_and_built_on_before_any_commit() {
    let dir = tempfile::tempdir().unwrap();
    let store: Store = Arc::default();
    let genesis_hash = identity().genesis_hash;
    let block1 = put(&store, genesis_hash, 1, 0);
    let block2 = put(&store, block1, 2, 0);
    let head = Arc::new(Mutex::new((0, genesis_hash)));
    let member = |name: &str| {
        let read = Arc::clone(&head);
        let resolver = MarkerResolver::new(genesis(), links_of(&store))
            .with_reseed(identity(), vset())
            .with_store_head(Box::new(move || Some(*read.lock().unwrap())));
        (dir.path().join(name), Arc::new(resolver))
    };
    let (log, resolver) = member("voter.bin");
    let (mut engine, mut rx) = engine_at(1, log, resolver.clone());
    *head.lock().unwrap() = (1, block1);
    let justify = QuorumCertificate::genesis();
    propose(&mut engine, 1, block1, genesis_hash, justify);
    *head.lock().unwrap() = (2, block2);
    let certificate = qc(&engine, 1, block1, false);
    propose(&mut engine, 2, block2, block1, certificate);
    assert_eq!(round1_votes(&mut rx), vec![(1, block1), (2, block2)]);
    assert_eq!(resolver.marker(), genesis());

    // Member 3 leads view 3, locked on block 2; its head stands there too.
    let (log, resolver) = member("leader.bin");
    let lock = qc(&engine, 2, block2, false);
    let (leader, _rx) = engine_locked_at(3, lock, log, resolver);
    assert_eq!(leader.may_propose(3), Ok(()));
}

/// Ruling 60: a member started from an imported snapshot casts its own commit
/// vote on the first live block, sees no commit and restarts. Its lock is that
/// block's Round-1 certificate and names no commit; the anchor is C.
#[test]
fn a_restart_after_the_first_commit_vote_on_an_imported_chain_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let store: Store = Arc::default();
    let mut main = vec![identity().genesis_hash];
    for height in 1..=43 {
        main.push(put(&store, main[height - 1], height as u64, 0));
    }
    // The import holds no header below the pivot, block 40.
    for block in &main[1..40] {
        store.lock().unwrap().remove(block);
    }
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let anchor = qc(&probe, 1000, main[41], true);
    let lock = qc(&probe, 1001, main[42], false);
    let start = |cp1_anchor: Option<QuorumCertificate>, view: u64, name: &str| {
        let inputs = SeedInputs {
            lock: Some(lock.clone()),
            cp1_anchor: cp1_anchor.map(Into::into),
            head: Some(main[41]),
            chain_has_blocks: true,
            ..Default::default()
        };
        let seed = seed_marker(&inputs, &links_of(&store), identity(), &vset());
        let resolver = Arc::new(resolver_at(seed.marker, links_of(&store), main[41], 41));
        engine_locked_at(view, lock.clone(), dir.path().join(name), resolver)
    };
    let (mut engine, mut rx) = start(Some(anchor.clone()), 1002, "voter.bin");
    propose(&mut engine, 1002, main[43], main[42], lock.clone());
    assert_eq!(round1_votes(&mut rx), vec![(1002, main[43])]);
    // Member 3 leads view 1004.
    let (leader, _rx) = start(Some(anchor), 1004, "leader.bin");
    assert_eq!(leader.may_propose(1004), Ok(()));

    // Without the anchor nothing names a commit: it waits.
    let (mut engine, mut rx) = start(None, 1002, "bare.bin");
    propose(&mut engine, 1002, main[43], main[42], lock.clone());
    assert!(round1_votes(&mut rx).is_empty());
    assert!(engine.committed_head_holding());
}

#[derive(Debug)]
struct Unasked;

impl CommittedHeadResolver for Unasked {
    fn verdict(&self, _: B256, _: Option<B256>) -> n42_consensus::committed_head::Verdict {
        unreachable!()
    }
    fn child_verdict(&self, _: B256) -> n42_consensus::committed_head::Verdict {
        unreachable!()
    }
}

fn asked(priority: &mut mpsc::Receiver<NetworkCommand>) -> Vec<B256> {
    std::iter::from_fn(|| priority.try_recv().ok())
        .filter_map(|command| match command {
            NetworkCommand::RequestGov5BlockByHash { block_hash, .. } => Some(block_hash),
            _ => None,
        })
        .collect()
}

type Lanes = (
    mpsc::Receiver<NetworkCommand>,
    mpsc::Receiver<NetworkCommand>,
);

/// A participant on `engine`, its network lanes (normal, priority) and the
/// sender of its network events.
fn participant(
    engine: ConsensusEngine,
    output_rx: mpsc::Receiver<EngineOutput>,
) -> (ConsensusService, Lanes, mpsc::Sender<NetworkEvent>) {
    let (cmd_tx, commands) = mpsc::channel(64);
    let (priority_tx, priority) = mpsc::channel(64);
    let (event_tx, event_rx) = mpsc::channel(64);
    let network = Arc::new(NetworkHandle::new(cmd_tx, priority_tx));
    let orch = ConsensusService::new(engine, network, event_rx, output_rx)
        .with_h2_v4_participant(identity());
    (orch, (commands, priority), event_tx)
}

/// Waits for the running loop to ask for `block`.
async fn asks_for(priority: &mut mpsc::Receiver<NetworkCommand>, block: B256) {
    let asked = async {
        loop {
            match priority.recv().await.expect("the loop runs") {
                NetworkCommand::RequestGov5BlockByHash { block_hash, .. }
                    if block_hash == block =>
                {
                    break;
                }
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), asked)
        .await
        .expect("asked for by hash");
}

/// Ruling 60: C is a verified commit whose block is not here. Nothing is held
/// and nobody's block names it: it is asked for when the first peer connects.
/// A vote on the lock's block goes; one not shown to extend C waits for it.
#[tokio::test]
async fn the_committed_heads_missing_block_is_fetched_at_the_start_and_votes_go_again() {
    let dir = tempfile::tempdir().unwrap();
    let (store, main, _) = chain_with_a_fork();
    let raw = store.lock().unwrap().remove(&main[46]).unwrap();
    let service = |name: &str| {
        let c = Marker::Committed {
            hash: main[46],
            view: 61,
        };
        let resolver = Arc::new(MarkerResolver::new(c, links_of(&store)));
        let (engine, output_rx) = engine_at(63, dir.path().join(name), resolver);
        participant(engine, output_rx)
    };
    // By the event alone, before any tick.
    let (mut orch, (_commands, mut priority), _events) = service("event.bin");
    orch.handle_network_event(NetworkEvent::PeerConnected(PeerId::random()))
        .await;
    assert_eq!(asked(&mut priority), vec![main[46]]);
    assert_eq!(orch.h2_v4_block_views.get(&main[46]), Some(&61));

    let waits = orch.engine.committed_head_verdict(main[45]);
    assert_eq!(waits.label(), "head_unknown");
    let justify = qc(&orch.engine, 62, main[47], false);
    propose(&mut orch.engine, 63, main[48], main[47], justify);
    assert_eq!(round1_votes(&mut orch.output_rx), vec![(63, main[48])]);
    store.lock().unwrap().insert(main[46], raw);
    assert_eq!(
        orch.engine.committed_head_verdict(main[45]).label(),
        "allow"
    );
    orch.h2_v4_fetch_requested_at.clear();
    orch.fetch_committed_head_gap();
    assert!(asked(&mut priority).is_empty(), "nothing is missing");
}

/// The same through the wire: the block that answers the request leaves its
/// header in the node's registry, and nothing is asked for any more.
#[tokio::test]
async fn the_fetched_block_of_the_committed_head_releases_the_vote() {
    use crate::committed_head_resolver::native_header_links;
    let dir = tempfile::tempdir().unwrap();
    let genesis_hash = identity().genesis_hash;
    let (block1, body1) = test_gov5_block_rlp(genesis_hash, 1, 61);
    let local: Store = Arc::default();
    let block2 = put(&local, block1, 2, 0x60_01);
    let block3 = put(&local, block2, 3, 0x60_01);
    for raw in local.lock().unwrap().values() {
        n42_consensus::remember_gov5_native_header(raw);
    }
    let c = Marker::Committed {
        hash: block1,
        view: 61,
    };
    let resolver = Arc::new(MarkerResolver::new(c, native_header_links()));
    let (engine, output_rx) = engine_at(63, dir.path().join("vote_log.bin"), resolver);
    let (mut orch, (_commands, mut priority), _events) = participant(engine, output_rx);
    orch.head_block_hash = genesis_hash;
    let justify = qc(&orch.engine, 62, block2, false);
    propose(&mut orch.engine, 63, block3, block2, justify);
    assert_eq!(round1_votes(&mut orch.output_rx), vec![(63, block3)]);
    let missing = Some((block1, 61));
    assert_eq!(orch.engine.committed_head_missing_link(), missing);

    let source = PeerId::random();
    orch.handle_network_event(NetworkEvent::PeerConnected(source))
        .await;
    // The lock's block is asked for beside it.
    assert!(asked(&mut priority).contains(&block1));
    orch.handle_network_event(NetworkEvent::Gov5BlockFetched {
        source,
        requested_hash: block1,
        rlp: body1.into(),
    })
    .await;
    assert_eq!(orch.engine.committed_head_missing_link(), None);
}

/// The missing header is the stored head's own: the request leaves, again with
/// the next peer when the first does not answer, and a normal request for a head
/// that is here still does not.
#[test]
fn the_stored_heads_own_header_is_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let store: Store = Arc::default();
    let head = put(&store, identity().genesis_hash, 1, 0);
    let raw = store.lock().unwrap().remove(&head).unwrap();
    let resolver = Arc::new(resolver_at(
        genesis(),
        Carrying {
            links: links_of(&store),
            qcs: HashMap::new(),
        },
        head,
        1,
    ));
    let (engine, output_rx) = engine_at(3, dir.path().join("vote_log.bin"), resolver);
    let (mut orch, (_commands, mut priority), _events) = participant(engine, output_rx);
    let peer = PeerId::random();
    orch.connected_peers.insert(peer);
    orch.head_block_hash = head;
    orch.head_block_number = 1;
    orch.request_h2_v4_gov5_block(peer, head);
    assert!(asked(&mut priority).is_empty());
    orch.fetch_committed_head_gap();
    assert_eq!(asked(&mut priority), vec![head]);
    let late = Instant::now() - super::super::H2_V4_FETCH_RETRY_TIMEOUT;
    orch.h2_v4_fetch_requested_at.insert(head, (late, peer));
    orch.retry_expired_h2_v4_fetches();
    assert_eq!(asked(&mut priority), vec![head]);

    store.lock().unwrap().insert(head, raw);
    orch.fetch_committed_head_gap();
    orch.h2_v4_fetch_requested_at.clear();
    orch.request_h2_v4_gov5_block(peer, head);
    assert!(asked(&mut priority).is_empty(), "it is here");
}

/// A hash nobody has is asked for every 2 s and warned about once a minute.
#[test]
fn a_fetch_nobody_answers_is_warned_about_once_a_minute() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("vote_log.bin");
    let (engine, output_rx) = engine_at(3, log, Arc::new(Unasked));
    let (mut orch, _lanes, _events) = participant(engine, output_rx);
    let start = Instant::now();
    let [a, b] = [1, 2].map(B256::repeat_byte);
    let mut warned = |hash, secs| orch.warns_of_fetch(hash, start + Duration::from_secs(secs));
    assert!(warned(a, 0));
    assert!(warned(b, 1), "another hash");
    assert!((1..30).all(|n| !warned(a, 2 * n)));
    assert!(warned(a, 60));
    assert!(!warned(a, 62));
}

/// The lock on disk is above the one in memory, as between a commit that ends an
/// abstention and a vote floor that could not be written. The commit vote leaves
/// all the same, and the disk keeps the higher lock.
#[test]
fn a_higher_lock_on_disk_costs_no_commit_vote() {
    use n42_consensus::VoteLogWriter;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("vote_log.bin");
    let (store, main, _) = chain_with_a_fork();
    let resolver = Arc::new(MarkerResolver::new(genesis(), links_of(&store)));
    let (mut engine, mut rx) = engine_at(4, log.clone(), resolver);
    let justify = qc(&engine, 3, main[3], false);
    propose(&mut engine, 4, main[4], main[3], justify);
    let higher = qc(&engine, 40, main[40], true);
    FileVoteLog::open(log)
        .unwrap()
        .record_lock(&higher)
        .unwrap();
    let certificate = n42_primitives::consensus::PrepareQC {
        view: 4,
        block_hash: main[4],
        qc: qc(&engine, 4, main[4], false),
    };
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
            certificate,
        )))
        .unwrap();
    let voted = std::iter::from_fn(|| rx.try_recv().ok()).any(|output| {
        matches!(
            output,
            EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(ref vote))
                if vote.view == 4
        )
    });
    assert!(voted, "the commit vote leaves");
    assert_eq!(lock_on_disk(dir.path()), Some((40, main[40])));
}

/// A quiet chain: no vote, no commit. The running loop goes on with the check of
/// a lower start source and finds the other chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_source_is_checked_to_its_end_on_a_quiet_chain() {
    use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, SeedSource};
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
    let store: Store = Arc::default();
    let mut top = identity().genesis_hash;
    for height in 1..=3000 {
        top = put(&store, top, height, 0);
    }
    let fork1 = put(&store, identity().genesis_hash, 1, 9);
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let c = Marker::Committed {
        hash: top,
        view: 3000,
    };
    let resolver = MarkerResolver::new(c, links_of(&store))
        .with_divergence_flag(flag.clone())
        .with_seed_sources(vec![(SeedSource::Marker, qc(&probe, 1, fork1, true))]);
    assert!(!flag.exists(), "1024 of 2999 headers");
    let log = dir.path().join("vote_log.bin");
    let (engine, output_rx) = engine_at(3001, log, Arc::new(resolver));
    let (orch, _lanes, _events) = participant(engine, output_rx);
    let run = tokio::spawn(orch.run());
    let found = async {
        while !flag.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let found = tokio::time::timeout(Duration::from_secs(20), found).await;
    run.abort();
    found.expect("checked to the end");
}

/// A member locked on a child of the imported anchor Q restarts with a sibling
/// of Q as its stored head: Q is C, and the sibling's child gets no vote. The
/// sibling is no commit; a certificate for it above Q's view is the alarm.
#[test]
fn a_canonical_sibling_of_the_anchor_gets_no_vote() {
    let dir = tempfile::tempdir().unwrap();
    let (store, main, fork44) = chain_with_a_fork();
    let child = put(&store, fork44, 45, 9);
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let links = || Carrying {
        links: links_of(&store),
        qcs: HashMap::from([(main[43], wire(qc(&probe, 42, main[42], true)))]),
    };
    let inputs = SeedInputs {
        cp1_anchor: Some(qc(&probe, 44, main[44], true).into()),
        head: Some(fork44),
        chain_has_blocks: true,
        ..Default::default()
    };
    let seed = seed_marker(&inputs, &links(), identity(), &vset());
    let resolver = Arc::new(
        resolver_at(seed.marker, links(), fork44, 44)
            .with_start(seed.commit.clone(), inputs.head)
            .with_seed_sources(seed.others),
    );
    let log = dir.path().join("vote_log.bin");
    let (mut engine, mut rx) = engine_at(60, log, resolver.clone());
    engine.recheck_committed_head().unwrap();
    assert_eq!(engine.committed_head_verdict(main[45]).label(), "allow");
    let refused = engine.committed_head_verdict(child).label();
    assert_eq!(refused, "conflicts_with_head");
    assert!(!resolver.diverged(), "a stored block is no commit");
    let justify = qc(&engine, 59, fork44, false);
    propose(&mut engine, 60, child, fork44, justify);
    assert!(round1_votes(&mut rx).is_empty());
    assert!(!engine.committed_head_holding(), "refused");
    assert!(resolver.diverged());
}

/// A leader waits on a header between its lock and genesis with no vote held:
/// the tick of the running loop asks for it, and the build may start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leader_without_a_held_vote_asks_for_the_header_below_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store: Store = Arc::default();
    let block1 = put(&store, identity().genesis_hash, 1, 0);
    let block2 = put(&store, block1, 2, 0);
    let header1 = store.lock().unwrap().remove(&block1).unwrap();
    let resolver = Arc::new(MarkerResolver::new(genesis(), links_of(&store)));
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let lock = qc(&probe, 2, block2, false);
    let log = dir.path().join("vote_log.bin");
    let (engine, output_rx) = engine_locked_at(3, lock, log, resolver);
    let refused = engine.may_propose(3).unwrap_err();
    assert!(format!("{refused:?}").contains("MissingLink"));
    assert!(!engine.committed_head_holding());
    let missing = Some((block1, 0));
    assert_eq!(engine.committed_head_missing_link(), missing);
    let (mut orch, (_commands, mut priority), _events) = participant(engine, output_rx);
    // Connected before the loop runs: only the tick can ask.
    orch.connected_peers.insert(PeerId::random());
    let run = tokio::spawn(orch.run());
    asks_for(&mut priority, block1).await;
    run.abort();

    store.lock().unwrap().insert(block1, header1);
    let resolver = Arc::new(MarkerResolver::new(genesis(), links_of(&store)));
    let lock = qc(&probe, 2, block2, false);
    let log = dir.path().join("after.bin");
    let (engine, _rx) = engine_locked_at(3, lock, log, resolver);
    assert_eq!(engine.may_propose(3), Ok(()));
}

/// Ruling 60: a header missing between the block and genesis holds the vote,
/// is asked for by hash, and releases the vote when it is here.
#[test]
fn a_header_missing_above_genesis_is_fetched_and_releases_the_vote() {
    let dir = tempfile::tempdir().unwrap();
    let store: Store = Arc::default();
    let block1 = put(&store, identity().genesis_hash, 1, 0);
    let block2 = put(&store, block1, 2, 0);
    let block3 = put(&store, block2, 3, 0);
    let header1 = store.lock().unwrap().remove(&block1).unwrap();
    let resolver = Arc::new(MarkerResolver::new(genesis(), links_of(&store)));
    let (engine, output_rx) = engine_at(3, dir.path().join("vote_log.bin"), resolver);
    let (mut orch, (_commands, mut priority), _events) = participant(engine, output_rx);
    orch.connected_peers.insert(PeerId::random());

    orch.fetch_committed_head_gap();
    assert!(priority.try_recv().is_err(), "nothing is held");
    let justify = qc(&orch.engine, 3, block2, false);
    propose(&mut orch.engine, 4, block3, block2, justify);
    assert!(round1_votes(&mut orch.output_rx).is_empty());
    assert!(orch.engine.committed_head_holding());
    orch.fetch_committed_head_gap();
    orch.fetch_committed_head_gap();
    assert_eq!(asked(&mut priority), vec![block1], "asked for once");
    assert!(!orch.unnamed.is_named(&block1), "no certificate was seen");

    store.lock().unwrap().insert(block1, header1);
    orch.engine.recheck_committed_head().unwrap();
    assert_eq!(round1_votes(&mut orch.output_rx), vec![(4, block3)]);
}

/// Delta review B: a verified commit that conflicts with C halts voting,
/// does not overwrite the marker, and writes the divergence flag; a restart
/// that finds the flag stays halted until the flag is removed.
#[test]
fn a_divergence_survives_a_restart() {
    use crate::committed_head_resolver::{
        DIVERGENCE_FLAG_FILE, FORK_EVIDENCE_FILE, load_divergence_flag,
    };
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let flag_path = dir.path().join(DIVERGENCE_FLAG_FILE);
    let store: Store = Arc::default();
    let mut main = vec![identity().genesis_hash];
    for height in 1..=50 {
        main.push(put(&store, main[height - 1], height as u64, 0));
    }
    let fork44 = put(&store, main[43], 44, 9);
    let resolver = Arc::new(
        MarkerResolver::new(Marker::Unavailable, links_of(&store))
            .with_divergence_flag(flag_path.clone()),
    );
    let (mut engine, _rx) = engine_at(60, vote_log.clone(), resolver.clone());
    let decide = |engine: &ConsensusEngine, view: u64, block: B256| Decide {
        view,
        block_hash: block,
        commit_qc: qc(engine, view, block, true),
        validator_changes_hash: B256::ZERO,
    };
    let message = decide(&engine, 60, main[45]);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(message)))
        .unwrap();
    assert_eq!(
        resolver.marker(),
        Marker::Committed {
            hash: main[45],
            view: 60
        }
    );
    assert!(!flag_path.exists());

    // A verified commit of a sibling of block 44: divergence.
    let message = decide(&engine, 61, fork44);
    let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(message)));
    assert_eq!(
        resolver.marker(),
        Marker::Diverged {
            head: main[45],
            commit: fork44
        }
    );
    let marker = crate::persistence::load_committed_head(&vote_log)
        .unwrap()
        .unwrap();
    assert_eq!(
        (marker.view, marker.block_hash),
        (60, main[45]),
        "the marker keeps C"
    );
    assert_eq!(resolver.verdict(main[46], None).label(), "diverged");
    assert_eq!(resolver.child_verdict(main[45]).label(), "diverged");

    // A later commit does not lift the halt.
    let message = decide(&engine, 62, main[47]);
    let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(message)));
    assert!(matches!(resolver.marker(), Marker::Diverged { .. }));

    // Restart: the flag records both sides and the start marker is Diverged.
    let (start, flag) = load_divergence_flag(&flag_path)
        .unwrap()
        .expect("flag present");
    let flag = flag.expect("flag parses");
    assert_eq!(
        (flag.head, flag.head_height, flag.head_view),
        (main[45], Some(45), 60)
    );
    assert_eq!(
        (flag.commit, flag.commit_height, flag.commit_view),
        (fork44, Some(44), 61)
    );
    assert!(!flag.commit_qc_bincode_hex.is_empty());
    let restarted = MarkerResolver::new(start, links_of(&store));
    assert_eq!(restarted.verdict(main[46], None).label(), "diverged");
    // A damaged flag still halts, and so does the evidence without it.
    let evidence = dir.path().join(FORK_EVIDENCE_FILE);
    std::fs::remove_file(&evidence).unwrap();
    std::fs::write(&flag_path, b"not json").unwrap();
    assert!(matches!(
        load_divergence_flag(&flag_path),
        Ok(Some((Marker::Diverged { .. }, None)))
    ));
    std::fs::remove_file(&flag_path).unwrap();
    assert!(load_divergence_flag(&flag_path).unwrap().is_none());
}

/// Whether the member sends a view report and a view certificate when asked.
fn answers(orch: &mut ConsensusService, rx: &mut mpsc::Receiver<NetworkCommand>) -> (bool, bool) {
    orch.handle_view_report_request(PeerId::random(), 1, B256::repeat_byte(0x5a));
    let report = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|command| match command {
            NetworkCommand::RespondViewReport { body, .. } => Some(body.is_some()),
            _ => None,
        })
        .expect("answered or declined");
    let cert = orch.build_view_cert_response(0);
    let cert = matches!(cert, n42_network::view_cert::ViewCertResponse::Cert(_));
    (report, cert)
}

/// Two conflicting commits are proven: the member votes no more and helps no
/// other member back in, before and after a restart (devlog-294).
#[test]
fn a_diverged_member_answers_no_view_request() {
    use crate::committed_head_resolver::{
        DIVERGENCE_FLAG_FILE, FORK_EVIDENCE_FILE, load_divergence_flag,
    };
    let dir = tempfile::tempdir().unwrap();
    let flag_path = dir.path().join(DIVERGENCE_FLAG_FILE);
    let store: Store = Arc::default();
    let mut main = vec![identity().genesis_hash];
    for height in 1..=50 {
        main.push(put(&store, main[height - 1], height as u64, 0));
    }
    let fork44 = put(&store, main[43], 44, 9);
    let service = |marker: Marker, name: &str| {
        let resolver = Arc::new(
            MarkerResolver::new(marker, links_of(&store)).with_divergence_flag(flag_path.clone()),
        );
        let (engine, output_rx) = engine_at(60, dir.path().join(name), resolver);
        let (cmd_tx, commands) = mpsc::channel(64);
        let (priority_tx, _) = mpsc::channel(64);
        let (_, net_rx) = mpsc::channel(64);
        let network = Arc::new(NetworkHandle::new(cmd_tx, priority_tx));
        let orch = ConsensusService::new(engine, network, net_rx, output_rx)
            .with_h2_v4_participant(identity())
            .with_view_report()
            .with_view_cert();
        (orch, commands)
    };
    let commit = |orch: &mut ConsensusService, view: u64, block: B256| {
        let commit_qc = qc(&orch.engine, view, block, true);
        let decide = Decide {
            view,
            block_hash: block,
            commit_qc,
            validator_changes_hash: B256::ZERO,
        };
        let _ = orch
            .engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(decide)));
    };
    let (mut orch, mut commands) = service(Marker::Unavailable, "a.bin");
    commit(&mut orch, 60, main[45]);
    assert_eq!(answers(&mut orch, &mut commands), (true, true));
    commit(&mut orch, 61, fork44);
    assert!(orch.engine.committed_head_diverged());
    assert_eq!(answers(&mut orch, &mut commands), (false, false));

    // Two starts with a certificate to offer: with the flag, and without its files.
    for removed in [false, true] {
        if removed {
            std::fs::remove_file(&flag_path).unwrap();
            std::fs::remove_file(dir.path().join(FORK_EVIDENCE_FILE)).unwrap();
        }
        let start = load_divergence_flag(&flag_path)
            .unwrap()
            .map(|(marker, _)| marker);
        assert_eq!(start.is_none(), removed);
        let start = start.unwrap_or(Marker::Committed {
            hash: main[45],
            view: 60,
        });
        let (mut orch, mut commands) = service(start, if removed { "c.bin" } else { "b.bin" });
        commit(&mut orch, 62, main[46]);
        assert_eq!(answers(&mut orch, &mut commands), (removed, removed));
    }
}

/// Design point 3: a verified commit that does not extend C halts voting.
#[test]
fn a_commit_that_conflicts_with_the_head_halts_voting() {
    let store: Store = Arc::default();
    let mut main = vec![identity().genesis_hash];
    for height in 1..=20 {
        main.push(put(&store, main[height - 1], height as u64, 0));
    }
    let fork12 = put(&store, main[11], 12, 5);
    let qc_for = |view: u64, block: B256| QuorumCertificate {
        view,
        block_hash: block,
        ..QuorumCertificate::genesis()
    };
    let links = {
        let store = Arc::clone(&store);
        HashBoundLinks::new(move |hash: &B256| store.lock().unwrap().get(hash).cloned())
    };
    let resolver = MarkerResolver::new(
        Marker::Committed {
            hash: main[10],
            view: 10,
        },
        links,
    );
    resolver.advance(main[15], 15);
    assert_eq!(
        resolver.marker(),
        Marker::Committed {
            hash: main[15],
            view: 15
        }
    );
    assert_eq!(
        resolver.admit_commit(&qc_for(16, fork12)),
        n42_consensus::committed_head::CommitAdmission::Conflict
    );
    assert_eq!(
        resolver.marker(),
        Marker::Diverged {
            head: main[15],
            commit: fork12
        }
    );
    assert_eq!(resolver.verdict(main[16], None).label(), "diverged");
    assert_eq!(resolver.child_verdict(main[15]).label(), "diverged");
    assert_eq!(
        resolver.admit_commit(&qc_for(17, main[17])),
        n42_consensus::committed_head::CommitAdmission::Conflict
    );
    resolver.advance(main[17], 17);
    assert!(
        matches!(resolver.marker(), Marker::Diverged { .. }),
        "a halt is not lifted by a later commit"
    );
}

/// 12-17 ruling, the rehearsal-B shape: a member upgraded from the pin (no
/// marker; a Round-1 lock; the snapshot's last CommitQC) seeds C from the
/// snapshot and restarts. The first commit QC arrives before its block: it
/// is held pending, the marker is not written and C does not move. The
/// next proposal's vote waits. When the block's header lands, the re-check
/// decides the commit (marker written) and the held vote goes. Votes are
/// above the journal; nothing waits once the block is here.
#[test]
fn after_an_upgrade_restart_a_commit_before_its_block_is_pending_then_written() {
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let store: Store = Arc::default();
    let mut main = vec![identity().genesis_hash];
    for height in 1..=50 {
        main.push(put(&store, main[height - 1], height as u64, 0));
    }
    let raw46 = store.lock().unwrap().remove(&main[46]).unwrap();

    // The seed: no marker, the snapshot's CommitQC at block 45 (view 60),
    // the pin's Round-1 lock (skipped).
    let (signer, _) = engine_at(
        60,
        dir.path().join("signer.bin"),
        Arc::new(n42_consensus::committed_head::AllowAll),
    );
    let inputs = SeedInputs {
        snapshot_commit: Some(qc(&signer, 60, main[45], true)),
        lock: Some(qc(&signer, 60, main[45], false)),
        head: Some(main[45]),
        chain_has_blocks: true,
        ..Default::default()
    };
    let seed = seed_marker(&inputs, &links_of(&store), identity(), &vset());
    assert_eq!(
        seed.marker,
        Marker::Committed {
            hash: main[45],
            view: 60
        }
    );
    assert_eq!(seed.skipped.len(), 1, "the Round-1 lock");
    let resolver =
        Arc::new(MarkerResolver::new(seed.marker, links_of(&store)).with_seed_sources(seed.others));
    let (mut engine, mut rx) = engine_at(61, vote_log.clone(), resolver.clone());

    // The first commit after the restart: block 46, not here yet.
    let commit = qc(&engine, 61, main[46], true);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
            view: 61,
            block_hash: main[46],
            commit_qc: commit,
            validator_changes_hash: B256::ZERO,
        })))
        .unwrap();
    assert_eq!(resolver.pending(), vec![(61, main[46])]);
    assert_eq!(
        resolver.marker(),
        Marker::Committed {
            hash: main[45],
            view: 60
        },
        "C does not move on an undecided commit"
    );
    assert!(
        crate::persistence::load_committed_head(&vote_log)
            .unwrap()
            .is_none(),
        "no marker written"
    );
    // Undecided: it is the lock on disk, and a restart compares it with the
    // snapshot's.
    assert_eq!(lock_on_disk(dir.path()), Some((61, main[46])));

    // View 62 proposes block 47 on block 46, the lock's and the commit's: the
    // vote waits for block 46's header, and the commit is still undecided.
    let justify = qc(&engine, 61, main[46], false);
    let message = proposal(&engine, 62, main[47], justify);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
        .unwrap();
    import(&mut engine, main[47], main[46]);
    assert_eq!(round1_votes(&mut rx), vec![]);
    assert!(engine.committed_head_holding());
    engine.recheck_committed_head().unwrap();
    assert_eq!(resolver.pending(), vec![(61, main[46])], "still undecided");

    // Block 46's header lands (range sync or the leader's block): the
    // re-check decides the commit, writes the marker and lets the vote go.
    store.lock().unwrap().insert(main[46], raw46);
    engine.recheck_committed_head().unwrap();
    assert_eq!(round1_votes(&mut rx), vec![(62, main[47])]);
    assert!(resolver.pending().is_empty());
    assert_eq!(
        resolver.marker(),
        Marker::Committed {
            hash: main[46],
            view: 61
        }
    );
    let written = crate::persistence::load_committed_head(&vote_log)
        .unwrap()
        .unwrap();
    assert_eq!((written.view, written.block_hash), (61, main[46]));
    let lock = crate::persistence::load_durable_lock(&vote_log)
        .unwrap()
        .unwrap();
    assert_eq!((lock.view, lock.block_hash), (61, main[46]));
    assert_eq!(engine.durable_locked_qc(), &lock, "the lock follows");
}

/// Blocks 1..=50 and a sibling of block 44, the same in every process.
fn chain_with_a_fork() -> (Store, Vec<B256>, B256) {
    let store: Store = Arc::default();
    let mut main = vec![identity().genesis_hash];
    for height in 1..=50 {
        main.push(put(&store, main[height - 1], height as u64, 0));
    }
    let fork44 = put(&store, main[43], 44, 9);
    (store, main, fork44)
}

fn commit(engine: &mut ConsensusEngine, view: u64, block: B256) {
    let decide = Decide {
        view,
        block_hash: block,
        commit_qc: qc(engine, view, block, true),
        validator_changes_hash: B256::ZERO,
    };
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(decide)))
        .unwrap();
}

/// Commits block 45 (view 60, marker and lock on disk), then a sibling of
/// block 44 (view 61).
fn commit_then_conflict(
    dir: &std::path::Path,
) -> (
    ConsensusEngine,
    mpsc::Receiver<EngineOutput>,
    Arc<dyn CommittedHeadResolver>,
) {
    let (store, main, fork44) = chain_with_a_fork();
    let resolver: Arc<dyn CommittedHeadResolver> = Arc::new(
        MarkerResolver::new(Marker::Unavailable, links_of(&store))
            .with_divergence_flag(dir.join(crate::committed_head_resolver::DIVERGENCE_FLAG_FILE)),
    );
    let (mut engine, rx) = engine_at(60, dir.join("vote_log.bin"), resolver.clone());
    commit(&mut engine, 60, main[45]);
    commit(&mut engine, 61, fork44);
    (engine, rx, resolver)
}

fn lock_on_disk(dir: &std::path::Path) -> Option<(u64, B256)> {
    crate::persistence::load_durable_lock(&dir.join("vote_log.bin"))
        .unwrap()
        .map(|lock| (lock.view, lock.block_hash))
}

const KILL_DIR: &str = "N42_TEST_DIVERGENCE_KILL_DIR";

/// The process is killed between the divergence flag and the durable lock: a
/// child process aborts at the point after the flag. The disk then holds the
/// flag and still the old lock, and a restart signs nothing. Without the
/// abort the same is on disk: the conflicting CommitQC is no lock. Killed between the
/// evidence and the flag, the evidence alone does it.
#[test]
fn a_kill_between_the_divergence_flag_and_the_lock_leaves_the_flag_only() {
    use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, load_divergence_flag};
    if let Some(dir) = std::env::var_os(KILL_DIR) {
        commit_then_conflict(std::path::Path::new(&dir));
        return;
    }
    let (store, main, fork44) = chain_with_a_fork();
    let module = module_path!();
    let name = format!(
        "{}::a_kill_between_the_divergence_flag_and_the_lock_leaves_the_flag_only",
        module.split_once("::").unwrap().1
    );
    for point in ["fork_evidence_persisted", "divergence_flag_persisted", ""] {
        let kill = !point.is_empty();
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([name.as_str(), "--exact"])
            .env(KILL_DIR, dir.path());
        if kill {
            child.env("N42_QUALIFICATION_ABORT_AT", point);
        } else {
            child.env_remove("N42_QUALIFICATION_ABORT_AT");
        }
        let output = child.output().unwrap();
        assert_eq!(output.status.success(), !kill, "{output:?}");
        assert_eq!(lock_on_disk(dir.path()), Some((60, main[45])), "{point}");
        let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
        assert_eq!(flag.exists(), point != "fork_evidence_persisted");
        let (start, flag) = load_divergence_flag(&flag)
            .unwrap()
            .expect("the evidence is on disk before the lock");
        assert_eq!(flag.unwrap().commit, fork44);
        let restarted = MarkerResolver::new(start, links_of(&store));
        assert_eq!(restarted.verdict(main[46], None).label(), "diverged");
        assert_eq!(restarted.child_verdict(fork44).label(), "diverged");
    }
}

/// The flag cannot be written: the conflicting CommitQC does not become the
/// lock, in memory or on disk (so no snapshot names it as one). Once the flag is
/// written, a later commit does not move it either.
#[test]
fn a_conflicting_commit_is_no_durable_lock_while_the_flag_is_not_written() {
    use crate::committed_head_resolver::DIVERGENCE_FLAG_FILE;
    let dir = tempfile::tempdir().unwrap();
    let (_, main, _) = chain_with_a_fork();
    let blocker = dir.path().join(format!("{DIVERGENCE_FLAG_FILE}.tmp"));
    std::fs::create_dir(&blocker).unwrap();
    let (mut engine, _rx, resolver) = commit_then_conflict(dir.path());
    assert!(!dir.path().join(DIVERGENCE_FLAG_FILE).exists());
    assert_eq!(lock_on_disk(dir.path()), Some((60, main[45])));
    assert_eq!(engine.durable_locked_qc().view, 60);
    assert_eq!(engine.locked_qc().view, 60);
    assert_eq!(resolver.verdict(main[46], None).label(), "diverged");

    std::fs::remove_dir(&blocker).unwrap();
    commit(&mut engine, 62, main[47]);
    assert!(dir.path().join(DIVERGENCE_FLAG_FILE).exists());
    assert_eq!(lock_on_disk(dir.path()), Some((60, main[45])));
    assert_eq!(engine.locked_qc().view, 60);
}

/// A conflicting commit whose block is not here yet is the lock on disk, with a marker
/// file or with C from the snapshot: a restart votes for nothing on C's chain, and records
/// the divergence when the block shows the other chain.
#[test]
fn an_undecided_conflicting_commit_is_found_by_a_restart() {
    use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, SeedSource};
    for marker_on_disk in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (store, main, fork44) = chain_with_a_fork();
        let raw = store.lock().unwrap().remove(&fork44).unwrap();
        let start = if marker_on_disk {
            Marker::Unavailable
        } else {
            Marker::Committed {
                hash: main[45],
                view: 60,
            }
        };
        let resolver = Arc::new(
            MarkerResolver::new(start, links_of(&store))
                .with_divergence_flag(dir.path().join(DIVERGENCE_FLAG_FILE)),
        );
        let vote_log = dir.path().join("vote_log.bin");
        let (mut engine, _rx) = engine_at(60, vote_log.clone(), resolver.clone());
        if marker_on_disk {
            commit(&mut engine, 60, main[45]);
        }
        commit(&mut engine, 61, fork44);
        assert_eq!(resolver.pending(), vec![(61, fork44)]);
        let expected = Some((61, fork44));
        assert_eq!(lock_on_disk(dir.path()), expected);

        // Killed here: what a restart finds.
        let snapshot_commit = qc(&engine, 60, main[45], true);
        let inputs = SeedInputs {
            marker: crate::persistence::load_committed_head(&vote_log)
                .unwrap()
                .map(Ok),
            snapshot_commit: Some(snapshot_commit),
            lock: crate::persistence::load_durable_lock(&vote_log).unwrap(),
            chain_has_blocks: true,
            ..Default::default()
        };
        let seed = seed_marker(&inputs, &links_of(&store), identity(), &vset());
        assert_eq!(
            (seed.source, seed.marker),
            (
                Some(if marker_on_disk {
                    SeedSource::Marker
                } else {
                    SeedSource::SnapshotCommit
                }),
                Marker::Committed {
                    hash: main[45],
                    view: 60
                }
            )
        );
        let restarted =
            MarkerResolver::new(seed.marker, links_of(&store)).with_seed_sources(seed.others);
        assert_eq!(restarted.verdict(main[46], None).label(), "pending_commit");

        // The block arrives in the running node: flag, and no new lock.
        store.lock().unwrap().insert(fork44, raw);
        engine.recheck_committed_head().unwrap();
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
        assert!(dir.path().join(DIVERGENCE_FLAG_FILE).exists());
        assert_eq!(lock_on_disk(dir.path()), expected);
        // And in the restarted one.
        assert!(restarted.redecide_pending().is_empty());
        assert!(matches!(restarted.marker(), Marker::Diverged { .. }));
    }
}

/// The abstention does not end by a commit that conflicts with C, or whose relation to C is
/// undecided. That one is the lock on disk all the same.
#[test]
fn an_abstention_does_not_end_by_a_conflicting_or_undecided_commit() {
    let (store, main, fork44) = chain_with_a_fork();
    let unknown = B256::repeat_byte(0x77);
    for (block, ends) in [(main[46], true), (fork44, false), (unknown, false)] {
        let dir = tempfile::tempdir().unwrap();
        let resolver = Arc::new(MarkerResolver::new(
            Marker::Committed {
                hash: main[45],
                view: 60,
            },
            links_of(&store),
        ));
        let (mut engine, _rx) = engine_at(60, dir.path().join("vote_log.bin"), resolver);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.allow_floor_from_reports();
        assert_eq!(engine.adopt_view_report_floor(72).unwrap(), Some(72));
        engine
            .process_event(ConsensusEvent::BlockImported(block))
            .unwrap();
        commit(&mut engine, 73, block);
        assert_eq!(engine.is_abstaining(), !ends, "{block}");
        let expected = (block != fork44).then_some((73, block));
        assert_eq!(lock_on_disk(dir.path()), expected);
    }
}
