//! A verified CommitQC commits, whatever road brings it: its block and the
//! ancestors go to the execution layer, once and in the order of the chain, and
//! the present view goes on as it was.
//!
//! The committed head is block 43 (view 50), the lock block 45 (view 60), the
//! present view 63 with three timeouts counted.

use super::evidence::{Member, marker_on_disk};
use super::restored_lock::{ErrorLines, start, start_having, start_with};
use super::sources::tc;
use super::*;
use crate::committed_head_resolver::SeedSource;
use n42_primitives::consensus::{NewView, TimeoutMessage};

const VIEW: u64 = 63;
const COUNT: u32 = 3;

fn member_with<L: ChainView + EmbeddedQcs + Send + Sync + 'static>(
    dir: &std::path::Path,
    resolver: Arc<MarkerResolver<L>>,
    outputs: usize,
) -> (
    ConsensusEngine,
    mpsc::Sender<EngineOutput>,
    mpsc::Receiver<EngineOutput>,
) {
    let log = FileVoteLog::open(dir.join("vote_log.bin")).unwrap();
    member_on(dir, resolver, outputs, log)
}

fn member_on<L: ChainView + EmbeddedQcs + Send + Sync + 'static>(
    dir: &std::path::Path,
    resolver: Arc<MarkerResolver<L>>,
    outputs: usize,
    log: impl n42_consensus::VoteLogWriter + 'static,
) -> (
    ConsensusEngine,
    mpsc::Sender<EngineOutput>,
    mpsc::Receiver<EngineOutput>,
) {
    let (_, main, _) = chain_with_a_fork();
    let (probe, _) = engine_at(1, dir.join("p.bin"), Arc::new(Unasked));
    let (output_tx, rx) = mpsc::channel(outputs);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(ME),
        test_key(ME),
        EpochManager::new(vset()),
        60_000,
        120_000,
        output_tx.clone(),
        VIEW,
        qc(&probe, 60, main[45], false),
        QuorumCertificate::genesis(),
        COUNT,
        0,
        0,
        Arc::new(log),
    );
    engine.enable_h2_v4_signing(identity());
    engine.set_committed_head_resolver(resolver);
    (engine, output_tx, rx)
}

fn head(main: &[B256]) -> Marker {
    Marker::Committed {
        hash: main[43],
        view: 50,
    }
}

fn member(
    dir: &std::path::Path,
    store: &Store,
    main: &[B256],
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    let resolver = Arc::new(MarkerResolver::new(head(main), links_of(store)));
    let (engine, _tx, rx) = member_with(dir, resolver, 256);
    (engine, rx)
}

/// The committed blocks told to the node, and whether anything was signed that a
/// commit must not cause.
fn told(rx: &mut mpsc::Receiver<EngineOutput>) -> (Vec<(u64, B256)>, bool) {
    let (mut commits, mut signed) = (Vec::new(), false);
    while let Ok(output) = rx.try_recv() {
        match output {
            EngineOutput::BlockCommitted {
                view, block_hash, ..
            }
            | EngineOutput::CommittedLate {
                view, block_hash, ..
            } => commits.push((view, block_hash)),
            EngineOutput::SendToValidator(_, message) | EngineOutput::BroadcastMessage(message) => {
                signed |= matches!(
                    message,
                    ConsensusMessage::Vote(_)
                        | ConsensusMessage::CommitVote(_)
                        | ConsensusMessage::Proposal(_)
                );
            }
            _ => {}
        }
    }
    (commits, signed)
}

fn timeout(engine: &ConsensusEngine, view: u64, high_qc: QuorumCertificate) -> ConsensusMessage {
    let profile = engine.signing_profile();
    ConsensusMessage::Timeout(TimeoutMessage {
        view,
        sender: 1,
        signature: profile.sign(&test_key(1), &profile.timeout_message(view)),
        high_qc,
    })
}

fn new_view(engine: &ConsensusEngine, view: u64, high_qc: QuorumCertificate) -> ConsensusMessage {
    let profile = engine.signing_profile();
    let leader = (view % u64::from(N)) as u32;
    ConsensusMessage::NewView(NewView {
        view,
        timeout_cert: tc(engine, view - 1, high_qc),
        leader,
        signature: profile.sign(&test_key(leader as u8), &profile.new_view_message(view)),
    })
}

/// Each road with the view this member is in afterwards.
const ROADS: [(&str, u64); 12] = [
    ("proposal", VIEW),
    ("late proposal", VIEW),
    ("timeout", VIEW),
    ("next timeout", VIEW),
    ("late timeout", VIEW),
    ("late decide", VIEW),
    ("late new view", VIEW),
    ("new view", VIEW + 1),
    ("late view cert", VIEW),
    ("view cert", VIEW + 1),
    ("view report", VIEW),
    ("commit reply", VIEW),
];

fn bring(engine: &mut ConsensusEngine, road: &str, main: &[B256], found: &QuorumCertificate) {
    let found = found.clone();
    let message = match road {
        "proposal" | "late proposal" => {
            let view = if road == "proposal" { VIEW } else { VIEW - 1 };
            ConsensusMessage::Proposal(proposal(engine, view, main[46], found))
        }
        "timeout" => timeout(engine, VIEW, found),
        "next timeout" => timeout(engine, VIEW + 1, found),
        "late timeout" => timeout(engine, VIEW - 1, found),
        "late decide" => ConsensusMessage::Decide(Decide {
            view: found.view,
            block_hash: found.block_hash,
            commit_qc: found,
            validator_changes_hash: B256::ZERO,
        }),
        "late new view" => new_view(engine, VIEW, found),
        "new view" => new_view(engine, VIEW + 1, found),
        "late view cert" => {
            return engine
                .process_view_cert_tc(tc(engine, VIEW - 1, found))
                .unwrap();
        }
        "view cert" => {
            return engine
                .process_view_cert_tc(tc(engine, VIEW, found))
                .unwrap();
        }
        "view report" => return engine.adopt_view_report_qc(&found).unwrap(),
        "commit reply" => return engine.offer_commit(&found),
        _ => unreachable!("{road}"),
    };
    // A proposal on a justify below the lock is refused as before.
    let result = engine.process_event(ConsensusEvent::Message(message));
    assert_eq!(result.is_err(), road == "proposal", "{road}: {result:?}");
}

/// A commit below the lock on the same chain, by each road.
#[test]
fn a_commit_below_the_lock_commits_by_each_road() {
    for (road, view) in ROADS {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, mut rx) = member(dir.path(), &store, &main);
        let phase = engine.current_phase();
        let found = qc(&engine, 55, main[44], true);
        bring(&mut engine, road, &main, &found);
        assert_eq!(told(&mut rx), (vec![(55, main[44])], false), "{road}");
        assert_eq!(engine.last_committed_qc(), &found, "{road}");
        assert_eq!(engine.locked_qc().view, 60, "{road}: the lock stays");
        assert_eq!(
            (engine.current_view(), engine.current_phase()),
            (view, phase),
            "{road}"
        );
        assert_eq!(engine.consecutive_timeouts(), COUNT, "{road}");
        let signed = (engine.last_voted_view(), engine.last_commit_voted_view());
        assert_eq!(signed, (0, 0), "{road}");
        bring(&mut engine, "commit reply", &main, &found);
        engine.recheck_committed_head().unwrap();
        assert_eq!(told(&mut rx), (vec![], false), "{road}: once");
    }
}

/// At or below the committed head on its chain nothing changes; another chain is
/// the fork alarm by every road, and nothing is committed or signed.
#[test]
fn a_commit_at_or_below_the_head_changes_nothing_and_a_fork_stops() {
    for (road, _) in ROADS {
        for fork in [false, true] {
            let (store, main, fork44) = chain_with_a_fork();
            let old42 = put(&store, main[41], 42, 9);
            let blocks = if fork {
                vec![(55, fork44), (49, old42)]
            } else {
                vec![(50, main[43]), (49, main[42]), (55, main[43])]
            };
            for (at, block) in blocks {
                let dir = tempfile::tempdir().unwrap();
                let (mut engine, mut rx) = member(dir.path(), &store, &main);
                let found = qc(&engine, at, block, true);
                bring(&mut engine, road, &main, &found);
                engine.recheck_committed_head().unwrap();
                assert_eq!(told(&mut rx), (vec![], false), "{road} {at}");
                assert_eq!(engine.last_committed_qc().view, 0, "{road} {at}");
                assert_eq!(engine.committed_head_diverged(), fork, "{road} {at}");
                if fork {
                    let view = engine.current_view() + 1;
                    let justify = qc(&engine, view - 1, main[45], false);
                    propose(&mut engine, view, main[46], main[45], justify);
                    assert_eq!(told(&mut rx), (vec![], false), "{road} {at}: no vote");
                }
            }
        }
    }
}

