//! devlog-283, second review finding 1, through the real engine and the real
//! resolver (no scripted verdicts): a validator rebuilt from an empty
//! datadir (no journal, no lock, no marker) whose chain was filled by sync
//! must not vote on a sibling of a committed block before it holds a
//! verified C; after a verified CommitQC it votes only on the committed
//! chain.

use super::*;
use crate::committed_head_resolver::{HashBoundLinks, MarkerResolver, SeedInputs, seed_marker};
use crate::persistence::FileVoteLog;
use alloy_consensus::Header;
use n42_consensus::ConsensusEvent;
use n42_consensus::committed_head::{CommittedHeadResolver, Marker};
use n42_consensus::protocol::quorum::VoteCollector;
use n42_primitives::consensus::{Decide, Proposal};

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
    let mut main = vec![B256::repeat_byte(0x01)];
    for height in 1..=50 {
        main.push(put(&store, main[height - 1], height as u64, 0));
    }
    let sibling40 = put(&store, main[39], 40, 7);
    let sibling44 = put(&store, main[43], 44, 9);
    let links = {
        let store = Arc::clone(&store);
        HashBoundLinks::new(move |hash: &B256| store.lock().unwrap().get(hash).cloned())
    };

    // Empty datadir: no marker, no snapshot, no lock, no anchor, and the
    // start saw an empty chain (sync ran afterwards).
    let seed = seed_marker(&SeedInputs::default(), &links, identity(), &vset());
    assert_eq!(seed.marker, Marker::Genesis);
    let resolver =
        Arc::new(MarkerResolver::new(seed.marker, links).with_reseed(identity(), vset()));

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
    // The import of a block above height 1, with no verified QC on its
    // walk, closed the Genesis marker: votes wait for a verified commit.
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
    let (output_tx, rx) = mpsc::channel(256);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(ME),
        test_key(ME),
        EpochManager::new(vset()),
        60_000,
        120_000,
        output_tx,
        view,
        QuorumCertificate::genesis(),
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
/// store: its head is above 0, so Genesis closes and the vote waits.
/// Negative control: the same run without the store check is the old
/// Genesis rule (height 1 allowed) and votes for the sibling.
#[test]
fn a_height_one_sibling_gets_no_vote_while_the_store_has_blocks() {
    fn run(store_check: bool) -> Vec<(u64, B256)> {
        let dir = tempfile::tempdir().unwrap();
        let store: Store = Arc::default();
        let mut main = vec![B256::repeat_byte(0x01)];
        for height in 1..=50 {
            main.push(put(&store, main[height - 1], height as u64, 0));
        }
        let sibling1 = put(&store, main[0], 1, 7);
        let mut resolver =
            MarkerResolver::new(Marker::Genesis, links_of(&store)).with_reseed(identity(), vset());
        if store_check {
            let head = main[50];
            resolver = resolver.with_store_head(Box::new(move || Some((50, head))));
        }
        let resolver = Arc::new(resolver);
        let (mut engine, mut rx) = engine_at(60, dir.path().join("vote_log.bin"), resolver.clone());
        let justify = qc(&engine, 59, main[0], false);
        let message = proposal(&engine, 60, sibling1, justify);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
            .unwrap();
        // The import of the height-1 sibling itself does not close Genesis.
        import(&mut engine, sibling1, main[0]);
        engine.recheck_committed_head().unwrap();
        if store_check {
            assert_eq!(resolver.marker(), Marker::Unavailable);
            assert!(engine.committed_head_holding(), "the vote waits");
        }
        round1_votes(&mut rx)
    }
    assert!(run(true).is_empty(), "no vote while the store has blocks");
    assert_eq!(
        run(false).len(),
        1,
        "negative control: the old Genesis rule votes for the sibling"
    );
}

