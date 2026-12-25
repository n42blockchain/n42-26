//! Ruling 60, amendment 1: which verified commit ends the wait of a member that
//! knows none, and what the lock does with it, through the engine and the
//! service.

use super::*;
use crate::committed_head_resolver::DIVERGENCE_FLAG_FILE;
use n42_network::{CommitQcPayload, CommitQcRequest, Gov5CommitQcOutcome};
use n42_primitives::consensus::{PrepareQC, TimeoutCertificate};

/// Member `me` with a stored `lock` in `view`; no commit is known.
fn waiting_member(
    me: u8,
    view: u64,
    lock: QuorumCertificate,
    dir: &std::path::Path,
    store: &Store,
) -> (ConsensusService, Lanes, mpsc::Sender<NetworkEvent>) {
    let (output_tx, rx) = mpsc::channel(256);
    let log = dir.join(format!("vote_log_{me}.bin"));
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(me),
        test_key(me),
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
        Arc::new(FileVoteLog::open(log).unwrap()),
    );
    engine.enable_h2_v4_signing(identity());
    engine.set_committed_head_resolver(Arc::new(
        MarkerResolver::new(Marker::Unavailable, links_of(store))
            .with_reseed(identity(), vset())
            .with_divergence_flag(dir.join(DIVERGENCE_FLAG_FILE)),
    ));
    participant(engine, rx)
}

/// The peers asked for their highest CommitQC.
fn commit_asked(commands: &mut mpsc::Receiver<NetworkCommand>) -> Vec<PeerId> {
    std::iter::from_fn(|| commands.try_recv().ok())
        .filter_map(|command| match command {
            NetworkCommand::RequestGov5CommitQc { peer, number, hash } => {
                assert_eq!((number, hash), (0, B256::ZERO));
                Some(peer)
            }
            _ => None,
        })
        .collect()
}

async fn answer(orch: &mut ConsensusService, source: PeerId, qc: QuorumCertificate) {
    let payload = CommitQcPayload {
        qc_wire: n42_network::h2_wire::encode_h2_qc(&wire(qc)).unwrap(),
        headers: Vec::new(),
    };
    orch.handle_network_event(NetworkEvent::Gov5CommitQcResponse {
        source,
        request: CommitQcRequest {
            number: 0,
            hash: B256::ZERO,
        },
        outcome: Gov5CommitQcOutcome::Found(payload),
    })
    .await;
}

/// No commit is known: the first peer is asked at once, and again while the
/// answer is missing. An old commit ends the wait when it is above the lock (a)
/// or the lock's block stands on it (b); one on another chain is the alarm.
#[tokio::test]
async fn a_peers_old_commit_ends_the_wait_or_gives_the_alarm() {
    enum End {
        Votes,
        Alarm,
        Waits,
    }
    let (store, main, fork44) = chain_with_a_fork();
    let (probe, _) = engine_at(
        1,
        tempfile::tempdir().unwrap().path().join("p.bin"),
        Arc::new(Unasked),
    );
    let raw = store.lock().unwrap()[&main[43]].clone();
    for (name, commit, lock_view, end) in [
        ("(a)", qc(&probe, 58, main[45], true), 50, End::Votes),
        ("(b)", qc(&probe, 58, main[42], true), 59, End::Votes),
        ("fork", qc(&probe, 58, fork44, true), 59, End::Alarm),
        ("one view", qc(&probe, 59, fork44, true), 59, End::Alarm),
        ("gap", qc(&probe, 58, main[42], true), 59, End::Waits),
    ] {
        let dir = tempfile::tempdir().unwrap();
        if matches!(end, End::Waits) {
            store.lock().unwrap().remove(&main[43]);
        }
        let lock = qc(&probe, lock_view, main[45], false);
        let (mut orch, (mut commands, mut priority), _events) =
            waiting_member(ME, 60, lock, dir.path(), &store);
        let peer = PeerId::random();
        orch.handle_network_event(NetworkEvent::PeerConnected(peer))
            .await;
        assert_eq!(commit_asked(&mut commands), vec![peer], "{name}");
        orch.ask_for_commit();
        assert_eq!(commit_asked(&mut commands), vec![], "{name}: not yet again");
        *orch.commit_asked.get_mut(&peer).unwrap() -= Duration::from_secs(3);
        orch.ask_for_commit();
        assert_eq!(commit_asked(&mut commands), vec![peer], "{name}: again");

        let justify = qc(&probe, 59, main[45], false);
        propose(&mut orch.engine, 60, main[46], main[45], justify);
        assert!(round1_votes(&mut orch.output_rx).is_empty(), "{name}");
        assert!(orch.engine.committed_head_holding());
        answer(&mut orch, peer, commit).await;
        orch.engine.recheck_committed_head().unwrap();
        let votes = round1_votes(&mut orch.output_rx);
        let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
        match end {
            End::Votes => {
                assert_eq!(votes, vec![(60, main[46])], "{name}");
                assert!(!orch.engine.wants_commit());
                orch.ask_for_commit();
                assert_eq!(commit_asked(&mut commands), vec![], "{name}: known");
            }
            End::Alarm => {
                assert!(votes.is_empty(), "{name}");
                assert!(flag.exists(), "{name}");
            }
            End::Waits => {
                assert!(votes.is_empty(), "{name}");
                assert!(!flag.exists());
                let _ = asked(&mut priority);
                orch.h2_v4_fetch_requested_at.clear();
                orch.fetch_committed_head_gap();
                assert_eq!(asked(&mut priority), vec![main[43]], "{name}: asked for");
                store.lock().unwrap().insert(main[43], raw.clone());
                orch.engine.recheck_committed_head().unwrap();
                assert_eq!(
                    round1_votes(&mut orch.output_rx),
                    vec![(60, main[46])],
                    "{name}"
                );
            }
        }
    }
}