/// Two commits wait for one header: both are told when it is here, the lower one
/// first. A commit of an ancestor that comes after its descendant's is covered.
#[test]
fn commits_go_out_in_the_order_of_the_chain_and_once() {
    for lower_first in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, mut rx) = member(dir.path(), &store, &main);
        let raw = store.lock().unwrap().remove(&main[44]).unwrap();
        let mut found = [
            qc(&engine, 55, main[44], true),
            qc(&engine, 57, main[45], true),
        ];
        if !lower_first {
            found.reverse();
        }
        for found in &found {
            bring(&mut engine, "timeout", &main, found);
        }
        engine.recheck_committed_head().unwrap();
        assert_eq!(told(&mut rx), (vec![], false), "the header is missing");
        store.lock().unwrap().insert(main[44], raw);
        engine.recheck_committed_head().unwrap();
        assert_eq!(told(&mut rx), (vec![(55, main[44]), (57, main[45])], false));
    }
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, mut rx) = member(dir.path(), &store, &main);
    for (view, height) in [(57, 45), (55, 44)] {
        let found = qc(&engine, view, main[height], true);
        bring(&mut engine, "timeout", &main, &found);
    }
    engine.recheck_committed_head().unwrap();
    assert_eq!(told(&mut rx), (vec![(57, main[45])], false));
}

/// The present view's own commit, first by another road and then by its Decide: told
/// once, the count ends, and the Decide leaves the view as always. The Decide alone
/// is told once too.
#[test]
fn the_present_views_commit_is_told_once() {
    for other_road_first in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, mut rx) = member(dir.path(), &store, &main);
        if other_road_first {
            let phase = engine.current_phase();
            let found = qc(&engine, VIEW, main[46], true);
            bring(&mut engine, "timeout", &main, &found);
            assert_eq!(told(&mut rx), (vec![(VIEW, main[46])], false));
            assert_eq!(engine.consecutive_timeouts(), 0);
            assert_eq!(
                (engine.current_view(), engine.current_phase()),
                (VIEW, phase)
            );
        }
        commit(&mut engine, VIEW, main[46]);
        let once = if other_road_first {
            vec![]
        } else {
            vec![(VIEW, main[46])]
        };
        assert_eq!(told(&mut rx), (once, false));
        assert_eq!(engine.current_view(), VIEW + 1);
    }
}

/// A full output channel loses no commit: it is told, and the last commit moves,
/// when there is room.
#[test]
fn a_full_channel_keeps_the_commit_for_later() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let resolver = Arc::new(MarkerResolver::new(head(&main), links_of(&store)));
    let (mut engine, tx, mut rx) = member_with(dir.path(), resolver.clone(), 1);
    tx.try_send(EngineOutput::ViewChanged { new_view: VIEW })
        .unwrap();
    let found = qc(&engine, 55, main[44], true);
    engine.offer_commit(&found);
    assert_eq!(engine.last_committed_qc().view, 0);
    assert_eq!(told(&mut rx), (vec![], false));
    engine.recheck_committed_head().unwrap();
    assert_eq!(told(&mut rx), (vec![(55, main[44])], false));
    assert_eq!(engine.last_committed_qc(), &found);
    assert_eq!(resolver.carried_out(), Some((55, main[44])));
}

/// A fork that is found while a commit waits for room in the channel stops that
/// commit too.
#[test]
fn a_fork_stops_a_commit_that_is_not_told_yet() {
    let (store, main, _) = chain_with_a_fork();
    let fork45 = put(&store, main[44], 45, 9);
    let dir = tempfile::tempdir().unwrap();
    let resolver = Arc::new(MarkerResolver::new(head(&main), links_of(&store)));
    let (mut engine, tx, mut rx) = member_with(dir.path(), resolver, 1);
    tx.try_send(EngineOutput::ViewChanged { new_view: VIEW })
        .unwrap();
    for (view, block) in [(55, main[44]), (57, fork45)] {
        let found = qc(&engine, view, block, true);
        engine.offer_commit(&found);
    }
    let found = qc(&engine, 58, main[45], true);
    engine.offer_commit(&found);
    assert!(engine.committed_head_diverged());
    assert_eq!(told(&mut rx), (vec![], false));
    engine.recheck_committed_head().unwrap();
    assert_eq!(told(&mut rx), (vec![], false));
}

/// A commit above the view is told once the lock and the view follow it, so that
/// the last commit is never above the lock. The lock on disk is the commit at once, also
/// while the block is not here; that one is asked for when the lock follows.
#[test]
fn a_commit_above_the_view_waits_for_the_lock() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let journal = super::sources::blocks_beside(&path, &main[..=43]);
    let log = FileVoteLog::open(path).unwrap().with_block_journal(journal);
    let resolver = Arc::new(MarkerResolver::new(head(&main), links_of(&store)));
    let (mut engine, _tx, mut rx) = member_on(dir.path(), resolver, 256, log);
    let found = qc(&engine, 70, main[46], true);
    engine.offer_commit(&found);
    assert_eq!(told(&mut rx), (vec![], false));
    assert_eq!(marker_on_disk(dir.path()), main[46]);
    assert_eq!(lock_on_disk(dir.path()), Some((70, main[46])));
    assert_eq!(engine.locked_qc().view, 60);
    assert_eq!(engine.committed_head_missing_link(), None);
    engine.enter_known_commit().unwrap();
    engine.recheck_committed_head().unwrap();
    assert_eq!(told(&mut rx), (vec![], false));
    assert_eq!(engine.last_committed_qc().view, 0);
    assert_eq!(engine.committed_head_missing_link(), Some((main[46], 70)));
    import(&mut engine, main[46], main[45]);
    assert_eq!(told(&mut rx), (vec![(70, main[46])], false));
    assert_eq!((engine.current_view(), engine.locked_qc().view), (71, 70));
    assert_eq!(engine.durable_locked_qc().view, 70);
}

/// The view that the member leads.
const LED: u64 = 66;

/// The member's own block 46 has its Round-1 QC in the view that it leads.
fn leads(engine: &mut ConsensusEngine, main: &[B256]) {
    use n42_primitives::consensus::Vote;
    let entry = qc(engine, LED - 1, main[45], false);
    engine.adopt_verified_qc(&entry).unwrap();
    import(engine, main[46], main[45]);
    engine
        .process_event(ConsensusEvent::BlockReady(main[46], None))
        .unwrap();
    let profile = engine.signing_profile();
    for i in [0u8, 1, 2, 4] {
        let message = profile.vote_message(LED, main[46]);
        let vote = ConsensusMessage::Vote(Vote {
            view: LED,
            block_hash: main[46],
            voter: u32::from(i),
            signature: profile.sign(&test_key(i), &message),
        });
        engine.process_event(ConsensusEvent::Message(vote)).unwrap();
    }
    assert_eq!(engine.locked_qc().view, LED);
}

fn commit_vote(
    engine: &mut ConsensusEngine,
    voter: u8,
    block_hash: B256,
) -> Result<(), n42_consensus::N42ConsensusError> {
    let profile = engine.signing_profile();
    let message = profile.commit_message(LED, block_hash, B256::ZERO);
    let vote = ConsensusMessage::CommitVote(n42_primitives::consensus::CommitVote {
        view: LED,
        block_hash,
        voter: u32::from(voter),
        signature: profile.sign(&test_key(voter), &message),
    });
    engine.process_event(ConsensusEvent::Message(vote))
}

/// The leader learns its own view's commit from another member first: its own
/// CommitQC makes the Decide and leaves the view, and tells no second commit.
#[test]
fn a_leader_that_knows_its_views_commit_tells_it_once() {
    for known in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, mut rx) = member(dir.path(), &store, &main);
        leads(&mut engine, &main);
        told(&mut rx);
        if known {
            let found = qc(&engine, LED, main[46], true);
            engine.offer_commit(&found);
            assert_eq!(told(&mut rx).0, vec![(LED, main[46])]);
        }
        for i in [0u8, 1, 2, 4] {
            let _ = commit_vote(&mut engine, i, main[46]);
        }
        let once = if known { vec![] } else { vec![(LED, main[46])] };
        assert_eq!(told(&mut rx).0, once, "known={known}");
        assert_eq!(engine.current_view(), LED + 1);
    }
}

