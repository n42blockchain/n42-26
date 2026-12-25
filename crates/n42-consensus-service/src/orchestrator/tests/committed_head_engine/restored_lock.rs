//! The lock a start reads: whether its signature verifies, and whether its chain is
//! the committed head's, at or below the persisted view too.

use super::evidence::marker_on_disk;
use super::*;
use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, load_divergence_flag};
use crate::persistence as p;
use n42_consensus::VoteLogWriter;

/// The ERROR lines written on this thread.
#[derive(Clone, Default)]
pub(in crate::orchestrator) struct ErrorLines(Arc<Mutex<Vec<String>>>);

impl ErrorLines {
    /// How many of the lines `run` writes hold `text`.
    pub(in crate::orchestrator) fn count<T>(text: &str, run: impl FnOnce() -> T) -> (T, usize) {
        let (lines, _listens) = Self::listen();
        (run(), lines.with(text))
    }

    /// Listens on this thread as long as the guard lives.
    pub(super) fn listen() -> (Self, tracing::subscriber::DefaultGuard) {
        // With one dispatcher alive, a call site first reached on another test's thread
        // would be off for all of them.
        static ALIVE: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
        ALIVE.get_or_init(|| [(); 2].map(|()| tracing::Dispatch::new(Self::default())));
        let lines = Self::default();
        let guard = tracing::subscriber::set_default(lines.clone());
        (lines, guard)
    }

    pub(super) fn with(&self, text: &str) -> usize {
        let held = self.0.lock().unwrap();
        held.iter().filter(|line| line.contains(text)).count()
    }
}

impl tracing::field::Visit for ErrorLines {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let line = format!("{}={value:?}", field.name());
        self.0.lock().unwrap().push(line);
    }
}

impl tracing::Subscriber for ErrorLines {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::ERROR
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// This member started from the files in `dir`, as bin/n42-node does it, in `view`.
pub(super) fn start(dir: &std::path::Path, view: u64, store: &Store) -> (ConsensusService, Lanes) {
    start_on(dir, view, || links_of(store))
}

/// [`start`] on other headers.
pub(super) fn start_on<L: ChainView + EmbeddedQcs + Send + Sync + 'static>(
    dir: &std::path::Path,
    view: u64,
    links: impl Fn() -> L,
) -> (ConsensusService, Lanes) {
    start_with(dir, view, QuorumCertificate::genesis(), links)
}

/// [`start_on`] with `last_commit` in the snapshot.
pub(super) fn start_with<L: ChainView + EmbeddedQcs + Send + Sync + 'static>(
    dir: &std::path::Path,
    view: u64,
    last_commit: QuorumCertificate,
    links: impl Fn() -> L,
) -> (ConsensusService, Lanes) {
    start_having(dir, view, last_commit, links, None)
}