/// A resolver that knows `commit`, which the engine has not entered yet.
fn knows(commit: QuorumCertificate, store: &Store) -> Arc<dyn CommittedHeadResolver> {
    let resolver = MarkerResolver::new(Marker::Unavailable, links_of(store));
    Arc::new(resolver.with_start(Some(commit), None))
}

/// A commit that is known and not entered yet raises every collected floor, also
/// the one of a second round: the end needs a commit above it.
#[tokio::test]
async fn a_known_commit_raises_the_floor_of_each_round() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let lock = qc(&probe, 59, main[45], false);
    let (mut orch, _lanes, _events) = waiting_member(ME, 60, lock, dir.path(), &store);
    let engine = &mut orch.engine;
    engine.set_committed_head_resolver(knows(qc(&probe, 90, main[47], true), &store));
    engine.wait_for_arrived_messages();
    engine.allow_floor_from_reports();
    engine.abstain_without_vote_floor();
    for block in 46..=48 {
        import(engine, main[block], main[block - 1]);
    }
    for _ in 0..2 {
        engine.allow_floor_from_reports();
        assert_eq!(engine.adopt_view_report_floor(72).unwrap(), Some(91));
        commit(engine, 73, main[46]);
        assert!(!engine.abstention_end_due());
        engine.give_up_collected_floor();
    }
    engine.allow_floor_from_reports();
    assert_eq!(engine.adopt_view_report_floor(72).unwrap(), Some(91));
    commit(engine, 95, main[48]);
    assert!(engine.abstention_end_due());
    assert!(engine.end_abstention());
    assert_eq!(engine.vote_floor(), 96);
}