/// Delta review B: a verified commit that conflicts with C halts voting,
/// does not overwrite the marker, and writes the divergence flag; a restart
/// that finds the flag stays halted until the flag is removed.
#[test]
fn a_divergence_survives_a_restart() {
    use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, load_divergence_flag};
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let flag_path = dir.path().join(DIVERGENCE_FLAG_FILE);
    let store: Store = Arc::default();
    let mut main = vec![B256::repeat_byte(0x01)];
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
    let (start, flag) = load_divergence_flag(&flag_path).expect("flag present");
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
    // A damaged flag still halts; only removing it lifts the halt.
    std::fs::write(&flag_path, b"not json").unwrap();
    assert!(matches!(
        load_divergence_flag(&flag_path),
        Some((Marker::Diverged { .. }, None))
    ));
    std::fs::remove_file(&flag_path).unwrap();
    assert!(load_divergence_flag(&flag_path).is_none());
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
    use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, load_divergence_flag};
    let dir = tempfile::tempdir().unwrap();
    let flag_path = dir.path().join(DIVERGENCE_FLAG_FILE);
    let store: Store = Arc::default();
    let mut main = vec![B256::repeat_byte(0x01)];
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

    // Two starts with a certificate to offer: with the flag, and once an
    // operator has removed it.
    for removed in [false, true] {
        if removed {
            std::fs::remove_file(&flag_path).unwrap();
        }
        let start = load_divergence_flag(&flag_path).map(|(marker, _)| marker);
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
    let mut main = vec![B256::repeat_byte(0x01)];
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
    let mut main = vec![B256::repeat_byte(0x01)];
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
    // Undecided and no marker file: a restart would take a CommitQC lock as
    // its committed head, so the lock waits too.
    assert!(
        crate::persistence::load_durable_lock(&vote_log)
            .unwrap()
            .is_none(),
        "no lock written"
    );
    assert_eq!(engine.durable_locked_qc().view, 0);

    // View 62 proposes block 47 on block 46: the vote waits.
    let justify = qc(&engine, 61, main[46], false);
    let message = proposal(&engine, 62, main[47], justify);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
        .unwrap();
    import(&mut engine, main[47], main[46]);
    assert!(round1_votes(&mut rx).is_empty());
    assert!(engine.committed_head_holding());
    engine.recheck_committed_head().unwrap();
    assert!(round1_votes(&mut rx).is_empty(), "still undecided");

    // Block 46's header lands (range sync or the leader's block): the
    // re-check decides the commit, writes the marker, and the vote goes.
    store.lock().unwrap().insert(main[46], raw46);
    engine.recheck_committed_head().unwrap();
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
    assert_eq!(round1_votes(&mut rx), vec![(62, main[47])]);
}

/// Blocks 1..=50 and a sibling of block 44, the same in every process.
fn chain_with_a_fork() -> (Store, Vec<B256>, B256) {
    let store: Store = Arc::default();
    let mut main = vec![B256::repeat_byte(0x01)];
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
/// abort the conflicting CommitQC becomes the lock after the flag.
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
    for kill in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([name.as_str(), "--exact"])
            .env(KILL_DIR, dir.path());
        if kill {
            child.env("N42_QUALIFICATION_ABORT_AT", "divergence_flag_persisted");
        } else {
            child.env_remove("N42_QUALIFICATION_ABORT_AT");
        }
        let output = child.output().unwrap();
        assert_eq!(output.status.success(), !kill, "{output:?}");
        let expected = if kill { (60, main[45]) } else { (61, fork44) };
        assert_eq!(lock_on_disk(dir.path()), Some(expected), "kill {kill}");
        let (start, flag) = load_divergence_flag(&dir.path().join(DIVERGENCE_FLAG_FILE))
            .expect("the flag is on disk before the lock");
        assert_eq!(flag.unwrap().commit, fork44);
        let restarted = MarkerResolver::new(start, links_of(&store));
        assert_eq!(restarted.verdict(main[46], None).label(), "diverged");
        assert_eq!(restarted.child_verdict(fork44).label(), "diverged");
    }
}

