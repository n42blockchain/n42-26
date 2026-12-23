//! The lock a start reads: whether its signature verifies, and whether its chain is
//! the committed head's, at or below the persisted view too.

use super::*;
use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, load_divergence_flag};
use crate::persistence as p;
use n42_consensus::VoteLogWriter;

/// The ERROR lines written on this thread.
#[derive(Clone, Default)]
pub(super) struct ErrorLines(Arc<Mutex<Vec<String>>>);

impl ErrorLines {
    /// How many of the lines `run` writes hold `text`.
    pub(super) fn count<T>(text: &str, run: impl FnOnce() -> T) -> (T, usize) {
        let lines = Self::default();
        let done = tracing::subscriber::with_default(lines.clone(), run);
        let held = lines.0.lock().unwrap();
        (done, held.iter().filter(|line| line.contains(text)).count())
    }
}

impl tracing::field::Visit for ErrorLines {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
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
    let inputs = SeedInputs {
        marker: p::load_committed_head(&log).unwrap().map(Ok),
        lock: Some(lock.clone()).filter(|qc| qc.view > 0),
        chain_has_blocks: true,
        ..Default::default()
    };
    let seed = seed_marker(&inputs, &links(), identity(), &vset());
    let marker = load_divergence_flag(&flag).map_or(seed.marker, |(marker, _)| marker);
    let resolver = MarkerResolver::new(marker, links())
        .with_reseed(identity(), vset())
        .with_divergence_flag(flag)
        .with_start(seed.commit, None)
        .with_seed_sources(seed.others);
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
        record.last_voted_view,
        record.last_commit_voted_view,
        Arc::new(FileVoteLog::open(log.clone()).unwrap()),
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
fn wrongly_signed(engine: &ConsensusEngine, view: u64, block: B256) -> QuorumCertificate {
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

/// A verified lock of a later view on another chain than the commit's is the alarm.
#[test]
fn a_restored_lock_of_a_later_view_on_another_chain_gives_the_alarm() {
    let (store, main, fork44) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let lock = |engine: &ConsensusEngine| qc(engine, 70, fork44, false);
    let (mut orch, _lanes) = restarted(dir.path(), &store, lock, main[45], 81);
    assert_eq!(vote(&mut orch, &main, 70), vec![]);
    assert!(orch.engine.committed_head_diverged());
    let (_, flag) = load_divergence_flag(&dir.path().join(DIVERGENCE_FLAG_FILE)).unwrap();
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
        assert_eq!(vote(&mut orch, &main, 70), vec![], "{on_the_chain}");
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