/// The output channel is full when the leader's last commit vote comes: the commit is
/// known at once, and told when there is room, without another vote. A vote that comes
/// later still sends the Decide and tells no second commit.
#[test]
fn a_leaders_commit_with_a_full_channel_is_told_later() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let resolver = Arc::new(MarkerResolver::new(head(&main), links_of(&store)));
    let (mut engine, tx, mut rx) = member_with(dir.path(), resolver.clone(), 256);
    leads(&mut engine, &main);
    told(&mut rx);
    let filler = || EngineOutput::ViewChanged { new_view: LED };
    while tx.try_send(filler()).is_ok() {}
    for i in [0u8, 1, 2, 4] {
        let _ = commit_vote(&mut engine, i, main[46]);
    }
    assert_eq!(resolver.committed_view(), Some(LED));
    assert_eq!(marker_on_disk(dir.path()), main[46]);
    assert_eq!(engine.current_view(), LED);
    assert_eq!(told(&mut rx), (vec![], false));
    engine.recheck_committed_head().unwrap();
    assert_eq!(told(&mut rx), (vec![(LED, main[46])], false));

    commit_vote(&mut engine, 5, main[46]).unwrap();
    let mut decides = 0;
    while let Ok(output) = rx.try_recv() {
        match output {
            EngineOutput::BroadcastMessage(ConsensusMessage::Decide(_)) => decides += 1,
            EngineOutput::BlockCommitted { .. } | EngineOutput::CommittedLate { .. } => {
                panic!("told twice")
            }
            _ => {}
        }
    }
    assert_eq!((decides, engine.current_view()), (1, LED + 1));
}

/// The CommitQC in the header of an imported block, and one that a member without a
/// commit finds below its stored head.
#[test]
fn a_commit_in_a_stored_header_commits() {
    for (road, marker) in [("imported", None), ("stored head", Some(genesis()))] {
        let (store, main, fork44) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (probe, _) = engine_at(1, dir.path().join("p2.bin"), Arc::new(Unasked));
        let links = Carrying {
            links: links_of(&store),
            qcs: HashMap::from([(main[46], wire(qc(&probe, 55, main[44], true)))]),
        };
        let resolver = resolver_at(marker.unwrap_or(head(&main)), links, main[46], 46);
        let (mut engine, _tx, mut rx) = member_with(dir.path(), Arc::new(resolver), 256);
        if marker.is_none() {
            import(&mut engine, main[46], main[45]);
        } else {
            let _ = engine.committed_head_missing_link();
        }
        engine.recheck_committed_head().unwrap();
        assert_eq!(told(&mut rx), (vec![(55, main[44])], false), "{road}");
        engine.recheck_committed_head().unwrap();
        assert_eq!(told(&mut rx), (vec![], false), "{road}: once");

        // The node stops here: the next start has the commit from the marker alone.
        drop(engine);
        assert_eq!(marker_on_disk(dir.path()), main[44], "{road}");
        assert_eq!(lock_on_disk(dir.path()), None, "{road}");
        let (orch, _lanes) = start(dir.path(), VIEW, &store);
        let resolver = orch.engine.committed_head_resolver();
        assert_eq!(resolver.committed_view(), Some(55), "{road}");
        assert_ne!(
            orch.engine.committed_head_verdict(fork44).label(),
            "allow",
            "{road}"
        );
    }
}

/// The marker names block 45 (view 60) and the start knows a commit above it, from the
/// lock or the snapshot. The marker follows without the block, but only after every
/// source not above that commit is compared: while the header of one is missing it stays,
/// and for good when that one turns out to be on another chain. A commit above it that has
/// no place yet does not hold the marker; it moves it, or is the fork alarm, when its
/// header is here. One in between holds a higher one back. The marker never moves down.
#[test]
fn a_start_moves_the_marker_after_every_source_is_compared() {
    for case in [
        "snapshot alone",
        "a lower one is missing",
        "a lower one conflicts",
        "a higher one is missing",
        "a higher one conflicts",
        "one in between is missing",
    ] {
        let (store, main, fork44) = chain_with_a_fork();
        let side = put(&store, main[45], 46, 9);
        let dir = tempfile::tempdir().unwrap();
        stopped_after_the_marker(dir.path(), &store, &main);
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let sure = qc(&probe, 62, main[46], true);
        // The snapshot's commit, the lock, the block whose header is missing.
        let (last, lock, away) = match case {
            "snapshot alone" => (sure, qc(&probe, 62, main[46], false), None),
            "a lower one is missing" => (qc(&probe, 50, main[43], true), sure, Some(main[43])),
            "a lower one conflicts" => (qc(&probe, 55, fork44, true), sure, Some(fork44)),
            "a higher one is missing" => (sure, qc(&probe, 66, main[47], true), Some(main[47])),
            "a higher one conflicts" => (sure, qc(&probe, 66, side, true), Some(side)),
            _ => (sure, qc(&probe, 66, main[47], true), Some(main[46])),
        };
        let log = FileVoteLog::open(dir.path().join("vote_log.bin")).unwrap();
        n42_consensus::VoteLogWriter::record_lock_ext(&log, &lock, None).unwrap();
        drop(log);
        // A lower one is found by the header above it, which is away as well.
        let above = case.starts_with("a lower one").then_some(main[44]);
        let away: Vec<_> = (away.into_iter().chain(above))
            .map(|hash| (hash, store.lock().unwrap().remove(&hash).unwrap()))
            .collect();
        let links = || links_of(&store);
        let (mut orch, _lanes) = start_having(dir.path(), 63, last, links, Some(&main[..=45]));
        orch.enter_start_view();
        orch.engine.recheck_committed_head().unwrap();
        assert!(!orch.engine.committed_head_diverged(), "{case}");
        let now = match case {
            "snapshot alone" | "a higher one is missing" | "a higher one conflicts" => main[46],
            _ => main[45],
        };
        assert_eq!(marker_on_disk(dir.path()), now, "{case}");
        assert_eq!(told(&mut orch.output_rx), (vec![], false), "{case}");

        store.lock().unwrap().extend(away);
        std::thread::sleep(Duration::from_millis(110));
        orch.engine.recheck_committed_head().unwrap();
        let conflict = case.ends_with("conflicts");
        assert_eq!(orch.engine.committed_head_diverged(), conflict, "{case}");
        let then = match case {
            "a higher one is missing" | "one in between is missing" => main[47],
            "a lower one conflicts" => main[45],
            _ => main[46],
        };
        assert_eq!(marker_on_disk(dir.path()), then, "{case}");
        assert_eq!(told(&mut orch.output_rx), (vec![], false), "{case}");
        import(&mut orch.engine, main[46], main[45]);
        let commits = if case == "a lower one is missing" {
            vec![(62, main[46])]
        } else {
            vec![]
        };
        assert_eq!(told(&mut orch.output_rx), (commits, false), "{case}");
        assert_eq!(marker_on_disk(dir.path()), then, "{case}");
    }
}

/// The committed block is not here: it is asked for by hash, a block on another
/// branch gets no vote meanwhile, and it is committed when it comes.
#[tokio::test]
async fn a_missing_block_is_fetched_and_then_committed() {
    use crate::committed_head_resolver::native_header_links;
    let dir = tempfile::tempdir().unwrap();
    let local: Store = Arc::default();
    let block1 = put(&local, identity().genesis_hash, 1, 0x60_04);
    let (block2, body2) = test_gov5_block_rlp(block1, 2, 61);
    let other2 = put(&local, block1, 2, 0x60_05);
    for raw in local.lock().unwrap().values() {
        n42_consensus::remember_gov5_native_header(raw);
    }
    let c = Marker::Committed {
        hash: block1,
        view: 60,
    };
    let resolver = Arc::new(MarkerResolver::new(c, native_header_links()));
    let lock = |engine: &ConsensusEngine| qc(engine, 60, block1, false);
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let log = dir.path().join("vote_log.bin");
    let (engine, output_rx) = engine_locked_at(VIEW, lock(&probe), log, resolver);
    let (mut orch, (_commands, mut priority), _events) = participant(engine, output_rx);
    orch.head_block_hash = block1;
    let found = qc(&orch.engine, 61, block2, true);
    let message = timeout(&orch.engine, VIEW - 1, found.clone());
    (orch.engine)
        .process_event(ConsensusEvent::Message(message))
        .unwrap();
    assert_eq!(
        orch.engine.committed_head_missing_link(),
        Some((block2, 61))
    );
    let justify = qc(&orch.engine, 62, block1, false);
    propose(&mut orch.engine, VIEW, other2, block1, justify);
    assert_eq!(told(&mut orch.output_rx), (vec![], false));

    let source = PeerId::random();
    orch.handle_network_event(NetworkEvent::PeerConnected(source))
        .await;
    assert_eq!(asked(&mut priority), vec![block2]);
    orch.handle_network_event(NetworkEvent::Gov5BlockFetched {
        source,
        requested_hash: block2,
        rlp: body2.into(),
    })
    .await;
    orch.engine.recheck_committed_head().unwrap();
    assert_eq!(told(&mut orch.output_rx), (vec![(61, block2)], false));
    assert!(!orch.engine.committed_head_diverged());
}