/// A member that abstains takes a commit by each of the ways here. None ends the
/// abstention by itself: the end waits for the messages that had arrived, and the
/// floor covers the highest commit known here, also one that is not entered yet.
#[tokio::test]
async fn a_commit_by_any_way_ends_the_abstention_only_after_the_marks() {
    let (store, main, _) = chain_with_a_fork();
    let probe_dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, probe_dir.path().join("p.bin"), Arc::new(Unasked));
    let commit = qc(&probe, 73, main[46], true);
    let ways = [("answer", 74), ("stale decide", 90), ("known", 91)];
    for ((way, floor), second_round) in ways.into_iter().flat_map(|way| [(way, false), (way, true)])
    {
        let dir = tempfile::tempdir().unwrap();
        let lock = qc(&probe, 59, main[45], false);
        let (mut orch, (_commands, mut priority), _events) =
            waiting_member(ME, 60, lock, dir.path(), &store);
        orch.engine.wait_for_arrived_messages();
        orch.engine.allow_floor_from_reports();
        orch.engine.abstain_without_vote_floor();
        orch.engine.allow_floor_from_reports();
        assert_eq!(orch.engine.adopt_view_report_floor(72).unwrap(), Some(72));
        import(&mut orch.engine, main[46], main[45]);
        if second_round {
            orch.engine.give_up_collected_floor();
            orch.engine.allow_floor_from_reports();
            assert_eq!(orch.engine.adopt_view_report_floor(72).unwrap(), Some(72));
        }
        if way == "known" {
            let high = qc(&probe, 90, main[47], true);
            orch.engine.set_committed_head_resolver(knows(high, &store));
        }
        if way == "stale decide" {
            let above = qc(&probe, 89, main[46], false);
            orch.engine.adopt_verified_qc(&above).unwrap();
            assert_eq!(orch.engine.current_view(), 90);
            assert!(!orch.engine.abstention_end_due());
            let decide = n42_primitives::consensus::Decide {
                view: 73,
                block_hash: main[46],
                commit_qc: commit.clone(),
                validator_changes_hash: B256::ZERO,
            };
            let _ = orch
                .engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(decide)));
        } else {
            answer(&mut orch, PeerId::random(), commit.clone()).await;
        }
        orch.engine.recheck_committed_head().unwrap();
        assert!(orch.engine.is_abstaining(), "{way}");
        assert!(orch.engine.abstention_end_due(), "{way}");
        orch.drive_abstention_end();
        let ticket = std::iter::from_fn(|| priority.try_recv().ok())
            .find_map(|command| match command {
                NetworkCommand::MarkArrivals { ticket } => Some(ticket),
                _ => None,
            })
            .expect("the marks are asked for");
        for data in [false, true] {
            assert!(orch.engine.is_abstaining(), "{way}");
            orch.note_arrivals_handed_up(ticket, data, true, true);
            orch.drive_abstention_end();
        }
        assert!(!orch.engine.is_abstaining(), "{way}");
        assert_eq!(orch.engine.vote_floor(), floor, "{way}");
        // The highest commit known here is on disk.
        let on_disk = if way == "known" { 90 } else { 73 };
        assert_eq!(lock_on_disk(dir.path()).map(|lock| lock.0), Some(on_disk));
    }
}

/// The marker file cannot be read. A Decide for a block without a header here leaves that
/// file and the lock file as they are; once the headers place it the marker is written.
#[test]
fn an_unplaced_commit_leaves_an_unreadable_marker_file_alone() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("vote_log.bin");
    let file = crate::persistence::committed_head_path(&log);
    std::fs::write(&file, b"N42C junk").unwrap();
    let lock = QuorumCertificate::genesis();
    let resolver =
        MarkerResolver::new(Marker::Unavailable, links_of(&store)).with_reseed(identity(), vset());
    let (mut engine, _rx) = engine_locked_at(60, lock, log, Arc::new(resolver));
    let raw = store.lock().unwrap().remove(&main[45]).unwrap();
    for (view, number) in [(60, 45), (61, 46)] {
        commit(&mut engine, view, main[number]);
        engine.recheck_committed_head().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"N42C junk");
    }
    assert_eq!(lock_on_disk(dir.path()), None);
    store.lock().unwrap().insert(main[45], raw);
    engine.recheck_committed_head().unwrap();
    assert_eq!(super::evidence::marker_on_disk(dir.path()), main[46]);
    assert!(!engine.committed_head_diverged());
}

/// Three of seven start together and know no commit; the other four are no
/// quorum. A peer's old commit lets the three go on, with their stored locks
/// above it, and seven votes certify the next block.
#[tokio::test]
async fn three_of_seven_that_start_together_go_on() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let lock = qc(&probe, 59, main[45], false);
    let mut voted = 4;
    for me in [2, 4, 5] {
        let (mut orch, (mut commands, _priority), _events) =
            waiting_member(me, 60, lock.clone(), dir.path(), &store);
        let peer = PeerId::random();
        orch.handle_network_event(NetworkEvent::PeerConnected(peer))
            .await;
        propose(&mut orch.engine, 60, main[46], main[45], lock.clone());
        assert!(round1_votes(&mut orch.output_rx).is_empty());
        assert_eq!(commit_asked(&mut commands), vec![peer]);
        answer(&mut orch, peer, qc(&probe, 58, main[44], true)).await;
        orch.engine.recheck_committed_head().unwrap();
        voted += round1_votes(&mut orch.output_rx).len();
    }
    assert!(voted >= vset().quorum_size(), "{voted}");
}