/// [`start_with`] with a block journal beside an execution layer that holds `chain`;
/// without one every block counts as here.
pub(super) fn start_having<L: ChainView + EmbeddedQcs + Send + Sync + 'static>(
    dir: &std::path::Path,
    view: u64,
    last_commit: QuorumCertificate,
    links: impl Fn() -> L,
    chain: Option<&[B256]>,
) -> (ConsensusService, Lanes) {
    let log = dir.join("vote_log.bin");
    let flag = dir.join(DIVERGENCE_FLAG_FILE);
    let journal = p::classify_journal(&log).unwrap();
    let record = p::load_vote_log(&log).unwrap_or_default();
    let lock = p::restart_lock(
        QuorumCertificate::genesis(),
        p::load_durable_lock(&log).unwrap(),
        record.last_commit_voted_view,
    )
    .unwrap();
    let waiting = crate::waiting_commits::waiting_commits_at_start(&log);
    let inputs = SeedInputs {
        marker: p::load_committed_head(&log)
            .map_err(|error| error.to_string())
            .transpose(),
        snapshot_commit: Some(last_commit.clone()).filter(|qc| qc.view > 0),
        lock: Some(lock.clone()).filter(|qc| qc.view > 0),
        waiting: waiting.commits,
        chain_has_blocks: true,
        ..Default::default()
    };
    let seed = seed_marker(&inputs, &links(), identity(), &vset());
    let marker = load_divergence_flag(&flag)
        .unwrap()
        .map_or(seed.marker, |(marker, _)| marker);
    let untold = seed.untold(&inputs);
    let resolver = MarkerResolver::new(marker, links())
        .with_untold_commit(untold)
        .with_reseed(identity(), vset())
        .with_divergence_flag(flag)
        .with_unread_waiting_file(waiting.unread)
        .with_start(seed.commit, None)
        .with_seed_sources(seed.others);
    let (output_tx, rx) = mpsc::channel(256);
    let mut vote_log = FileVoteLog::open(log.clone()).unwrap();
    if let Some(chain) = chain {
        vote_log = vote_log.with_block_journal(super::sources::blocks_beside(&log, chain));
    }
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(ME),
        test_key(ME),
        EpochManager::new(vset()),
        60_000,
        120_000,
        output_tx,
        view,
        lock,
        last_commit,
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        Arc::new(vote_log),
    );
    engine.set_timeout_floor(record.last_timeout_view);
    engine.enable_h2_v4_signing(identity());
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    engine.set_committed_head_resolver(Arc::new(resolver));
    crate::view_entry::restore_view_entry(&mut engine, &log, journal);
    engine.restore_restart_view().unwrap();
    let (orch, lanes, _) = participant(engine, rx);
    (orch.with_view_report().with_view_cert(), lanes)
}

/// Block 45 is committed in view 60 and `lock` is on disk; started again in `view`.
fn restarted(
    dir: &std::path::Path,
    store: &Store,
    lock: impl FnOnce(&ConsensusEngine) -> QuorumCertificate,
    committed: B256,
    view: u64,
) -> (ConsensusService, Lanes) {
    let (mut orch, _lanes) = start(dir, 59, store);
    orch.engine.on_timeout().unwrap();
    commit(&mut orch.engine, 60, committed);
    let lock = lock(&orch.engine);
    drop(orch);
    let path = dir.join("locked_qc.bin");
    std::fs::remove_file(&path).unwrap();
    let log = FileVoteLog::open(dir.join("vote_log.bin")).unwrap();
    log.record_lock_ext(&lock, None).unwrap();
    drop(log);
    let (orch, lanes) = start(dir, view, store);
    assert_eq!(orch.engine.current_view(), view);
    (orch, lanes)
}

/// A certificate of `view` for `block` with the signatures of another view.
pub(super) fn wrongly_signed(
    engine: &ConsensusEngine,
    view: u64,
    block: B256,
) -> QuorumCertificate {
    QuorumCertificate {
        view,
        ..qc(engine, view - 1, block, false)
    }
}

/// The vote on block 47 in the present view, on a certificate of block 46 in `justify`.
fn vote(orch: &mut ConsensusService, main: &[B256], justify: u64) -> Vec<(u64, B256)> {
    let view = orch.engine.current_view();
    let justify = qc(&orch.engine, justify, main[46], false);
    propose(&mut orch.engine, view, main[47], main[46], justify);
    orch.engine.recheck_committed_head().unwrap();
    round1_votes(&mut orch.output_rx)
}

/// The marker file reads but does not verify, and the lock file holds a commit without a
/// header here. A start does not take it as the committed head: votes wait, the marker file
/// stays, and the header is asked for. With it the commit is placed and the vote goes.
#[test]
fn a_restored_commit_does_not_take_the_place_of_a_marker_that_does_not_verify() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (mut orch, _lanes) = start(dir.path(), 59, &store);
    orch.engine.on_timeout().unwrap();
    let marker = wrongly_signed(&orch.engine, 50, main[40]);
    let lock = qc(&orch.engine, 60, main[46], true);
    drop(orch);
    let log = dir.path().join("vote_log.bin");
    p::write_committed_head(&log, &marker).unwrap();
    let writer = FileVoteLog::open(log).unwrap();
    writer.record_lock_ext(&lock, None).unwrap();
    drop(writer);
    let raw = store.lock().unwrap().remove(&main[46]).unwrap();

    let (mut orch, _lanes) = start(dir.path(), 61, &store);
    assert_eq!(orch.engine.current_view(), 61);
    let resolver = orch.engine.committed_head_resolver();
    assert_eq!(resolver.committed_view(), None);
    assert!(orch.engine.wants_commit());
    assert_eq!(vote(&mut orch, &main, 60), vec![]);
    assert_eq!(marker_on_disk(dir.path()), main[40]);
    let asked = orch.engine.committed_head_missing_link();
    assert_eq!(asked, Some((main[46], 60)));

    store.lock().unwrap().insert(main[46], raw);
    orch.engine.recheck_committed_head().unwrap();
    assert_eq!(marker_on_disk(dir.path()), main[46]);
    assert_eq!(round1_votes(&mut orch.output_rx), vec![(61, main[47])]);
    assert!(!orch.engine.committed_head_diverged());
}