/// The block of a placed commit is asked for by hash, but not while a range catch-up is
/// running, which brings it.
#[tokio::test]
async fn a_running_range_brings_the_block_of_a_placed_commit() {
    for running in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let journal = super::sources::blocks_beside(&path, &main[..=43]);
        let log = FileVoteLog::open(path).unwrap().with_block_journal(journal);
        let resolver = Arc::new(MarkerResolver::new(head(&main), links_of(&store)));
        let (mut engine, _tx, rx) = member_on(dir.path(), resolver, 256, log);
        engine.offer_commit(&qc(&engine, 55, main[44], true));
        let (mut orch, (_commands, mut priority), _events) = participant(engine, rx);
        let peer = PeerId::random();
        orch.connected_peers.insert(peer);
        if running {
            orch.note_range_peer_status(peer, 80);
            let now = std::time::Instant::now();
            assert!(orch.range_catchup.activate(43, 80, now));
        }
        orch.fetch_committed_head_gap();
        let by_hash = if running { vec![] } else { vec![main[44]] };
        assert_eq!(asked(&mut priority), by_hash, "{running}");
    }
}

/// To the execution layer: block 45 becomes the head with block 44 below it, the
/// present view's clock runs on, and block 44's own commit moves nothing back. A
/// commit that catch-up executed already asks for nothing.
#[tokio::test]
async fn a_late_commit_reaches_the_execution_layer() {
    for executed in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, rx) = member(dir.path(), &store, &main);
        import(&mut engine, main[44], main[43]);
        import(&mut engine, main[45], main[44]);
        let (mut orch, _lanes, _events) = participant(engine, rx);
        let el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        orch.el = Some(el.clone());
        orch.async_finalize_fcu = false;
        let state = Arc::new(crate::consensus_state::SharedConsensusState::new(vset()));
        orch.consensus_state = Some(state.clone());
        let started = tokio::time::Instant::now();
        orch.view_started_at = Some(started);
        (orch.head_block_hash, orch.execution_validated_head_view) = if executed {
            (main[46], 58)
        } else {
            (main[43], 50)
        };
        for (view, height) in [(57, 45), (55, 44)] {
            let found = qc(&orch.engine, view, main[height], true);
            orch.engine.offer_commit(&found);
            while let Ok(output) = orch.output_rx.try_recv() {
                orch.handle_engine_output(output).await;
            }
        }
        let (heads, at) = if executed {
            (vec![], (main[46], 58))
        } else {
            (vec![main[45]], (main[45], 57))
        };
        assert_eq!(el.fcu_heads(), heads, "executed={executed}");
        assert_eq!(
            (orch.head_block_hash, orch.execution_validated_head_view),
            at
        );
        assert_eq!(orch.view_started_at, Some(started));
        assert_eq!(orch.last_commit_qc.as_ref().map(|qc| qc.view), Some(57));
        let shown = state.load_committed_qc();
        assert_eq!((*shown).as_ref().map(|qc| qc.view), Some(57));
        assert_eq!(orch.engine.current_view(), VIEW);
    }
}

/// The height of a late commit comes from its header when its data is gone, and the
/// view gauge does not go back.
#[tokio::test]
async fn a_late_commit_counts_by_its_header() {
    use metrics_util::debugging::DebuggingRecorder;
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let block = super::super::profile1::remembered_header(81, main[45], |_| {}).hash();
    let (engine, rx) = member(dir.path(), &store, &main);
    let (mut orch, _lanes, _events) = participant(engine, rx);
    orch.committed_block_count = 90;
    let commit_qc = qc(&orch.engine, 57, block, true);
    orch.handle_engine_output(EngineOutput::CommittedLate {
        view: 57,
        block_hash: block,
        commit_qc,
    })
    .await;
    assert_eq!(orch.committed_block_count, 90);
    let gauge = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .any(|(key, ..)| key.key().name() == "n42_consensus_view");
    assert!(!gauge);
}

/// The node stopped after the marker was written for block 45 (view 60) and before
/// anything else heard of the commit.
fn stopped_after_the_marker(dir: &std::path::Path, store: &Store, main: &[B256]) {
    let (mut orch, _lanes) = start(dir, 60, store);
    orch.engine.on_timeout().unwrap();
    let found = qc(&orch.engine, 60, main[45], true);
    orch.engine.offer_commit(&found);
    assert_eq!(orch.engine.last_committed_qc(), &found);
}

/// The next start commits the marker's block by itself, once, from the genesis
/// snapshot or an older one. A snapshot that names it already tells nothing.
#[test]
fn a_start_tells_the_commit_that_only_the_marker_names() {
    for (last, expected) in [(None, 1), (Some((55, 44)), 1), (Some((60, 45)), 0)] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        stopped_after_the_marker(dir.path(), &store, &main);
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let last = last.map_or(
            QuorumCertificate::genesis(),
            |(view, height): (u64, usize)| qc(&probe, view, main[height], true),
        );
        let (mut orch, _lanes) = start_with(dir.path(), 63, last, || links_of(&store));
        orch.enter_start_view();
        let commits = vec![(60, main[45]); expected];
        assert_eq!(told(&mut orch.output_rx), (commits, false));
        assert_eq!(orch.engine.last_committed_qc().view, 60);
        assert_eq!(orch.engine.locked_qc().view, 60);
        assert_eq!(orch.engine.current_view(), 63);
        orch.enter_start_view();
        orch.engine.recheck_committed_head().unwrap();
        let found = qc(&orch.engine, 60, main[45], true);
        orch.engine.offer_commit(&found);
        assert_eq!(told(&mut orch.output_rx), (vec![], false), "once");
    }
}

/// The start's commit reaches the execution layer with its ancestors before any
/// message of the network.
#[tokio::test]
async fn a_starts_commit_reaches_the_execution_layer() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    stopped_after_the_marker(dir.path(), &store, &main);
    let (mut orch, _lanes) = start(dir.path(), 63, &store);
    let el = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    orch.el = Some(el.clone());
    orch.async_finalize_fcu = false;
    orch.head_block_hash = main[43];
    for height in [44, 45] {
        import(&mut orch.engine, main[height], main[height - 1]);
    }
    orch.enter_start_view();
    while let Ok(output) = orch.output_rx.try_recv() {
        orch.handle_engine_output(output).await;
    }
    assert_eq!(el.fcu_heads(), vec![main[45]]);
    assert_eq!(orch.head_block_hash, main[45]);
}