/// A verified commit above the lock is the lock at once, and on disk before the
/// next commit vote; one above the view moves the member there first.
#[test]
fn a_known_commit_above_the_lock_is_taken_as_the_lock() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    for (view, entered) in [(70, 70), (55, 61)] {
        let c = qc(&probe, 60, main[45], true);
        let marker = Marker::Committed {
            hash: main[45],
            view: 60,
        };
        let resolver = Arc::new(
            MarkerResolver::new(marker, links_of(&store)).with_start(Some(c), Some(main[45])),
        );
        let old = qc(&probe, 50, main[42], false);
        let log = dir.path().join(format!("{view}")).join("vote_log.bin");
        std::fs::create_dir(log.parent().unwrap()).unwrap();
        let (mut engine, mut rx) = engine_locked_at(view, old, log.clone(), resolver);
        if view < 60 {
            assert_eq!(
                engine.committed_head_verdict(main[46]).label(),
                "pending_commit"
            );
        }
        engine.enter_known_commit().unwrap();
        assert_eq!(engine.current_view(), entered);
        assert_eq!(engine.locked_qc().view, 60);
        // A proposal whose justify is below it gets no vote.
        let below = qc(&probe, 50, main[42], false);
        let message = proposal(&engine, entered, main[43], below);
        let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)));
        import(&mut engine, main[43], main[42]);
        assert!(round1_votes(&mut rx).is_empty());
        let certificate = PrepareQC {
            view: entered,
            block_hash: main[46],
            qc: qc(&engine, entered, main[46], false),
        };
        import(&mut engine, main[46], main[45]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                certificate,
            )))
            .unwrap();
        assert_eq!(
            lock_on_disk(log.parent().unwrap()),
            Some((entered, main[46]))
        );
    }
}

pub(super) fn commit_votes(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<u64> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|output| match output {
            EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(vote)) => Some(vote.view),
            _ => None,
        })
        .collect()
}

pub(super) fn certify(engine: &mut ConsensusEngine, view: u64, block: B256) {
    let certificate = PrepareQC {
        view,
        block_hash: block,
        qc: qc(engine, view, block, false),
    };
    let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
        certificate,
    )));
}

/// The lock names block A in this view, in memory or on disk, and a verified
/// PrepareQC of the view names B: no commit vote, the alarm, the file as it was.
#[test]
fn a_second_certificate_of_the_locks_view_gets_no_commit_vote() {
    use n42_consensus::VoteLogWriter;
    for (in_memory, on_disk) in [(true, false), (true, true), (false, true)] {
        let (store, main, fork44) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let a = qc(&probe, 60, main[44], false);
        if on_disk {
            FileVoteLog::open(log.clone())
                .unwrap()
                .record_lock(&a)
                .unwrap();
        }
        let marker = Marker::Committed {
            hash: main[43],
            view: 50,
        };
        let resolver = Arc::new(
            MarkerResolver::new(marker, links_of(&store))
                .with_divergence_flag(dir.path().join(DIVERGENCE_FLAG_FILE)),
        );
        let lock = if in_memory {
            a
        } else {
            QuorumCertificate::genesis()
        };
        let (mut engine, mut rx) = engine_locked_at(60, lock, log.clone(), resolver.clone());
        import(&mut engine, fork44, main[43]);
        certify(&mut engine, 60, fork44);
        assert_eq!(commit_votes(&mut rx), Vec::<u64>::new());
        let expected = on_disk.then_some((60, main[44]));
        assert_eq!(lock_on_disk(dir.path()), expected);
        assert_eq!(resolver.diverged(), in_memory);
    }
}