/// The flag cannot be written: the conflicting CommitQC does not become the
/// durable lock (so no snapshot names it as one). Once the flag is written,
/// the next commit moves the lock.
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
    assert_eq!(engine.locked_qc().view, 61, "in memory only");
    assert_eq!(resolver.verdict(main[46], None).label(), "diverged");

    std::fs::remove_dir(&blocker).unwrap();
    commit(&mut engine, 62, main[47]);
    assert!(dir.path().join(DIVERGENCE_FLAG_FILE).exists());
    assert_eq!(lock_on_disk(dir.path()), Some((62, main[47])));
}

/// A conflicting commit whose block is not here yet. With the marker on disk
/// the lock may move: a restart takes C from the marker and holds its votes
/// until the lock is decided. Without a marker the lock does not move, also
/// not when the conflict is found.
#[test]
fn an_undecided_conflicting_commit_never_becomes_the_restart_head() {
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
        let expected = marker_on_disk.then_some((61, fork44));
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
            seed.marker,
            Marker::Committed {
                hash: main[45],
                view: 60
            },
            "marker on disk: {marker_on_disk}"
        );
        assert_eq!(
            seed.others
                .iter()
                .any(|(source, _)| *source == SeedSource::CommitDomainLock),
            marker_on_disk
        );
        let restarted =
            MarkerResolver::new(seed.marker, links_of(&store)).with_seed_sources(seed.others);
        if marker_on_disk {
            assert_eq!(restarted.verdict(main[46], None).label(), "pending_commit");
        }

        // The block arrives in the running node: flag, and no new lock.
        store.lock().unwrap().insert(fork44, raw);
        engine.recheck_committed_head().unwrap();
        assert!(matches!(resolver.marker(), Marker::Diverged { .. }));
        assert!(dir.path().join(DIVERGENCE_FLAG_FILE).exists());
        assert_eq!(lock_on_disk(dir.path()), expected);
    }
}

/// The view-report floor makes no lock durable that conflicts with C, or
/// that a restart without a marker file would take as C.
#[test]
fn a_report_floor_does_not_persist_a_conflicting_or_undecided_commit_lock() {
    let (store, main, fork44) = chain_with_a_fork();
    let unknown = B256::repeat_byte(0x77);
    for (block, commit_domain, taken) in [
        (main[46], true, true),
        (main[45], true, true),
        (fork44, true, false),
        (fork44, false, false),
        (unknown, true, false),
        (unknown, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let resolver = Arc::new(MarkerResolver::new(
            Marker::Committed {
                hash: main[45],
                view: 60,
            },
            links_of(&store),
        ));
        let (mut engine, _rx) = engine_at(60, dir.path().join("vote_log.bin"), resolver);
        engine.abstain_without_vote_floor();
        let report = qc(&engine, 70, block, commit_domain);
        engine.adopt_view_report_qc(&report).unwrap();
        assert_eq!(engine.locked_qc().view, 70);
        let floor = engine.adopt_view_report_floor(72);
        assert_eq!(floor.is_ok(), taken, "{block} {commit_domain}");
        assert_eq!(engine.is_abstaining(), !taken);
        assert_eq!(lock_on_disk(dir.path()), taken.then_some((70, block)));
    }
}

/// With a commit still undecided and no marker file, not even a Round-1 lock
/// above it becomes durable: the snapshot that lock lets through would name
/// the undecided commit, and a restart would take it as C.
#[test]
fn a_report_floor_waits_for_an_undecided_commit_without_a_marker_file() {
    let (store, main, fork44) = chain_with_a_fork();
    store.lock().unwrap().remove(&fork44).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let resolver = Arc::new(MarkerResolver::new(
        Marker::Committed {
            hash: main[45],
            view: 60,
        },
        links_of(&store),
    ));
    let (mut engine, _rx) = engine_at(60, dir.path().join("vote_log.bin"), resolver.clone());
    engine.abstain_without_vote_floor();
    commit(&mut engine, 61, fork44);
    assert_eq!(resolver.pending(), vec![(61, fork44)]);
    let report = qc(&engine, 70, B256::repeat_byte(0x77), false);
    engine.adopt_view_report_qc(&report).unwrap();
    assert!(engine.adopt_view_report_floor(72).is_err());
    assert!(engine.is_abstaining());
    assert_eq!(lock_on_disk(dir.path()), None);
}