/// The start's commit is not told while the snapshot's
/// commit is not shown to be on its chain, on a recorded fork, on a halted node or
/// when it is the CP1 anchor.
#[test]
fn a_start_does_not_tell_a_commit_it_cannot_place() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    stopped_after_the_marker(dir.path(), &store, &main);
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let raw = store.lock().unwrap().remove(&main[44]).unwrap();
    let last = qc(&probe, 50, main[43], true);
    let (mut orch, _lanes) = start_with(dir.path(), 63, last, || links_of(&store));
    orch.enter_start_view();
    assert_eq!(told(&mut orch.output_rx), (vec![], false));
    store.lock().unwrap().insert(main[44], raw);
    std::thread::sleep(Duration::from_millis(110));
    orch.engine.recheck_committed_head().unwrap();
    assert_eq!(told(&mut orch.output_rx), (vec![(60, main[45])], false));

    let (store, main, fork44) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    stopped_after_the_marker(dir.path(), &store, &main);
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    // The two commits prove a fork at the first start; the second one reads the flag.
    for last in [qc(&probe, 55, fork44, true), QuorumCertificate::genesis()] {
        let view = last.view;
        let (mut orch, _lanes) = start_with(dir.path(), 63, last, || links_of(&store));
        orch.enter_start_view();
        assert!(orch.engine.committed_head_diverged());
        assert_eq!(told(&mut orch.output_rx), (vec![], false), "{view}");
        assert_eq!(orch.engine.last_committed_qc().view, view);
    }

    let dir = tempfile::tempdir().unwrap();
    stopped_after_the_marker(dir.path(), &store, &main);
    let (orch, _lanes) = start(dir.path(), 63, &store);
    let halt = Arc::new(crate::halt::Halt::in_memory());
    halt.trip(crate::halt::HaltEvidence {
        reason: crate::halt::HaltReason::ConflictingCommit {
            number: 7,
            committed: B256::repeat_byte(1),
            conflicting: B256::repeat_byte(2),
        },
        view: 9,
        commit_qc: None,
        at_unix_ms: 1,
    });
    let mut orch = orch.with_halt(halt);
    orch.enter_start_view();
    assert_eq!(told(&mut orch.output_rx), (vec![], false), "halted");

    let commit = qc(&probe, 60, main[45], true);
    for (anchor, expected) in [
        (commit.clone(), None),
        (qc(&probe, 50, main[43], true), Some(commit.clone())),
    ] {
        let inputs = SeedInputs {
            marker: Some(Ok(commit.clone())),
            cp1_anchor: Some(anchor.into()),
            chain_has_blocks: true,
            ..Default::default()
        };
        let seed = seed_marker(&inputs, &links_of(&store), identity(), &vset());
        assert_eq!(seed.commit.as_ref(), Some(&commit));
        assert_eq!(seed.untold(&inputs), expected);
    }
}

/// The running loop asks at once for the block that a waiting commit's place depends
/// on, however far the next tick is. The certified block itself is here: a message
/// that names a missing one asks for it already.
#[tokio::test]
async fn a_waiting_commits_block_is_asked_for_at_once() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    store.lock().unwrap().remove(&main[44]).unwrap();
    let (engine, rx) = member(dir.path(), &store, &main);
    let message = timeout(&engine, VIEW, qc(&engine, 57, main[45], true));
    let (mut orch, (_commands, mut priority), events) = participant(engine, rx);
    let source = PeerId::random();
    orch.connected_peers.insert(source);
    let far = tokio::time::Instant::now() + Duration::from_secs(3600);
    orch.committed_head_recheck_at = Some(far);
    let run = tokio::spawn(orch.run());
    let message = Box::new(message);
    events
        .send(NetworkEvent::ConsensusMessage { source, message })
        .await
        .unwrap();
    asks_for(&mut priority, main[44]).await;
    run.abort();
}

/// However many commits begin to wait, the re-check comes forward to one turn in
/// [`COMMITTED_HEAD_HURRY`], and a commit seen before brings nothing forward.
#[tokio::test]
async fn many_waiting_commits_do_not_make_the_recheck_spin() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (engine, rx) = member(dir.path(), &store, &main);
    let (mut orch, _lanes, _events) = participant(engine, rx);
    let started = tokio::time::Instant::now();
    orch.hurry_committed_head_recheck();
    assert_eq!(orch.committed_head_recheck_at, None);
    for i in 0..20u8 {
        let block = B256::repeat_byte(0xc0 + i);
        let found = qc(&orch.engine, 70 + u64::from(i), block, true);
        orch.engine.offer_commit(&found);
        orch.hurry_committed_head_recheck();
        let at = orch.committed_head_recheck_at;
        if i == 0 {
            assert!(at.is_some_and(|at| at <= tokio::time::Instant::now()));
            // The loop's turn on it, a while from now: no real clock is waited for.
            orch.committed_head_recheck_at = None;
            orch.committed_head_checked_at = Some(started + Duration::from_secs(3600));
            orch.engine.offer_commit(&found);
            orch.hurry_committed_head_recheck();
            assert_eq!(orch.committed_head_recheck_at, None);
        } else {
            let turn = started + Duration::from_secs(3600);
            assert_eq!(at, Some(turn + COMMITTED_HEAD_HURRY));
        }
    }
}

/// A late commit while this member leads the present view: the build that is planned
/// keeps its time and slot; with none planned one is planned; after the proposal no
/// second build starts.
#[tokio::test]
async fn a_late_commit_leaves_the_leaders_build_alone() {
    const LED: u64 = 66;
    for (planned, proposed) in [(true, false), (false, false), (false, true)] {
        for imported in [true, false] {
            let (store, main, _) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            let (mut engine, rx) = member(dir.path(), &store, &main);
            let entry = qc(&engine, LED - 1, main[45], false);
            engine.adopt_verified_qc(&entry).unwrap();
            import(&mut engine, main[44], main[43]);
            import(&mut engine, main[45], main[44]);
            assert!(engine.is_current_leader());
            if proposed {
                import(&mut engine, main[46], main[45]);
                (engine.process_event(ConsensusEvent::BlockReady(main[46], None))).unwrap();
            }
            let (orch, _lanes, _events) = participant(engine, rx);
            let mut orch = orch.with_unbound_validator_peers(true);
            orch.connected_peers
                .extend(std::iter::repeat_with(PeerId::random).take(6));
            told(&mut orch.output_rx);
            let el = Arc::new(MockExecutionLayer::new(
                PayloadStatusEnum::Valid,
                PayloadStatusEnum::Valid,
            ));
            orch.el = Some(el.clone());
            orch.async_finalize_fcu = false;
            orch.slot_time = Duration::from_secs(8);
            if proposed {
                orch.slot_time = Duration::ZERO;
            }
            (orch.head_block_hash, orch.execution_validated_head_view) = (main[43], 50);
            let at = tokio::time::Instant::now() + Duration::from_millis(700);
            if planned {
                orch.next_build_at = Some(at);
                orch.next_slot_timestamp = Some(1234);
            }
            let found = qc(&orch.engine, 55, main[44], true);
            if imported {
                orch.engine.offer_commit(&found);
                while let Ok(output) = orch.output_rx.try_recv() {
                    orch.handle_engine_output(output).await;
                }
                assert_eq!(el.fcu_heads(), vec![main[44]]);
            } else {
                orch.late_commit_views.insert(55);
                orch.handle_import_done(main[44], 55, ImportOutcome::Valid, 0)
                    .await;
            }
            assert_eq!(orch.head_block_hash, main[44]);
            if planned {
                assert_eq!(orch.next_build_at, Some(at));
                assert_eq!(orch.next_slot_timestamp, Some(1234));
            } else {
                assert_eq!(orch.next_build_at.is_some(), !proposed);
            }
            assert!(el.build_parents.lock().unwrap().is_empty());
            assert_eq!(told(&mut orch.output_rx), (vec![], false));
        }
    }
}

/// The header places the commit and its block is not here: the marker moves at
/// once, the last commit and the node wait, and the block is asked for. A block beside it
/// gets no vote and one on it does. It is committed when the block is here. The same for
/// the start's commit.
#[test]
fn a_commit_placed_by_its_header_is_held_and_waits_for_its_block() {
    let on_disk = |dir: &std::path::Path| {
        crate::persistence::load_committed_head(&dir.join("vote_log.bin"))
            .unwrap()
            .map(|qc| qc.view)
    };
    for at_start in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let beside = put(&store, main[43], 44, 9);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let found = qc(&probe, 55, main[44], true);
        let c = if at_start {
            Marker::Committed {
                hash: main[44],
                view: 55,
            }
        } else {
            head(&main)
        };
        let resolver = MarkerResolver::new(c, links_of(&store));
        let resolver = Arc::new(if at_start {
            resolver
                .with_start(Some(found.clone()), None)
                .with_untold_commit(Some(found.clone()))
        } else {
            resolver
        });
        // The execution layer has the chain up to block 43.
        let journal = super::sources::blocks_beside(&path, &main[..=43]);
        let log = FileVoteLog::open(path.clone())
            .unwrap()
            .with_block_journal(journal);
        let (mut engine, _tx, mut rx) = member_on(dir.path(), resolver, 256, log);
        if at_start {
            engine.commit_found_at_start();
        } else {
            bring(&mut engine, "timeout", &main, &found);
        }
        engine.recheck_committed_head().unwrap();
        assert_eq!(told(&mut rx), (vec![], false), "{at_start}");
        assert_eq!(engine.last_committed_qc().view, 0);
        assert_eq!(engine.durable_locked_qc().view, 60);
        assert_eq!(on_disk(dir.path()), Some(55));
        assert_eq!(
            engine.committed_head_missing_link(),
            Some((main[44], 55)),
            "{at_start}"
        );
        assert_ne!(engine.committed_head_verdict(beside).label(), "allow");
        assert_eq!(engine.committed_head_verdict(main[46]).label(), "allow");

        std::thread::sleep(Duration::from_millis(110));
        import(&mut engine, main[44], main[43]);
        assert_eq!(told(&mut rx), (vec![(55, main[44])], false), "{at_start}");
        assert_eq!(on_disk(dir.path()), Some(55));
        assert_eq!(engine.committed_head_missing_link(), None);
        engine.recheck_committed_head().unwrap();
        assert_eq!(told(&mut rx), (vec![], false), "{at_start}: once");
    }
}