/// The lock cannot be written: no commit vote leaves, now or when the
/// certificate comes again; once it can, the vote goes.
#[test]
fn a_failing_lock_write_lets_no_commit_vote_out() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let marker = Marker::Committed {
        hash: main[43],
        view: 50,
    };
    let resolver = Arc::new(MarkerResolver::new(marker, links_of(&store)));
    let (mut engine, mut rx) = engine_at(60, dir.path().join("vote_log.bin"), resolver);
    let blocker = dir.path().join("locked_qc.bin.tmp");
    std::fs::create_dir(&blocker).unwrap();
    import(&mut engine, main[44], main[43]);
    for _ in 0..2 {
        certify(&mut engine, 60, main[44]);
        assert_eq!(commit_votes(&mut rx), Vec::<u64>::new());
    }
    assert_eq!(lock_on_disk(dir.path()), None);
    std::fs::remove_dir(&blocker).unwrap();
    certify(&mut engine, 60, main[44]);
    assert_eq!(commit_votes(&mut rx), vec![60]);
    assert_eq!(lock_on_disk(dir.path()), Some((60, main[44])));
}

/// The block journal beside `log`; the execution layer holds `chain`.
pub(super) fn blocks_beside(
    log: &std::path::Path,
    chain: &[B256],
) -> Arc<crate::block_journal::BlockJournal> {
    let path = log.with_file_name("blocks.journal");
    let (journal, _) = crate::block_journal::BlockJournal::open(path).unwrap();
    let persisted = crate::block_journal::tests::FixedPersisted(Mutex::new(chain.to_vec()));
    journal.set_persisted_chain(Arc::new(persisted));
    Arc::new(journal)
}

/// This member on the files beside `log`, in the order of main.rs; the snapshot
/// is the one of view 1.
fn from_files<L: ChainView + EmbeddedQcs + Send + Sync + 'static>(
    log: &std::path::Path,
    chain: &[B256],
    links: impl Fn() -> L,
) -> (
    ConsensusService,
    Lanes,
    Arc<MarkerResolver<L>>,
    Arc<crate::block_journal::BlockJournal>,
) {
    use crate::persistence as p;
    let journal_state = p::classify_journal(log).unwrap();
    let journal = blocks_beside(log, chain);
    let record = p::load_vote_log(log).unwrap();
    let durable = p::load_durable_lock(log).unwrap();
    let lock = p::restart_lock(
        QuorumCertificate::genesis(),
        durable,
        record.last_commit_voted_view,
    )
    .unwrap();
    let inputs = SeedInputs {
        marker: p::load_committed_head(log).unwrap().map(Ok),
        lock: Some(lock.clone()).filter(|qc| qc.view > 0),
        head: chain.last().copied(),
        chain_has_blocks: chain.len() > 1,
        ..Default::default()
    };
    let seed = seed_marker(&inputs, &links(), identity(), &vset());
    let untold = seed.untold(&inputs);
    let resolver = Arc::new(
        MarkerResolver::new(seed.marker, links())
            .with_reseed(identity(), vset())
            .with_untold_commit(untold)
            .with_start(seed.commit, inputs.head)
            .with_seed_sources(seed.others),
    );
    let (output_tx, rx) = mpsc::channel(256);
    let writer = FileVoteLog::open(log.to_path_buf())
        .unwrap()
        .with_block_journal(Arc::clone(&journal));
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(ME),
        test_key(ME),
        EpochManager::new(vset()),
        60_000,
        120_000,
        output_tx,
        1,
        lock,
        QuorumCertificate::genesis(),
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        Arc::new(writer),
    );
    engine.enable_h2_v4_signing(identity());
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    engine.set_committed_head_resolver(resolver.clone());
    crate::view_entry::restore_view_entry(&mut engine, log, journal_state);
    engine.restore_restart_view().unwrap();
    let (orch, lanes, _) = participant(engine, rx);
    (orch, lanes, resolver, journal)
}

fn stage(journal: &crate::block_journal::BlockJournal, main: &[B256], number: usize, view: u64) {
    let data =
        crate::block_journal::tests::execution(main[number - 1], main[number], number as u64, 1);
    journal.stage_execution(main[number], view, number as u64, &data);
}