/// No marker, no anchor and no header of the snapshot's commit: nothing is signed, an
/// ERROR line names that header, and it is asked for before any message. With it the marker
/// is on disk first, then the member votes; when the marker cannot be written it does not.
#[test]
fn a_start_that_waits_for_a_commits_header_names_it() {
    for writable in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let commit = qc(&probe, 60, main[45], true);
        let raw = store.lock().unwrap().remove(&main[45]).unwrap();
        let line = format!("missing={}", main[45]);
        let ((mut orch, mut lanes), told) = ErrorLines::count(&line, || {
            start_with(dir.path(), 61, commit, || links_of(&store))
        });
        assert_eq!(told, 1);
        orch.connected_peers.insert(PeerId::random());
        orch.fetch_committed_head_gap();
        assert_eq!(asked(&mut lanes.1), vec![main[45]]);
        orch.engine.on_timeout().unwrap();
        let lock = qc(&orch.engine, 81, main[46], false);
        orch.engine.adopt_verified_qc(&lock).unwrap();
        assert_eq!(vote(&mut orch, &main, 81), vec![]);
        let resolver = orch.engine.committed_head_resolver();
        assert_eq!(resolver.committed_view(), None);
        let marker = || p::load_committed_head(&dir.path().join("vote_log.bin")).unwrap();
        assert!(marker().is_none());

        if !writable {
            std::fs::create_dir(dir.path().join("committed_head.bin.tmp")).unwrap();
        }
        store.lock().unwrap().insert(main[45], raw);
        let ((), stopped) = ErrorLines::count("no vote and no proposal until restarted", || {
            for _ in 0..3 {
                let _ = orch.engine.recheck_committed_head();
            }
        });
        assert_eq!(stopped, usize::from(!writable));
        let voted = round1_votes(&mut orch.output_rx);
        if writable {
            assert_eq!(marker().unwrap().block_hash, main[45]);
            assert_eq!(voted, vec![(82, main[47])]);
        } else {
            assert!(marker().is_none());
            assert_eq!(voted, vec![]);
        }
    }
}

/// A verified lock of a later view on another chain than the commit's is the alarm; one
/// that stands lower than the commit holds the votes with an ERROR line.
#[test]
fn a_restored_lock_of_a_later_view_on_another_chain_gives_the_alarm() {
    let (store, main, fork44) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let lock = |engine: &ConsensusEngine| qc(engine, 70, fork44, false);
    let ((mut orch, _lanes), told) = ErrorLines::count("its block is not above it", || {
        let mut started = restarted(dir.path(), &store, lock, main[45], 81);
        assert_eq!(vote(&mut started.0, &main, 70), vec![]);
        started
    });
    assert_eq!(told, 1);
    assert!(!orch.engine.committed_head_diverged());
    let next = qc(&orch.engine, 82, main[46], false);
    orch.engine.adopt_verified_qc(&next).unwrap();
    assert_eq!(vote(&mut orch, &main, 82), vec![(83, main[47])]);

    let dir = tempfile::tempdir().unwrap();
    let fork45 = put(&store, fork44, 45, 9);
    let lock = |engine: &ConsensusEngine| qc(engine, 70, fork45, false);
    let (mut orch, _lanes) = restarted(dir.path(), &store, lock, main[45], 81);
    assert_eq!(vote(&mut orch, &main, 70), vec![]);
    assert!(orch.engine.committed_head_diverged());
    let (_, flag) = load_divergence_flag(&dir.path().join(DIVERGENCE_FLAG_FILE))
        .unwrap()
        .unwrap();
    assert_eq!(flag.unwrap().reason, "lock_on_another_chain");
}