/// A fork found after the engine told a late commit and before the node handled it:
/// the forkchoice stays.
#[tokio::test]
async fn a_fork_found_before_the_node_handles_a_late_commit_stops_it() {
    for fork in [false, true] {
        let (store, main, fork44) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (engine, rx) = member(dir.path(), &store, &main);
        let (mut orch, _lanes, _events) = participant(engine, rx);
        let el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        orch.el = Some(el.clone());
        orch.async_finalize_fcu = false;
        (orch.head_block_hash, orch.execution_validated_head_view) = (main[43], 50);
        let found = qc(&orch.engine, 55, main[44], true);
        orch.engine.offer_commit(&found);
        if fork {
            let other = qc(&orch.engine, 57, fork44, true);
            orch.engine.offer_commit(&other);
        }
        assert_eq!(orch.engine.committed_head_diverged(), fork);
        while let Ok(output) = orch.output_rx.try_recv() {
            orch.handle_engine_output(output).await;
        }
        let (heads, head) = if fork {
            (vec![], main[43])
        } else {
            (vec![main[44]], main[44])
        };
        assert_eq!(el.fcu_heads(), heads);
        assert_eq!(orch.head_block_hash, head);
        assert_eq!(orch.last_commit_qc.is_none(), fork);
    }
}

/// K (view 66) is placed by its header and its block is not here. Then a commit of block
/// 46 on the main chain comes, whose block is here, with or without a restart between:
/// the fork alarm by each road. The marker and the lock on disk stay K's, and nothing is
/// carried out.
#[tokio::test]
async fn placed_k_then_a_commit_beside_it() {
    for road in ["offer 62", "offer 70", "Decide"] {
        for restart in [false, true] {
            let (store, main, _) = chain_with_a_fork();
            let side = put(&store, main[45], 46, 9);
            let dir = tempfile::tempdir().unwrap();
            let started = |view| {
                let genesis = QuorumCertificate::genesis();
                let links = || links_of(&store);
                start_having(dir.path(), view, genesis, links, Some(&main[..=45]))
            };
            let mut member = Member::new(started(59), main[44]);
            member.orch.engine.on_timeout().unwrap();
            commit(&mut member.orch.engine, 60, main[45]);
            member.deliver().await;
            let engine = &mut member.orch.engine;
            let lock = qc(engine, 80, main[45], false);
            engine.adopt_verified_qc(&lock).unwrap();
            engine.offer_commit(&qc(engine, 66, side, true));
            engine.recheck_committed_head().unwrap();
            import(engine, main[46], main[45]);
            let view = engine.current_view();
            if restart {
                drop(member);
                member = Member::new(started(view), main[45]);
                member.orch.enter_start_view();
                import(&mut member.orch.engine, main[46], main[45]);
            }
            let (heads, head) = (member.el.fcu_heads(), member.orch.head_block_hash);
            let engine = &mut member.orch.engine;
            let last = engine.last_committed_qc().view;
            match road {
                "offer 62" => engine.offer_commit(&qc(engine, 62, main[46], true)),
                "offer 70" => engine.offer_commit(&qc(engine, 70, main[46], true)),
                _ => commit(engine, view, main[46]),
            }
            let at = format!("{road}, restart {restart}");
            assert!(engine.committed_head_diverged(), "{at}");
            assert_eq!(engine.last_committed_qc().view, last, "{at}");
            assert_eq!(marker_on_disk(dir.path()), side, "{at}");
            assert_eq!(lock_on_disk(dir.path()), Some((66, side)), "{at}");
            while let Ok(output) = member.orch.output_rx.try_recv() {
                let commits = matches!(
                    output,
                    EngineOutput::BlockCommitted { .. } | EngineOutput::CommittedLate { .. }
                );
                assert!(!commits, "{at}");
                member.orch.handle_engine_output(output).await;
            }
            assert_eq!(member.el.fcu_heads(), heads, "{at}");
            assert_eq!(member.orch.head_block_hash, head, "{at}");
        }
    }
}

/// Counts how often a header is read.
struct Counted<L> {
    links: L,
    reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl<L: ChainView> ChainView for Counted<L> {
    fn link(&self, block: B256) -> Option<Link> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.links.link(block)
    }
}

impl<L: EmbeddedQcs> EmbeddedQcs for Counted<L> {
    fn embedded_qc(&self, block: B256) -> Option<n42_network::h2_wire::H2QuorumCertificate> {
        self.links.embedded_qc(block)
    }
}

/// Placed commits that cannot be told yet cost no walk of the headers at an event: ones
/// above the lock, one without its block, one without room in the channel.
#[test]
fn waiting_commits_walk_no_headers() {
    for case in ["above the lock", "no block", "no room"] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let links = Counted {
            links: links_of(&store),
            reads: reads.clone(),
        };
        let resolver = Arc::new(MarkerResolver::new(head(&main), links));
        let path = dir.path().join("vote_log.bin");
        let mut log = FileVoteLog::open(path.clone()).unwrap();
        if case == "no block" {
            log = log.with_block_journal(super::sources::blocks_beside(&path, &main[..=43]));
        }
        let outputs = if case == "no room" { 1 } else { 256 };
        let (mut engine, tx, mut rx) = member_on(dir.path(), resolver, outputs, log);
        if case == "no room" {
            tx.try_send(EngineOutput::ViewChanged { new_view: VIEW })
                .unwrap();
        }
        let first = if case == "above the lock" { 70 } else { 55 };
        for (view, height) in (first..).zip(44..=46) {
            let found = qc(&engine, view, main[height], true);
            engine.offer_commit(&found);
        }
        assert_eq!(told(&mut rx), (vec![], false), "{case}");
        if case == "no room" {
            tx.try_send(EngineOutput::ViewChanged { new_view: VIEW })
                .unwrap();
        }
        let before = reads.load(std::sync::atomic::Ordering::Relaxed);
        assert!(before > 0);
        // Commits what is due, as the end of every event does.
        for _ in 0..10 {
            engine.commit_found_at_start();
        }
        let after = reads.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(after, before, "{case}");
        assert_eq!(engine.last_committed_qc().view, 0, "{case}");
    }
}

/// A start source whose header nobody has leaves the block of a placed commit its turns,
/// and the block the source its own, whichever of the peers is asked in turn. After a
/// found fork neither is asked for.
#[test]
fn a_missing_header_and_a_missing_block_take_turns() {
    let (store, main, fork44) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    // The source is found by the header above it, which is away as well.
    let away = [41, 42].map(|at| (main[at], store.lock().unwrap().remove(&main[at]).unwrap()));
    let source = (SeedSource::SnapshotCommit, qc(&probe, 48, main[41], true));
    let resolver =
        MarkerResolver::new(head(&main), links_of(&store)).with_seed_sources(vec![source]);
    let journal = super::sources::blocks_beside(&path, &main[..=43]);
    let log = FileVoteLog::open(path).unwrap().with_block_journal(journal);
    let (mut engine, _tx, mut rx) = member_on(dir.path(), Arc::new(resolver), 256, log);
    engine.offer_commit(&qc(&probe, 55, main[44], true));
    engine.recheck_committed_head().unwrap();
    for peers in [1usize, 2, 3, 7] {
        let mut asked = HashSet::new();
        for turn in 0..16 * peers {
            let (block, _) = engine.committed_head_missing_link().unwrap();
            asked.insert((block, turn % peers));
        }
        for peer in 0..peers {
            let of_peer = || asked.iter().filter(|(_, at)| *at == peer);
            assert!(
                of_peer().any(|(block, _)| *block == main[44]),
                "{peers} {peer}"
            );
            assert!(
                of_peer().any(|(block, _)| *block != main[44]),
                "{peers} {peer}"
            );
        }
    }
    assert_eq!(told(&mut rx), (vec![], false));

    store.lock().unwrap().extend(away);
    std::thread::sleep(Duration::from_millis(110));
    engine.recheck_committed_head().unwrap();
    for _ in 0..8 {
        assert_eq!(engine.committed_head_missing_link(), Some((main[44], 55)));
    }
    engine.offer_commit(&qc(&probe, 57, fork44, true));
    assert!(engine.committed_head_diverged());
    assert_eq!(engine.committed_head_missing_link(), None);
}