/// Checks again, as the tick does, until `done`.
async fn recheck_until(engine: &mut ConsensusEngine, done: impl Fn() -> bool) {
    let end = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        engine.recheck_committed_head().unwrap();
        if done() {
            return;
        }
        assert!(tokio::time::Instant::now() < end, "not within 30 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The member votes for block 1, which commits, learns block 40's commit of view
/// 200, whose links are missing, and enters view 206 by a certificate of block 45,
/// which it does not hold. It stops, and the lock file names the commit. With an older
/// lock file no file does, and the certificate is in the entry record only. The next start
/// asks for block 45 at once and knows the commit again from a header or from a peer.
#[tokio::test]
async fn a_waiting_commit_is_known_again_from_the_headers_or_a_peer() {
    use n42_consensus::VoteLogWriter;
    for by_a_header in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let x = qc(&probe, 200, main[40], true);
        let links = || Carrying {
            links: links_of(&store),
            qcs: HashMap::from([(main[41], wire(x.clone()))]),
        };
        let away: Vec<_> = (2..=45)
            .map(|n| (n, store.lock().unwrap().remove(&main[n]).unwrap()))
            .collect();
        {
            let (mut orch, _lanes, resolver, journal) = from_files(&log, &main[..1], links);
            stage(&journal, &main, 1, 1);
            import(&mut orch.engine, main[1], main[0]);
            certify(&mut orch.engine, 1, main[1]);
            assert_eq!(commit_votes(&mut orch.output_rx), vec![1]);
            commit(&mut orch.engine, 1, main[1]);
            orch.engine.offer_commit(&x);
            assert_eq!(resolver.pending(), vec![(200, main[40])]);
            let entry = qc(&probe, 205, main[45], false);
            orch.engine.adopt_verified_qc(&entry).unwrap();
            assert_eq!(orch.engine.current_view(), 206);
        }
        assert_eq!(lock_on_disk(dir.path()), Some((200, main[40])));
        std::fs::remove_file(dir.path().join("locked_qc.bin")).unwrap();
        FileVoteLog::open(log.clone())
            .unwrap()
            .record_lock(&qc(&probe, 1, main[1], true))
            .unwrap();

        let (mut orch, (_commands, mut priority), resolver, _) =
            from_files(&log, &main[..=1], links);
        assert_eq!(orch.engine.current_view(), 206);
        assert!(orch.engine.withholds_certificate());
        assert_eq!(resolver.known_commit().map(|qc| qc.view), Some(1));
        orch.handle_network_event(NetworkEvent::PeerConnected(PeerId::random()))
            .await;
        assert!(
            asked(&mut priority).contains(&main[45]),
            "asked for at once"
        );
        if by_a_header {
            for (number, raw) in away {
                store.lock().unwrap().insert(main[number], raw);
                import(&mut orch.engine, main[number], main[number - 1]);
                if number == 41 {
                    // The headers are looked at once a second.
                    let known = || resolver.known_commit() == Some(x.clone());
                    recheck_until(&mut orch.engine, known).await;
                }
            }
        } else {
            orch.engine.offer_commit(&x);
            assert_eq!(resolver.known_commit(), Some(x.clone()));
            for (number, raw) in away {
                store.lock().unwrap().insert(main[number], raw);
            }
            orch.engine.recheck_committed_head().unwrap();
        }
        let placed = || resolver.committed_view() == Some(200);
        recheck_until(&mut orch.engine, placed).await;
        assert!(orch.engine.locked_qc().view >= 200);
        let _ = round1_votes(&mut orch.output_rx);
        let justify = qc(&probe, 205, main[45], false);
        propose(&mut orch.engine, 206, main[46], main[45], justify);
        assert_eq!(round1_votes(&mut orch.output_rx), vec![(206, main[46])]);
    }
}

/// The member commit-votes for block 40 in view 200 and then enters view 206 by a
/// certificate of block 45, which it does not hold. The lock file still names view
/// 200 and so does the lock of the next start: a fork at height 4 gets no vote,
/// before and after block 45 comes.
#[tokio::test]
async fn the_lock_of_the_last_commit_vote_outlives_a_certificate_without_its_block() {
    let (store, main, _) = chain_with_a_fork();
    let fork4 = put(&store, main[3], 4, 9);
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("vote_log.bin");
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let links = || links_of(&store);
    let away: Vec<_> = (41..=45)
        .map(|n| (n, store.lock().unwrap().remove(&main[n]).unwrap()))
        .collect();
    {
        let (mut orch, _lanes, _, journal) = from_files(&log, &main[..40], links);
        commit(&mut orch.engine, 1, main[1]);
        orch.engine
            .adopt_verified_qc(&qc(&probe, 199, main[39], false))
            .unwrap();
        stage(&journal, &main, 40, 200);
        import(&mut orch.engine, main[40], main[39]);
        certify(&mut orch.engine, 200, main[40]);
        assert_eq!(commit_votes(&mut orch.output_rx), vec![200]);
        orch.engine
            .adopt_verified_qc(&qc(&probe, 205, main[45], false))
            .unwrap();
        assert_eq!(orch.engine.current_view(), 206);
        assert_eq!(orch.engine.locked_qc().view, 205);
    }
    assert_eq!(lock_on_disk(dir.path()), Some((200, main[40])));

    let (mut orch, _lanes, _, journal) = from_files(&log, &main[..40], links);
    assert_eq!(orch.engine.current_view(), 206);
    assert_eq!(orch.engine.locked_qc().view, 200);
    let fork = |orch: &mut ConsensusService, view: u64| {
        let old = qc(&probe, 3, main[3], false);
        let message = proposal(&orch.engine, view, fork4, old);
        let message = ConsensusMessage::Proposal(message);
        let _ = orch.engine.process_event(ConsensusEvent::Message(message));
        import(&mut orch.engine, fork4, main[3]);
        round1_votes(&mut orch.output_rx)
    };
    assert_eq!(fork(&mut orch, 206), vec![], "before the block");
    for (number, raw) in away {
        store.lock().unwrap().insert(main[number], raw);
        stage(&journal, &main, number, 205);
        import(&mut orch.engine, main[number], main[number - 1]);
    }
    let next = tc(&probe, 206, QuorumCertificate::genesis());
    orch.engine.process_view_cert_tc(next).unwrap();
    assert_eq!(orch.engine.locked_qc().view, 205);
    assert_eq!(fork(&mut orch, 207), vec![], "after the block");
}

/// TC(`view`) by members 0, 1, 2, 4 and 5.
pub(super) fn tc(
    engine: &ConsensusEngine,
    view: u64,
    high_qc: QuorumCertificate,
) -> TimeoutCertificate {
    let profile = engine.signing_profile();
    let message = profile.timeout_message(view);
    let members = [0u8, 1, 2, 4, 5];
    let signatures: Vec<_> = members
        .iter()
        .map(|i| profile.sign(&test_key(*i), &message))
        .collect();
    TimeoutCertificate {
        view,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(
            &signatures.iter().collect::<Vec<_>>(),
        )
        .unwrap(),
        signers: (0..N).map(|i| members.contains(&i)).collect(),
        high_qc,
    }
}

/// C is block 43, the lock block 45 in view 60. A commit between them that comes
/// in a Timeout of this view or an earlier one, in a late proposal, in a TC or in a
/// late Decide is placed; on another chain it is the alarm, and so is one in the
/// lock's view for a block nobody has here.
#[test]
fn a_commit_below_the_lock_counts_by_whatever_message_it_comes() {
    use n42_primitives::consensus::TimeoutMessage;
    for road in ["timeout", "late timeout", "late proposal", "tc", "decide"] {
        for (found_in, fork) in [(55, false), (55, true), (60, true)] {
            let (store, main, fork44) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            let marker = Marker::Committed {
                hash: main[43],
                view: 50,
            };
            let resolver = Arc::new(MarkerResolver::new(marker, links_of(&store)));
            let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
            let lock = qc(&probe, 60, main[45], false);
            let log = dir.path().join("vote_log.bin");
            let (mut engine, _rx) = engine_locked_at(63, lock, log, resolver.clone());
            let block = match (found_in, fork) {
                (60, _) => B256::repeat_byte(0x77),
                (_, true) => fork44,
                (_, false) => main[44],
            };
            let found = qc(&probe, found_in, block, true);
            let profile = engine.signing_profile();
            match road {
                "late proposal" => {
                    let message = proposal(&engine, 61, main[45], found.clone());
                    let _ = engine.process_event(ConsensusEvent::Message(
                        ConsensusMessage::Proposal(message),
                    ));
                }
                "tc" => {
                    let _ = engine.process_view_cert_tc(tc(&engine, 61, found.clone()));
                }
                "decide" => commit(&mut engine, found_in, block),
                _ => {
                    let view = if road == "timeout" { 63 } else { 62 };
                    let timeout = TimeoutMessage {
                        view,
                        sender: 1,
                        signature: profile.sign(&test_key(1), &profile.timeout_message(view)),
                        high_qc: found.clone(),
                    };
                    let _ = engine
                        .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)));
                }
            }
            engine.recheck_committed_head().unwrap();
            assert_eq!(resolver.diverged(), fork, "{road} {found_in}");
            let c = if fork { 50 } else { 55 };
            if !fork {
                assert_eq!(resolver.committed_view(), Some(c), "{road}");
            }
        }
    }
}