/// A restored lock that does not verify proves nothing and is not "no lock":
/// whatever chain it names, votes wait and no flag is written, until a verified
/// certificate takes its place.
#[test]
fn a_restored_lock_that_does_not_verify_holds_the_votes() {
    for on_the_chain in [true, false] {
        let (store, main, fork44) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let block = if on_the_chain { main[46] } else { fork44 };
        let lock = |engine: &ConsensusEngine| wrongly_signed(engine, 70, block);
        let ((mut orch, _lanes), told) = ErrorLines::count("the restored lock does not", || {
            restarted(dir.path(), &store, lock, main[45], 81)
        });
        assert_eq!(told, 1);
        if !on_the_chain {
            assert_eq!(vote(&mut orch, &main, 70), vec![]);
        }
        let verdict = orch.engine.committed_head_verdict(main[47]);
        assert_eq!(verdict.label(), "unchecked_lock");
        assert_eq!(orch.engine.locked_qc().block_hash, block);
        assert!(!orch.engine.committed_head_diverged());
        assert!(!dir.path().join(DIVERGENCE_FLAG_FILE).exists());

        let next = qc(&orch.engine, 82, main[46], false);
        orch.engine.adopt_verified_qc(&next).unwrap();
        assert_eq!(vote(&mut orch, &main, 82), vec![(83, main[47])]);

        // In the lock's own view another certificate is no alarm either.
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, _lanes) = restarted(dir.path(), &store, lock, main[45], 70);
        let message = n42_primitives::consensus::PrepareQC {
            view: 70,
            block_hash: main[47],
            qc: qc(&orch.engine, 70, main[47], false),
        };
        let message = ConsensusMessage::PrepareQC(message);
        let event = ConsensusEvent::Message(message);
        orch.engine.process_event(event).unwrap();
        assert_eq!(
            sources::commit_votes(&mut orch.output_rx),
            Vec::<u64>::new()
        );
        assert!(!orch.engine.committed_head_diverged());
    }
}

/// A restored lock that does not verify ends with a certificate of its own view that
/// does: for its block, or a commit. One prepared for another block does not end it.
#[test]
fn a_verified_certificate_of_its_view_ends_a_lock_that_does_not_verify() {
    for (block, commit, ends) in [
        (46, false, true),
        (46, true, true),
        (45, true, true),
        (45, false, false),
    ] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let lock = |engine: &ConsensusEngine| wrongly_signed(engine, 70, main[46]);
        let (mut orch, _lanes) = restarted(dir.path(), &store, lock, main[44], 81);
        let bad = orch.engine.locked_qc().clone();
        for certificate in [bad.clone(), qc(&orch.engine, 70, main[block], commit)] {
            let view = orch.engine.current_view();
            let profile = orch.engine.signing_profile();
            let message = n42_primitives::consensus::TimeoutMessage {
                view,
                sender: 0,
                signature: profile.sign(&test_key(0), &profile.timeout_message(view)),
                high_qc: certificate.clone(),
            };
            let event = ConsensusEvent::Message(ConsensusMessage::Timeout(message));
            let _ = orch.engine.process_event(event);
            let ended = ends && certificate != bad;
            let expected = if ended { &certificate } else { &bad };
            assert_eq!(orch.engine.locked_qc(), expected, "{block} {commit}");
            let verdict = orch.engine.committed_head_verdict(main[47]);
            assert_eq!(verdict.label() != "unchecked_lock", ended);
        }
        assert!(!orch.engine.committed_head_diverged());
    }
}