/// A marker file that is there and cannot be read, or whose certificate does not verify,
/// may have held a higher commit: the start's commit does not replace it and waits. The
/// next commit takes its place.
#[test]
fn a_start_leaves_a_marker_that_says_nothing() {
    for readable in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let file = crate::persistence::committed_head_path(&path);
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let log = FileVoteLog::open(path).unwrap();
        if readable {
            let wrong = QuorumCertificate {
                view: 55,
                ..qc(&probe, 54, main[44], true)
            };
            n42_consensus::VoteLogWriter::record_committed_head(&log, &wrong).unwrap();
        } else {
            std::fs::write(&file, b"no marker").unwrap();
        }
        let held = std::fs::read(&file).unwrap();
        let c = Marker::Committed {
            hash: main[45],
            view: 60,
        };
        let found = qc(&probe, 60, main[45], true);
        let resolver = MarkerResolver::new(c, links_of(&store))
            .with_start(Some(found.clone()), None)
            .with_untold_commit(Some(found));
        let (mut engine, _tx, mut rx) = member_on(dir.path(), Arc::new(resolver), 256, log);
        engine.commit_found_at_start();
        for _ in 0..3 {
            engine.recheck_committed_head().unwrap();
            assert!(std::fs::read(&file).unwrap() == held, "{readable}");
            assert_eq!(told(&mut rx), (vec![], false), "{readable}");
            assert_eq!(engine.last_committed_qc().view, 0);
        }
        engine.offer_commit(&qc(&probe, 62, main[46], true));
        assert_eq!(marker_on_disk(dir.path()), main[46]);
        // The waiting one goes out before the one that made the marker.
        engine.enter_known_commit().unwrap();
        engine.recheck_committed_head().unwrap();
        let commits = vec![(60, main[45]), (62, main[46])];
        assert_eq!(told(&mut rx), (commits, false), "{readable}");
    }
}

/// A marker that cannot be written holds the start's commit back, and a later one with it;
/// both go out by themselves, in order, when it can be written. No commit vote goes before.
#[test]
fn a_failed_marker_write_holds_the_late_commit() {
    for later in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        stopped_after_the_marker(dir.path(), &store, &main);
        let path = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let log = FileVoteLog::open(path.clone()).unwrap();
        let lock = qc(&probe, 62, main[46], true);
        n42_consensus::VoteLogWriter::record_lock_ext(&log, &lock, None).unwrap();
        drop(log);
        // A directory where the new file is written first.
        let in_the_way = crate::persistence::committed_head_path(&path).with_extension("bin.tmp");
        std::fs::create_dir(&in_the_way).unwrap();
        let genesis = QuorumCertificate::genesis();
        let (mut orch, _lanes) = start_with(dir.path(), 63, genesis, || links_of(&store));
        orch.enter_start_view();
        let mut commits = vec![(62, main[46])];
        if later {
            let found = qc(&orch.engine, 63, main[47], true);
            orch.engine.offer_commit(&found);
            commits.push((63, main[47]));
        }
        for _ in 0..3 {
            orch.engine.recheck_committed_head().unwrap();
        }
        assert_eq!(marker_on_disk(dir.path()), main[45]);
        assert_eq!(told(&mut orch.output_rx), (vec![], false));
        assert_eq!(orch.engine.last_committed_qc().view, 0);
        std::fs::remove_dir(&in_the_way).unwrap();
        std::thread::sleep(Duration::from_millis(110));
        orch.engine.recheck_committed_head().unwrap();
        assert_eq!(marker_on_disk(dir.path()), commits.last().unwrap().1);
        assert_eq!(told(&mut orch.output_rx), (commits, false), "{later}");
    }
}

/// The start's commit waits for a lower source whose header nobody has: its block is
/// asked for all the same, in turn with that header.
#[test]
fn a_starts_commit_asks_for_its_block_while_a_source_is_missing() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    stopped_after_the_marker(dir.path(), &store, &main);
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    for at in [43, 44] {
        store.lock().unwrap().remove(&main[at]).unwrap();
    }
    let last = qc(&probe, 50, main[43], true);
    let links = || links_of(&store);
    let (mut orch, _lanes) = start_having(dir.path(), 63, last, links, Some(&main[..=43]));
    orch.enter_start_view();
    orch.engine.recheck_committed_head().unwrap();
    let asked: HashSet<_> = (0..32)
        .filter_map(|_| orch.engine.committed_head_missing_link())
        .map(|(block, _)| block)
        .collect();
    assert!(asked.contains(&main[45]) && asked.len() > 1, "{asked:?}");
    assert_eq!(told(&mut orch.output_rx), (vec![], false));
}

/// Counts the lock writes and the questions for a block.
#[derive(Debug, Default)]
struct CountedLog {
    locks: Mutex<Vec<u64>>,
    asked: std::sync::atomic::AtomicUsize,
    here: std::sync::atomic::AtomicBool,
}

#[derive(Debug, Clone, Default)]
struct SharedLog(Arc<CountedLog>);

impl n42_consensus::VoteLogWriter for SharedLog {
    fn record_vote(&self, _view: u64) -> n42_consensus::error::ConsensusResult<()> {
        Ok(())
    }
    fn record_commit_vote(&self, _view: u64) -> n42_consensus::error::ConsensusResult<()> {
        Ok(())
    }
    fn record_timeout(&self, _view: u64) -> n42_consensus::error::ConsensusResult<()> {
        Ok(())
    }
    fn record_vote_floor(&self, _view: u64) -> n42_consensus::error::ConsensusResult<()> {
        Ok(())
    }
    fn record_lock(&self, qc: &QuorumCertificate) -> n42_consensus::error::ConsensusResult<()> {
        self.0.locks.lock().unwrap().push(qc.view);
        Ok(())
    }
    fn block_is_durable(&self, _block: B256) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.0.asked.fetch_add(1, Relaxed);
        self.0.here.load(Relaxed)
    }
}

/// Blocks up to `top` on the main chain.
fn longer(store: &Store, main: &mut Vec<B256>, top: usize) {
    while main.len() <= top {
        main.push(put(store, main[main.len() - 1], main.len() as u64, 0));
    }
}

/// Many commits wait above the lock; the lock on disk is each of them when it comes, and is
/// not written again when the lock follows. An event asks the execution layer for one block, and in a full
/// channel tries one place. With room they all go out in order, on one look at the
/// headers, however many they are.
#[test]
fn many_waiting_commits_cost_no_lock_write_and_one_look() {
    use std::sync::atomic::Ordering::Relaxed;
    for count in [150usize, 1000] {
        let (store, mut main, _) = chain_with_a_fork();
        longer(&store, &mut main, 45 + count);
        let dir = tempfile::tempdir().unwrap();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let links = Counted {
            links: links_of(&store),
            reads: reads.clone(),
        };
        let resolver = Arc::new(MarkerResolver::new(head(&main), links));
        let log = SharedLog::default();
        let (mut engine, tx, mut rx) = member_on(dir.path(), resolver, count, log.clone());
        let blocks = main[46..=45 + count].iter().copied();
        let commits: Vec<_> = (70..).zip(blocks).collect();
        for (view, block) in &commits {
            let found = qc(&engine, *view, *block, true);
            engine.offer_commit(&found);
        }
        let (top, block) = commits[count - 1];
        let views: Vec<u64> = commits.iter().map(|(view, _)| *view).collect();
        assert_eq!(*log.0.locks.lock().unwrap(), views);
        engine.enter_known_commit().unwrap();
        assert_eq!(engine.locked_qc().view, top);
        assert_eq!(*log.0.locks.lock().unwrap(), views);
        assert_eq!(engine.committed_head_missing_link(), Some((block, top)));
        told(&mut rx);

        log.0.asked.store(0, Relaxed);
        for _ in 0..10 {
            engine.commit_found_at_start();
        }
        assert_eq!(log.0.asked.load(Relaxed), 10);

        log.0.here.store(true, Relaxed);
        for _ in 0..count {
            tx.try_send(EngineOutput::ViewChanged { new_view: top + 1 })
                .unwrap();
        }
        let ((), lines) = ErrorLines::count("remained full", || engine.commit_found_at_start());
        assert_eq!(lines, 1);
        assert_eq!(told(&mut rx), (vec![], false));
        reads.store(0, Relaxed);
        engine.commit_found_at_start();
        assert!(reads.load(Relaxed) < 10, "{count}: {reads:?} header reads");
        assert_eq!(told(&mut rx), (commits, false));
        assert_eq!(*log.0.locks.lock().unwrap(), views);
    }
}