/// C is block 43 and block 44 is the lock of view 60. A Decide of view 60 names a
/// block nobody has here: the alarm, and the child of block 44 gets no vote.
#[test]
fn a_decide_in_the_locks_view_for_an_unknown_block_stops_the_votes() {
    for fork in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let marker = Marker::Committed {
            hash: main[43],
            view: 50,
        };
        let resolver = Arc::new(MarkerResolver::new(marker, links_of(&store)));
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let lock = qc(&probe, 60, main[44], false);
        let log = dir.path().join("vote_log.bin");
        let (mut engine, mut rx) = engine_locked_at(60, lock.clone(), log, resolver.clone());
        let decided = if fork {
            B256::repeat_byte(0x77)
        } else {
            main[44]
        };
        commit(&mut engine, 60, decided);
        assert_eq!(resolver.diverged(), fork);
        propose(&mut engine, 61, main[45], main[44], lock);
        let votes = if fork { vec![] } else { vec![(61, main[45])] };
        assert_eq!(round1_votes(&mut rx), votes);
    }
}

/// A Decide of a block at hand becomes C in the same event: it is not told as a
/// waiting commit. One without its header is, once, until the header is here.
#[test]
fn only_a_commit_that_waits_is_told_as_waiting() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    // The commits told since the last call, and the gauge.
    let told = || {
        let mut told = (0, None);
        for (key, _, _, value) in snapshotter.snapshot().into_vec() {
            match (key.key().name(), value) {
                ("n42_committed_head_waiting_commits_total", DebugValue::Counter(n)) => told.0 = n,
                ("n42_committed_head_pending_commits", DebugValue::Gauge(n)) => {
                    told.1 = Some(n.into_inner());
                }
                _ => {}
            }
        }
        told
    };
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let marker = Marker::Committed {
        hash: main[43],
        view: 50,
    };
    let resolver = Arc::new(MarkerResolver::new(marker, links_of(&store)));
    let log = dir.path().join("vote_log.bin");
    let (mut engine, _rx) = engine_at(60, log, resolver.clone());
    commit(&mut engine, 60, main[44]);
    assert_eq!(resolver.committed_view(), Some(60));
    assert_eq!(told(), (0, Some(0.0)));
    let raw = store.lock().unwrap().remove(&main[45]).unwrap();
    commit(&mut engine, 61, main[45]);
    engine.recheck_committed_head().unwrap();
    assert_eq!(resolver.committed_view(), Some(60));
    assert_eq!(told(), (1, Some(1.0)));
    store.lock().unwrap().insert(main[45], raw);
    engine.recheck_committed_head().unwrap();
    assert_eq!(resolver.committed_view(), Some(61));
    assert_eq!(told(), (0, Some(0.0)));
}

/// Nothing is committed yet and a Decide names block 3, whose header is not here. It has no
/// place on genesis: no marker file, but the lock file, and the next start knows it.
#[tokio::test]
async fn a_first_commit_without_its_header_is_known_after_a_restart() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("vote_log.bin");
    let raw = store.lock().unwrap().remove(&main[3]).unwrap();
    let links = || links_of(&store);
    {
        let (mut orch, _lanes, resolver, _journal) = from_files(&log, &main[..1], links);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 3, main[3]);
        assert_eq!(resolver.marker(), genesis());
    }
    assert_eq!(crate::persistence::load_committed_head(&log).unwrap(), None);
    assert_eq!(lock_on_disk(dir.path()), Some((3, main[3])));

    let (mut orch, _lanes, resolver, _journal) = from_files(&log, &main[..1], links);
    assert_eq!(resolver.marker(), genesis());
    assert_eq!(resolver.pending(), vec![(3, main[3])]);
    store.lock().unwrap().insert(main[3], raw);
    recheck_until(&mut orch.engine, || {
        resolver.known_commit().is_some() && resolver.committed_view() == Some(3)
    })
    .await;
}