/// The verified lock's own header is missing: no flag, every vote waits, and the
/// header is asked for. With it here the vote goes.
#[test]
fn a_restored_lock_without_its_header_holds_the_votes_and_is_asked_for() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let beside = put(&store, main[45], 46, 7);
    let raw = store.lock().unwrap().remove(&main[46]).unwrap();
    let lock = |engine: &ConsensusEngine| qc(engine, 70, main[46], false);
    let (mut orch, _lanes) = restarted(dir.path(), &store, lock, main[45], 81);
    let held = orch.engine.committed_head_verdict(beside);
    assert_eq!(held.label(), "missing_link");
    let asked = orch.engine.committed_head_missing_link();
    assert_eq!(asked, Some((main[46], 70)));
    assert_eq!(vote(&mut orch, &main, 70), vec![]);
    assert!(!orch.engine.committed_head_diverged());
    assert!(!dir.path().join(DIVERGENCE_FLAG_FILE).exists());

    store.lock().unwrap().insert(main[46], raw);
    orch.engine.recheck_committed_head().unwrap();
    assert_eq!(round1_votes(&mut orch.output_rx), vec![(81, main[47])]);
}

/// Ordinary starts vote at once: the lock is above the commit on its chain, or of an
/// earlier view on another one.
#[test]
fn an_ordinary_restored_lock_holds_no_vote() {
    for (lock_view, justify, on_the_chain) in [(70, 70, true), (55, 80, false)] {
        let (store, main, fork44) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let block = if on_the_chain { main[46] } else { fork44 };
        let lock = |engine: &ConsensusEngine| qc(engine, lock_view, block, false);
        let (mut orch, _lanes) = restarted(dir.path(), &store, lock, main[45], 81);
        assert_eq!(vote(&mut orch, &main, justify), vec![(81, main[47])]);
        assert!(!orch.engine.committed_head_diverged());
        assert!(!dir.path().join(DIVERGENCE_FLAG_FILE).exists());
    }
}

/// The member entered a view by a certificate for a block beside the one that a later view
/// commits, and starts again with it in the entry record, as the lock or as the snapshot's
/// commit. A Round-1 certificate of the lower view changes nothing: it votes. A commit is
/// the other chain.
#[test]
fn a_lower_certificate_beside_the_commit_halts_only_as_a_commit() {
    for place in ["entry", "lock", "snapshot"] {
        for committed in [false, true] {
            let at = format!("{place} {committed}");
            let (store, main, _) = chain_with_a_fork();
            let beside = put(&store, main[45], 46, 7);
            let dir = tempfile::tempdir().unwrap();
            let (mut orch, _lanes) = start(dir.path(), 59, &store);
            orch.engine.on_timeout().unwrap();
            commit(&mut orch.engine, 60, main[45]);
            let lower = qc(&orch.engine, 61, beside, committed);
            if place == "entry" && !committed {
                assert!(orch.engine.enter_on_view_cert_qc(&lower).unwrap());
                assert_eq!(orch.engine.current_view(), 62);
            }
            commit(&mut orch.engine, 62, main[46]);
            assert_eq!(evidence::marker_on_disk(dir.path()), main[46], "{at}");
            assert!(!orch.engine.committed_head_diverged(), "{at}");
            drop(orch);
            if place == "entry" {
                std::fs::remove_file(dir.path().join("view_entry.bin")).ok();
            }
            let log = FileVoteLog::open(dir.path().join("vote_log.bin")).unwrap();
            match place {
                "entry" => log
                    .record_view_entry(&n42_consensus::EntryCertificate::Qc(lower.clone()))
                    .unwrap(),
                "lock" => {
                    std::fs::remove_file(dir.path().join("locked_qc.bin")).unwrap();
                    log.record_lock_ext(&lower, None).unwrap();
                }
                _ => {}
            }
            drop(log);
            let snapshot = if place == "snapshot" {
                lower
            } else {
                QuorumCertificate::genesis()
            };
            let (mut orch, _lanes) = start_with(dir.path(), 63, snapshot, || links_of(&store));
            orch.enter_start_view();
            orch.engine.recheck_committed_head().unwrap();
            let voted = evidence::vote_for(&mut orch, main[47], main[46]);
            assert_eq!(voted.is_empty(), committed, "{at}");
            assert_eq!(orch.engine.committed_head_diverged(), committed, "{at}");
        }
    }
}