/// Many commits below the lock wait for one header, in the file of the waiting commits.
/// When it is here, that file is written a few times a turn, not once for each of them, and
/// the lock on disk stays.
#[test]
fn commits_placed_in_one_turn_write_the_file_once() {
    let writes = || crate::waiting_commits::WRITES.with(std::cell::Cell::get);
    for count in [50usize, 150] {
        let (store, mut main, _) = chain_with_a_fork();
        longer(&store, &mut main, 45 + count);
        let dir = tempfile::tempdir().unwrap();
        let flag = (dir.path()).join(crate::committed_head_resolver::DIVERGENCE_FLAG_FILE);
        let resolver =
            Arc::new(MarkerResolver::new(head(&main), links_of(&store)).with_divergence_flag(flag));
        let log = SharedLog::default();
        let (mut engine, _tx, _rx) = member_on(dir.path(), resolver.clone(), 256, log.clone());
        let lock = qc(&engine, 2000, main[45], false);
        engine.adopt_verified_qc(&lock).unwrap();
        let raw = store.lock().unwrap().remove(&main[46]).unwrap();
        for (view, block) in (70..).zip(&main[46..=45 + count]) {
            let found = qc(&engine, view, *block, true);
            engine.offer_commit(&found);
        }
        assert_eq!(resolver.committed_view(), Some(50));
        store.lock().unwrap().insert(main[46], raw);
        let locks = log.0.locks.lock().unwrap().clone();
        let before = writes();
        let top = 69 + count as u64;
        let mut turns = 0;
        while resolver.committed_view() != Some(top) {
            assert!(turns < 30, "{count}: {:?}", resolver.committed_view());
            std::thread::sleep(Duration::from_millis(110));
            engine.recheck_committed_head().unwrap();
            turns += 1;
        }
        assert_eq!(*log.0.locks.lock().unwrap(), locks, "{count}");
        let written = writes() - before;
        assert!(
            written <= 3 * turns,
            "{count}: {turns} turns, {written} writes"
        );
        assert_eq!(super::waiting_file::on_disk(dir.path()), vec![], "{count}");
    }
}

/// The files of a member with the committed head 43 (view 50) and the lock 45 (view 60).
fn stopped_at_the_lock(dir: &std::path::Path) {
    use n42_consensus::VoteLogWriter;
    let (_, main, _) = chain_with_a_fork();
    let (probe, _) = engine_at(1, dir.join("p.bin"), Arc::new(Unasked));
    let log = FileVoteLog::open(dir.join("vote_log.bin")).unwrap();
    log.record_vote(60).unwrap();
    let c = qc(&probe, 50, main[43], true);
    log.record_committed_head(&c).unwrap();
    let lock = qc(&probe, 60, main[45], false);
    log.record_lock_ext(&lock, None).unwrap();
}

/// The same for a commit above the lock or the view, in messages for later views, and in
/// ones that an abstaining member refuses.
#[test]
fn a_commit_above_the_lock_is_in_the_file_by_each_road() {
    for (road, view, height) in [
        ("future proposal", 62, 46),
        ("timeout that leads to the own view", 55, 44),
        ("late view cert", 61, 46),
        ("view report", 70, 46),
        ("future timeout", 70, 46),
        ("refused timeout", 70, 46),
        ("refused decide", 70, 46),
    ] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        stopped_at_the_lock(dir.path());
        store.lock().unwrap().remove(&main[height]).unwrap();
        let genesis = QuorumCertificate::genesis();
        let (mut orch, _lanes) = start_with(dir.path(), VIEW, genesis, || links_of(&store));
        let engine = &mut orch.engine;
        let found = qc(engine, view, main[height], true);
        let message = match road {
            "future proposal" => {
                let found = found.clone();
                Some(ConsensusMessage::Proposal(proposal(
                    engine, 65, main[47], found,
                )))
            }
            // This member leads view 66.
            "timeout that leads to the own view" => Some(timeout(engine, 65, found.clone())),
            "late view cert" => {
                let tc = tc(engine, VIEW - 1, found.clone());
                engine.process_view_cert_tc(tc).unwrap();
                None
            }
            "view report" => {
                engine.adopt_view_report_qc(&found).unwrap();
                None
            }
            "future timeout" => Some(timeout(engine, 72, found.clone())),
            "refused timeout" => {
                engine.allow_floor_from_reports();
                engine.abstain_without_vote_floor();
                let ConsensusMessage::Timeout(mut wrong) = timeout(engine, 62, found.clone())
                else {
                    unreachable!()
                };
                wrong.sender = 2;
                Some(ConsensusMessage::Timeout(wrong))
            }
            _ => {
                engine.allow_floor_from_reports();
                engine.abstain_without_vote_floor();
                Some(ConsensusMessage::Decide(Decide {
                    view,
                    block_hash: main[47],
                    commit_qc: found.clone(),
                    validator_changes_hash: B256::ZERO,
                }))
            }
        };
        if let Some(message) = message {
            let _ = engine.process_event(ConsensusEvent::Message(message));
        }
        let waits = super::waiting_file::on_disk(dir.path());
        assert!(waits.contains(&(view, main[height])), "{road}: {waits:?}");
    }
}

/// A commit whose header is away has no place yet: by each road it is in the file of the
/// waiting commits when the event ends. The node stops; the next start knows it from that
/// file alone and commits it when the header is here.
#[tokio::test]
async fn a_commit_without_a_place_is_in_the_file_by_each_road() {
    let roads = ROADS.iter().map(|(road, _)| *road);
    for road in roads.chain(["Decide", "stored header", "sync reply"]) {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        stopped_at_the_lock(dir.path());
        let (view, height) = match road {
            "Decide" | "sync reply" => (VIEW, 46),
            _ => (55, 44),
        };
        let found = qc(&probe, view, main[height], true);
        let raw = store.lock().unwrap().remove(&main[height]).unwrap();
        let genesis = QuorumCertificate::genesis;
        let carrying = || Carrying {
            links: links_of(&store),
            qcs: HashMap::from([(main[47], wire(found.clone()))]),
        };
        let (mut orch, lanes) = start_with(dir.path(), VIEW, genesis(), carrying);
        match road {
            "Decide" => commit(&mut orch.engine, VIEW, main[46]),
            "stored header" => import(&mut orch.engine, main[47], main[46]),
            // Only a member that does not know what it signed looks at one it did not ask for.
            "sync reply" => {
                orch.engine.allow_floor_from_reports();
                orch.engine.abstain_without_vote_floor();
                let block = n42_network::SyncBlock {
                    view,
                    block_hash: main[height],
                    commit_qc: found.clone(),
                    payload: vec![1],
                    validator_changes: None,
                };
                let response = n42_network::BlockSyncResponse {
                    blocks: vec![block],
                    peer_committed_view: view,
                    execution_lineage: Vec::new(),
                };
                orch.handle_sync_response(PeerId::random(), response).await;
            }
            _ => bring(&mut orch.engine, road, &main, &found),
        }
        let named = (view, main[height]);
        let waits = super::waiting_file::on_disk(dir.path());
        assert!(waits.contains(&named), "{road}: {waits:?}");
        assert_eq!(marker_on_disk(dir.path()), main[43], "{road}");
        let known = if road == "Decide" { VIEW } else { 50 };
        assert_eq!(orch.engine.last_committed_qc().view, known, "{road}");
        drop((orch, lanes));

        let (mut orch, _lanes) = start_with(dir.path(), VIEW, genesis(), || links_of(&store));
        orch.enter_start_view();
        let early = told(&mut orch.output_rx).0;
        assert!(!early.contains(&named), "{road}");
        store.lock().unwrap().insert(main[height], raw);
        std::thread::sleep(Duration::from_millis(110));
        orch.engine.recheck_committed_head().unwrap();
        assert!(told(&mut orch.output_rx).0.contains(&named), "{road}");
        assert_eq!(marker_on_disk(dir.path()), main[height], "{road}");
        assert_eq!(super::waiting_file::on_disk(dir.path()), vec![], "{road}");
    }
}
