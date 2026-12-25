//! A restart at a stale snapshot view must not produce a CommitVote below
//! the node's Round-1 watermark (n42-52 adversarial review, 2026-12-09).
//!
//! Scenario (n = 7, f = 2, this node = index 3): the node votes Round 1 in
//! view 16 for C, the snapshot still says view 15, the node crashes and
//! restarts at view 15; a Byzantine PrepareQC(15, B) for a sibling of C then
//! arrives. Before the guard in `RoundState::may_commit_vote_in` the node
//! signed CommitVote(15, B), which together with f Byzantine and two honest
//! commit votes completes a CommitQC conflicting with C's chain.
//!
//! The tests use the orchestrator's real save path (`save_consensus_state` /
//! `save_shutdown_state`; a failed save is a read-only state directory), the
//! real `FileVoteLog`, and the restart calls of `bin/n42-node/src/main.rs`
//! replicated in `restart` below (the start closure itself cannot be called
//! from a crate test): load the snapshot, the vote log and the durable lock,
//! enter the snapshot view (`restart_entry_view` returns it), restore the
//! floors, the timeout count and the view-entry record, optionally the AM42
//! start entry.

use super::*;
use crate::persistence::{
    self, FileVoteLog, load_consensus_state, load_durable_lock, load_vote_log,
};
use n42_consensus::ConsensusEvent;
use n42_consensus::protocol::quorum::{TimeoutCollector, VoteCollector};
use n42_primitives::consensus::{NewView, PrepareQC, Proposal};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const N: u8 = 7;
const ME: u8 = 3;
const P14: B256 = B256::repeat_byte(0x14);
const B: B256 = B256::repeat_byte(0xB5);
const C: B256 = B256::repeat_byte(0xC6);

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

fn engine_at(
    view: u64,
    lock: QuorumCertificate,
    last_voted_view: u64,
    last_commit_voted_view: u64,
    vote_log: &Path,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    member_at(
        ME,
        view,
        lock,
        last_voted_view,
        last_commit_voted_view,
        vote_log,
    )
}

/// [`engine_at`] for member `me`.
fn member_at(
    me: u8,
    view: u64,
    lock: QuorumCertificate,
    last_voted_view: u64,
    last_commit_voted_view: u64,
    vote_log: &Path,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    let (output_tx, output_rx) = mpsc::channel(256);
    let lock_view = lock.view;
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
        last_voted_view,
        last_commit_voted_view,
        Arc::new(FileVoteLog::open(vote_log.to_path_buf()).unwrap()),
    );
    engine.enable_h2_v4_signing(n42_primitives::consensus::H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x42),
    });
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    // A node with a CommitVote in `last_commit_voted_view` wrote a lock of at
    // least that view before it (the lock-journal guard relies on that order):
    // the durable lock this history implies, unless one is on disk already.
    if last_commit_voted_view > lock_view && load_durable_lock(vote_log).unwrap().is_none() {
        let implied = qc(&engine, last_commit_voted_view, P14);
        let log = FileVoteLog::open(vote_log.to_path_buf()).unwrap();
        n42_consensus::VoteLogWriter::record_lock(&log, &implied).unwrap();
    }
    (engine, output_rx)
}

/// A QC for `block` in `view`, signed by members 0, 1, 2, 4, 5 (never this node).
fn qc(engine: &ConsensusEngine, view: u64, block: B256) -> QuorumCertificate {
    let profile = engine.signing_profile();
    let message = profile.vote_message(view, block);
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

/// TC(`tc_view`) from members 0, 1, 2, 4, 5 with HighQC `high`, in the
/// NewView of the leader of `tc_view + 1`.
fn new_view(engine: &ConsensusEngine, tc_view: u64, high: QuorumCertificate) -> NewView {
    let profile = engine.signing_profile();
    let message = profile.timeout_message(tc_view);
    let mut collector = TimeoutCollector::new(tc_view, u32::from(N));
    for i in [0u8, 1, 2, 4, 5] {
        collector
            .add_verified_timeout(
                u32::from(i),
                profile.sign(&test_key(i), &message),
                high.clone(),
            )
            .unwrap();
    }
    let tc = collector.build_tc_with_profile(&vset(), profile).unwrap();
    let leader = ((tc_view + 1) % u64::from(N)) as u32;
    NewView {
        view: tc_view + 1,
        timeout_cert: tc,
        leader,
        signature: profile.sign(
            &test_key(leader as u8),
            &profile.new_view_message(tc_view + 1),
        ),
    }
}

fn service(
    engine: ConsensusEngine,
    output_rx: mpsc::Receiver<EngineOutput>,
    state: &Path,
) -> ConsensusService {
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_state_persistence(state.to_path_buf())
}

/// Hands every pending engine output to the orchestrator; returns the
/// CommitVote views among them.
async fn pump(orch: &mut ConsensusService) -> Vec<u64> {
    pump_votes(orch).await.1
}

/// Hands every pending engine output to the orchestrator; returns the
/// Round-1 vote views and the CommitVote views among them.
async fn pump_votes(orch: &mut ConsensusService) -> (Vec<u64>, Vec<u64>) {
    let outputs: Vec<_> = std::iter::from_fn(|| orch.output_rx.try_recv().ok()).collect();
    let (mut votes, mut commit_votes) = (Vec::new(), Vec::new());
    for output in outputs {
        match &output {
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote))
            | EngineOutput::BroadcastMessage(ConsensusMessage::Vote(vote)) => votes.push(vote.view),
            EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(vote))
            | EngineOutput::BroadcastMessage(ConsensusMessage::CommitVote(vote)) => {
                commit_votes.push(vote.view)
            }
            _ => {}
        }
        orch.handle_engine_output(output).await;
    }
    (votes, commit_votes)
}

fn event(orch: &mut ConsensusService, message: ConsensusMessage) {
    let _ = orch.engine.process_event(ConsensusEvent::Message(message));
}

fn import(orch: &mut ConsensusService, block: B256) {
    let _ = orch
        .engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: block,
            parent_hash: P14,
        });
}

/// The restore branch of the node's start sequence (main.rs), with the view
/// taken from the snapshot.
fn restart(state_dir: &Path, vote_log: &Path) -> ConsensusService {
    try_restart(state_dir, vote_log).expect("the restart is not refused")
}

/// [`restart`], or the lock-journal guard's refusal of the start.
fn try_restart(state_dir: &Path, vote_log: &Path) -> Result<ConsensusService, String> {
    restart_with(state_dir, vote_log, true)
}

/// [`restart`] without the lock-journal guard (the lock is the higher copy,
/// whatever the journal says): the vote rules alone, as defence in depth
/// behind a refused start.
fn restart_unguarded(state_dir: &Path, vote_log: &Path) -> ConsensusService {
    restart_with(state_dir, vote_log, false).expect("unguarded")
}

fn restart_with(
    state_dir: &Path,
    vote_log: &Path,
    guard: bool,
) -> Result<ConsensusService, String> {
    let state = state_dir.join("consensus_state.json");
    let snapshot = load_consensus_state(&state).unwrap().expect("snapshot");
    if guard {
        persistence::refuse_missing_lock_file(vote_log)?;
    }
    let record = load_vote_log(vote_log).unwrap();
    let durable = load_durable_lock(vote_log).unwrap();
    let last_voted_view = snapshot.last_voted_view.max(record.last_voted_view);
    let last_commit_voted_view = snapshot
        .last_commit_voted_view
        .max(record.last_commit_voted_view);
    let view = snapshot.current_view;
    let lock = if guard {
        persistence::restart_lock(snapshot.locked_qc.clone(), durable, last_commit_voted_view)?
    } else {
        persistence::higher_lock(snapshot.locked_qc.clone(), durable)
    };
    let (mut engine, rx) = engine_at(
        view,
        lock,
        last_voted_view,
        last_commit_voted_view,
        vote_log,
    );
    engine.set_proposal_floor(snapshot.current_view);
    engine.set_timeout_floor(record.last_timeout_view);
    engine.restore_timeout_count(
        Some(snapshot.timeout_count_view),
        persistence::load_timeout_count(vote_log),
    );
    if record.vote_floor != 0 && record.vote_floor != n42_consensus::VOTE_FLOOR_UNKNOWN {
        engine.set_vote_floor(record.vote_floor);
    }
    let _ = crate::view_entry::restore_view_entry(
        &mut engine,
        vote_log,
        persistence::JournalState::Present(record),
    );
    Ok(service(engine, rx, &state))
}

/// Live run until the crash: an optional Round-1 vote for B in 15 (snapshot
/// saved at 15), then the snapshot disk fails, TC(15) moves the node to 16,
/// and it either votes Round 1 for C or sends Timeout(16).
/// Whether a directory without write permission refuses a write here. The
/// stale-snapshot tests make the snapshot save fail that way; run as root
/// (or with `CAP_DAC_OVERRIDE`) the write succeeds and the scenario cannot
/// be set up, so those tests skip with a message instead of failing.
fn read_only_dirs_refuse_writes() -> bool {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let refused = std::fs::write(dir.path().join("probe"), b"x").is_err();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    if !refused {
        eprintln!(
            "SKIPPED: a read-only directory accepted a write (running as root or with \
             CAP_DAC_OVERRIDE?); this test needs the snapshot save to fail, so it cannot \
             set up its scenario here. Run it as an unprivileged user."
        );
    }
    refused
}

async fn live_until_crash(state_dir: &Path, vote_log: &Path, timeout16: bool, vote15: bool) {
    let state = state_dir.join("consensus_state.json");
    let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, vote_log);
    let mut orch = service(engine, rx, &state);
    let q14 = qc(&orch.engine, 14, P14);
    if vote15 {
        let p = proposal(&orch.engine, 15, B, q14.clone());
        event(&mut orch, ConsensusMessage::Proposal(p));
        import(&mut orch, B);
        pump(&mut orch).await;
        assert_eq!(orch.engine.last_voted_view(), 15, "R1 vote for B in 15");
    }
    orch.save_consensus_state();
    std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let nv = new_view(&orch.engine, 15, q14.clone());
    event(&mut orch, ConsensusMessage::NewView(nv));
    pump(&mut orch).await;
    assert_eq!(orch.engine.current_view(), 16);
    if timeout16 {
        let _ = orch.engine.on_timeout();
        pump(&mut orch).await;
        assert_eq!(orch.engine.last_timeout_view(), 16);
    } else {
        let p = proposal(&orch.engine, 16, C, q14);
        event(&mut orch, ConsensusMessage::Proposal(p));
        import(&mut orch, C);
        pump(&mut orch).await;
        assert_eq!(orch.engine.last_voted_view(), 16, "R1 vote for C in 16");
    }
    orch.save_consensus_state();
    orch.save_shutdown_state();
    drop(orch);
    std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let snapshot = load_consensus_state(&state).unwrap().expect("snapshot");
    assert_eq!(
        snapshot.current_view, 15,
        "the view-16 snapshot was never written"
    );
}

/// Restarts, optionally runs the AM42 start entry, delivers PrepareQC(15, B)
/// (B imported before or after it) and returns the CommitVote views emitted.
async fn after_restart(
    state_dir: &Path,
    vote_log: &Path,
    import_first: bool,
    am42_entry: bool,
) -> (ConsensusService, Vec<u64>) {
    let mut orch = restart(state_dir, vote_log);
    assert_eq!(
        orch.engine.current_view(),
        15,
        "restart enters the snapshot view"
    );
    let mut commit_votes = Vec::new();
    if am42_entry {
        let _ = orch.engine.enter_live_at_start(false);
        commit_votes.extend(pump(&mut orch).await);
    }
    if import_first {
        import(&mut orch, B);
        commit_votes.extend(pump(&mut orch).await);
    }
    let pqc = PrepareQC {
        view: 15,
        block_hash: B,
        qc: qc(&orch.engine, 15, B),
    };
    event(&mut orch, ConsensusMessage::PrepareQC(pqc));
    commit_votes.extend(pump(&mut orch).await);
    if !import_first {
        import(&mut orch, B);
        commit_votes.extend(pump(&mut orch).await);
    }
    (orch, commit_votes)
}

/// The 16 variants of the review scenario: a Round-1 vote or a Timeout in
/// 16, a Round-1 vote in 15 or none, B imported before or after the
/// PrepareQC, with or without the AM42 start entry. None signs CommitVote(15).
#[tokio::test]
async fn no_commit_vote_below_the_round1_watermark_after_a_stale_restart() {
    if !read_only_dirs_refuse_writes() {
        return;
    }
    for (timeout16, vote15) in [(false, true), (false, false), (true, true), (true, false)] {
        for (import_first, am42_entry) in
            [(true, true), (false, true), (true, false), (false, false)]
        {
            let state_dir = tempfile::tempdir().unwrap();
            let log_dir = tempfile::tempdir().unwrap();
            let vote_log = log_dir.path().join("vote_log.bin");
            live_until_crash(state_dir.path(), &vote_log, timeout16, vote15).await;
            let (orch, commit_votes) =
                after_restart(state_dir.path(), &vote_log, import_first, am42_entry).await;
            let variant = format!(
                "{} in 16, R1 in 15: {vote15}, import first: {import_first}, AM42 entry: {am42_entry}",
                if timeout16 { "Timeout" } else { "R1 vote" }
            );
            if !timeout16 {
                assert_eq!(
                    orch.engine.last_voted_view(),
                    16,
                    "{variant}: vote log restored"
                );
            }
            assert!(
                !commit_votes.contains(&15),
                "{variant}: CommitVote(15) signed below the Round-1 watermark"
            );
            assert!(
                orch.engine.last_commit_voted_view() < 15,
                "{variant}: no commit vote recorded in 15"
            );
        }
    }
}

/// No disk fault: Proposal(16, C) arrives early and is buffered; NewView(16)
/// advances the view and replays it in the same engine event, so vote:16 is
/// fsynced before the orchestrator handles ViewChanged(16) and saves the
/// snapshot. The process dies in that window; the restart must not sign
/// CommitVote(15).
#[tokio::test]
async fn no_commit_vote_after_a_crash_between_the_vote_and_the_view_snapshot() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let state = state_dir.path().join("consensus_state.json");
    {
        let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, &vote_log);
        let mut orch = service(engine, rx, &state);
        orch.save_consensus_state();
        let q14 = qc(&orch.engine, 14, P14);
        let p16 = proposal(&orch.engine, 16, C, q14.clone());
        event(&mut orch, ConsensusMessage::Proposal(p16));
        import(&mut orch, C);
        pump(&mut orch).await;
        let nv = new_view(&orch.engine, 15, q14);
        event(&mut orch, ConsensusMessage::NewView(nv));
        // Crash: the outputs (ViewChanged(16), the Vote) are never handled.
        assert_eq!(load_vote_log(&vote_log).unwrap().last_voted_view, 16);
        assert_eq!(
            load_consensus_state(&state)
                .unwrap()
                .expect("snapshot")
                .current_view,
            15
        );
    }
    let (orch, commit_votes) = after_restart(state_dir.path(), &vote_log, true, true).await;
    assert_eq!(orch.engine.last_voted_view(), 16);
    assert!(
        !commit_votes.contains(&15),
        "CommitVote(15) after the crash window"
    );
}

/// The honest order is unchanged: a Round-1 vote in 15 and then the
/// PrepareQC(15) give CommitVote(15).
#[tokio::test]
async fn commit_vote_after_a_round1_vote_in_the_same_view() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let state = state_dir.path().join("consensus_state.json");
    let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, &vote_log);
    let mut orch = service(engine, rx, &state);
    let q14 = qc(&orch.engine, 14, P14);
    let p = proposal(&orch.engine, 15, B, q14);
    event(&mut orch, ConsensusMessage::Proposal(p));
    import(&mut orch, B);
    pump(&mut orch).await;
    assert_eq!(orch.engine.last_voted_view(), 15);
    let pqc = PrepareQC {
        view: 15,
        block_hash: B,
        qc: qc(&orch.engine, 15, B),
    };
    event(&mut orch, ConsensusMessage::PrepareQC(pqc));
    assert_eq!(pump(&mut orch).await, vec![15]);
}

/// A CommitVote in a view where this node cast no Round-1 vote (its
/// watermark is below the view) is still signed.
#[tokio::test]
async fn commit_vote_without_a_round1_vote_in_the_view() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let state = state_dir.path().join("consensus_state.json");
    let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, &vote_log);
    let mut orch = service(engine, rx, &state);
    import(&mut orch, B);
    pump(&mut orch).await;
    let pqc = PrepareQC {
        view: 15,
        block_hash: B,
        qc: qc(&orch.engine, 15, B),
    };
    event(&mut orch, ConsensusMessage::PrepareQC(pqc));
    assert_eq!(orch.engine.last_voted_view(), 14);
    assert_eq!(pump(&mut orch).await, vec![15]);
}

/// Restarts at snapshot view 15 with a vote log whose R2 watermark is
/// `logged_commit_view` (R1 watermark 14), then delivers Proposal(15, B), its
/// PrepareQC, TC(15) and Proposal(16, C) justified by QC(15, B). Returns the
/// Round-1 vote views and the CommitVote views signed.
async fn round1_after_stale_restart(logged_commit_view: u64) -> (Vec<u64>, Vec<u64>) {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let state = state_dir.path().join("consensus_state.json");
    {
        let log = FileVoteLog::open(vote_log.clone()).unwrap();
        n42_consensus::VoteLogWriter::record_commit_vote(&log, logged_commit_view).unwrap();
    }
    {
        let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, &vote_log);
        service(engine, rx, &state).save_consensus_state();
    }
    // The journal's CommitVote above the lock (14) is not a state this node
    // writes: the lock-journal guard refuses the start. Behind it, the vote
    // rules alone still refuse every vote below the watermark.
    assert_eq!(
        try_restart(state_dir.path(), &vote_log).is_err(),
        logged_commit_view > 14,
        "the guard refuses exactly a journal above the lock"
    );
    let mut orch = restart_unguarded(state_dir.path(), &vote_log);
    assert_eq!(orch.engine.current_view(), 15);
    assert_eq!(
        orch.engine.last_commit_voted_view(),
        logged_commit_view.max(14)
    );

    let q14 = qc(&orch.engine, 14, P14);
    let p15 = proposal(&orch.engine, 15, B, q14);
    event(&mut orch, ConsensusMessage::Proposal(p15));
    import(&mut orch, B);
    let q15 = qc(&orch.engine, 15, B);
    let pqc = PrepareQC {
        view: 15,
        block_hash: B,
        qc: q15.clone(),
    };
    event(&mut orch, ConsensusMessage::PrepareQC(pqc));
    let (mut votes, mut commit_votes) = pump_votes(&mut orch).await;

    let nv = new_view(&orch.engine, 15, q15.clone());
    event(&mut orch, ConsensusMessage::NewView(nv));
    let p16 = proposal(&orch.engine, 16, C, q15);
    event(&mut orch, ConsensusMessage::Proposal(p16));
    let _ = orch
        .engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: C,
            parent_hash: B,
        });
    let (v, c) = pump_votes(&mut orch).await;
    votes.extend(v);
    commit_votes.extend(c);
    assert_eq!(
        orch.engine.current_view(),
        16,
        "the TC(15) moved the node on"
    );
    (votes, commit_votes)
}

/// AM48 1.5a, Round-1 side: the vote log holds a CommitVote in 16 (cast
/// without a Round-1 vote there) and the snapshot still says view 15. After
/// the restart the node signs no Round-1 vote in 15 or 16 and no CommitVote
/// in 15. Control: with the R2 watermark at 14 the same messages give
/// Round-1 votes in 15 and 16 and a CommitVote in 15.
#[tokio::test]
async fn no_round1_vote_at_or_below_the_commit_watermark_after_a_stale_restart() {
    let (votes, commit_votes) = round1_after_stale_restart(16).await;
    assert!(votes.is_empty(), "Round-1 votes signed: {votes:?}");
    assert!(
        commit_votes.is_empty(),
        "CommitVotes signed: {commit_votes:?}"
    );

    let (votes, commit_votes) = round1_after_stale_restart(14).await;
    assert_eq!(votes, vec![15, 16], "control");
    assert_eq!(commit_votes, vec![15], "control");
}

/// AM48 1.5a, Round-1 side through the live path (fork Q's probe): snapshot
/// at 15 (no vote in 15), the snapshot disk fails, TC(15) moves the node to
/// 16, PrepareQC(16, C) without a Round-1 vote in 16 gives CommitVote(16)
/// (vote log R2 16, durable lock QC(16)). Crash, restart at 15, then
/// Proposal(15, B2) justified by QC(14) with B2 imported. `drop_lock`
/// removes `locked_qc.bin`: the lock-journal guard then refuses the start,
/// and behind it (an unguarded restart) the vote rule alone is tested (the
/// lock check otherwise refuses the proposal first). Returns the Round-1
/// vote views.
async fn round1_below_live_commit_vote(drop_lock: bool) -> Vec<u64> {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let state = state_dir.path().join("consensus_state.json");
    {
        let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, &vote_log);
        let mut orch = service(engine, rx, &state);
        let q14 = qc(&orch.engine, 14, P14);
        orch.save_consensus_state();
        std::fs::set_permissions(state_dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let nv = new_view(&orch.engine, 15, q14);
        event(&mut orch, ConsensusMessage::NewView(nv));
        pump(&mut orch).await;
        import(&mut orch, C);
        let pqc = PrepareQC {
            view: 16,
            block_hash: C,
            qc: qc(&orch.engine, 16, C),
        };
        event(&mut orch, ConsensusMessage::PrepareQC(pqc));
        assert_eq!(pump(&mut orch).await, vec![16], "live CommitVote(16)");
        orch.save_consensus_state();
        drop(orch);
        std::fs::set_permissions(state_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    if drop_lock {
        std::fs::remove_file(crate::persistence::durable_lock_path(&vote_log)).unwrap();
        // The lock gone under an intact journal: the start is refused.
        assert!(try_restart(state_dir.path(), &vote_log).is_err(), "guard");
    }
    let mut orch = restart_unguarded(state_dir.path(), &vote_log);
    assert_eq!(orch.engine.current_view(), 15);
    assert_eq!(orch.engine.last_commit_voted_view(), 16);
    let q14 = qc(&orch.engine, 14, P14);
    let b2 = B256::repeat_byte(0xB2);
    let p = proposal(&orch.engine, 15, b2, q14);
    event(&mut orch, ConsensusMessage::Proposal(p));
    import(&mut orch, b2);
    pump_votes(&mut orch).await.0
}

#[tokio::test]
async fn no_round1_vote_below_a_live_commit_vote_after_a_stale_restart() {
    if !read_only_dirs_refuse_writes() {
        return;
    }
    assert!(round1_below_live_commit_vote(false).await.is_empty());
    assert!(
        round1_below_live_commit_vote(true).await.is_empty(),
        "without locked_qc.bin only the vote rule stops the Round-1 vote"
    );
}

// ── Lock-journal guard ──────────────────────────────────────────────────────

/// The files a restart reads: the snapshot, the durable lock and the vote
/// journal, as one crash point left them.
struct Disk {
    snapshot: Vec<u8>,
    lock: Option<Vec<u8>>,
    journal: Vec<u8>,
}

impl Disk {
    fn read(state_dir: &Path, vote_log: &Path) -> Self {
        Self {
            snapshot: std::fs::read(state_dir.join("consensus_state.json")).unwrap(),
            lock: std::fs::read(persistence::durable_lock_path(vote_log)).ok(),
            journal: std::fs::read(vote_log).unwrap(),
        }
    }

    fn write(
        snapshot: &[u8],
        lock: Option<&[u8]>,
        journal: &[u8],
        state_dir: &Path,
        vote_log: &Path,
    ) {
        std::fs::write(state_dir.join("consensus_state.json"), snapshot).unwrap();
        let lock_path = persistence::durable_lock_path(vote_log);
        match lock {
            Some(lock) => std::fs::write(&lock_path, lock).unwrap(),
            None => {
                let _ = std::fs::remove_file(&lock_path);
            }
        }
        std::fs::write(vote_log, journal).unwrap();
    }
}

/// Live from view 15 with an older valid durable lock QC(14): TC(15) moves
/// the node to 16, it imports C and commit-votes PrepareQC(16, C). Returns
/// the disk before the CommitVote (snapshot saved at 15), right after it
/// (the snapshot not yet rewritten) and after the snapshot save.
async fn commit_vote_in_16(state_dir: &Path, vote_log: &Path) -> (Disk, Disk, Disk) {
    use n42_consensus::VoteLogWriter as _;
    let state = state_dir.join("consensus_state.json");
    let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, vote_log);
    let mut orch = service(engine, rx, &state);
    let q14 = qc(&orch.engine, 14, P14);
    FileVoteLog::open(vote_log.to_path_buf())
        .unwrap()
        .record_lock(&q14)
        .unwrap();
    orch.save_consensus_state();
    let before = Disk::read(state_dir, vote_log);
    let nv = new_view(&orch.engine, 15, q14);
    event(&mut orch, ConsensusMessage::NewView(nv));
    pump(&mut orch).await;
    import(&mut orch, C);
    let pqc = PrepareQC {
        view: 16,
        block_hash: C,
        qc: qc(&orch.engine, 16, C),
    };
    event(&mut orch, ConsensusMessage::PrepareQC(pqc));
    assert_eq!(pump(&mut orch).await, vec![16], "live CommitVote(16)");
    let voted = Disk::read(state_dir, vote_log);
    orch.save_consensus_state();
    let saved = Disk::read(state_dir, vote_log);
    (before, voted, saved)
}

/// Both lock copies lowered to an older valid QC (the snapshot and
/// `locked_qc.bin` restored from a copy taken before view 16) under an intact
/// vote journal that records CommitVote(16): the start is refused, naming the
/// lock's view and the journal's. As written, the same files restart.
#[tokio::test]
async fn a_restart_with_both_lock_copies_lowered_under_an_intact_journal_is_refused() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let (old, _, saved) = commit_vote_in_16(state_dir.path(), &vote_log).await;

    let orch = try_restart(state_dir.path(), &vote_log).expect("as written");
    assert_eq!(orch.engine.locked_qc().view, 16);
    assert_eq!(orch.engine.last_commit_voted_view(), 16);
    drop(orch);

    // Partial restore: both lock copies from the old copy, the journal kept.
    Disk::write(
        &old.snapshot,
        old.lock.as_deref(),
        &saved.journal,
        state_dir.path(),
        &vote_log,
    );
    assert_eq!(load_vote_log(&vote_log).unwrap().last_commit_voted_view, 16);
    assert_eq!(
        load_durable_lock(&vote_log).unwrap().map(|qc| qc.view),
        Some(14)
    );
    let refusal = try_restart(state_dir.path(), &vote_log)
        .err()
        .expect("a lock below the last CommitVote view refuses the start");
    assert!(
        refusal.contains("view 14") && refusal.contains("view 16"),
        "{refusal}"
    );

    // Only the durable lock lowered: the snapshot's lock (16) still holds it.
    Disk::write(
        &saved.snapshot,
        old.lock.as_deref(),
        &saved.journal,
        state_dir.path(),
        &vote_log,
    );
    assert_eq!(
        try_restart(state_dir.path(), &vote_log)
            .expect("snapshot lock")
            .engine
            .locked_qc()
            .view,
        16
    );
}

/// The disk state at each crash point of a CommitVote's writes restarts.
/// The states are composed from the files captured before, during and after
/// a live CommitVote(16), not produced by killing a process. The writes go in
/// this order, each a whole file: `locked_qc.bin` (the PrepareQC(16) lock;
/// temp file, fdatasync, rename), then the R2 watermark in the vote journal,
/// then (later) the snapshot; that order is enforced in
/// `persist_before_commit_vote` (state_machine.rs), not by this test. Every
/// crash point leaves the lock at or above the journal's R2 watermark. The
/// reverse order (the journal ahead of the lock) is the one combination the
/// guard refuses, and no crash in that order produces it.
#[tokio::test]
async fn the_disk_state_at_each_crash_point_of_a_commit_vote_is_not_refused() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let (before, voted, saved) = commit_vote_in_16(state_dir.path(), &vote_log).await;
    let points = [
        (
            "before the lock write",
            &before.snapshot,
            &before.lock,
            &before.journal,
        ),
        (
            "lock written, R2 record not",
            &before.snapshot,
            &voted.lock,
            &before.journal,
        ),
        (
            "R2 recorded, snapshot not rewritten",
            &voted.snapshot,
            &voted.lock,
            &voted.journal,
        ),
        (
            "snapshot rewritten",
            &saved.snapshot,
            &saved.lock,
            &saved.journal,
        ),
    ];
    for (point, snapshot, lock, journal) in points {
        Disk::write(
            snapshot,
            lock.as_deref(),
            journal,
            state_dir.path(),
            &vote_log,
        );
        let orch = try_restart(state_dir.path(), &vote_log)
            .unwrap_or_else(|refusal| panic!("{point}: refused: {refusal}"));
        assert!(
            orch.engine.locked_qc().view >= orch.engine.last_commit_voted_view(),
            "{point}: lock below the R2 watermark"
        );
    }
    // Not a crash point: the journal written before the lock.
    Disk::write(
        &before.snapshot,
        before.lock.as_deref(),
        &voted.journal,
        state_dir.path(),
        &vote_log,
    );
    assert!(
        try_restart(state_dir.path(), &vote_log).is_err(),
        "journal ahead of the lock"
    );
}

/// A snapshot-only start with no vote journal and no `locked_qc.bin`: what
/// a member holds after its first start from a snapshot or anchor (the CP1
/// cutover's anchor QC as the lock, the operator floor applied as a vote
/// floor, no vote signed yet). Not refused.
#[tokio::test]
async fn a_snapshot_only_start_without_journal_or_durable_lock_is_not_refused() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let state = state_dir.path().join("consensus_state.json");
    let anchor = {
        let (engine, _rx) = engine_at(41, QuorumCertificate::genesis(), 0, 0, &vote_log);
        qc(&engine, 40, P14)
    };
    {
        let (mut engine, rx) = engine_at(41, anchor, 0, 0, &vote_log);
        engine.set_vote_floor(42);
        service(engine, rx, &state).save_consensus_state();
    }
    let _ = std::fs::remove_file(&vote_log);
    let _ = std::fs::remove_file(persistence::durable_lock_path(&vote_log));
    let orch = try_restart(state_dir.path(), &vote_log).expect("not refused");
    assert_eq!(orch.engine.locked_qc().view, 40);
    assert_eq!(orch.engine.last_commit_voted_view(), 0);
}

/// A follower (no validator key, never signs) restarts: its R2 watermark is
/// 0 whatever lock it learned. A member rebuilt by sync from a peer (a
/// bootstrap bundle's snapshot: lock = the bundle's QC(60), both vote
/// watermarks = 60, no `locked_qc.bin`) starts with a fresh journal and with
/// its old journal kept (R2 watermark 16, below the bundle's lock). Only a
/// kept journal above the bundle's lock is refused: that member would honour
/// a lock below its own last CommitVote; it waits for a newer bundle.
#[tokio::test]
async fn follower_and_resynced_member_starts_are_not_refused() {
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let bundle_lock = {
        let (engine, _rx) = engine_at(61, QuorumCertificate::genesis(), 0, 0, &vote_log);
        qc(&engine, 60, P14)
    };

    // Follower: a snapshot whose lock is QC(60), no vote ever signed.
    let follower_dir = tempfile::tempdir().unwrap();
    {
        let (engine, rx) = engine_at(61, bundle_lock.clone(), 0, 0, &vote_log);
        service(
            engine,
            rx,
            &follower_dir.path().join("consensus_state.json"),
        )
        .save_consensus_state();
    }
    assert!(
        try_restart(follower_dir.path(), &vote_log).is_ok(),
        "follower"
    );

    // Rebuilt member: the bundle's snapshot, no durable lock.
    let state_dir = tempfile::tempdir().unwrap();
    let state = state_dir.path().join("consensus_state.json");
    let fresh = tempfile::tempdir().unwrap();
    let fresh_log = fresh.path().join("vote_log.bin");
    {
        let (engine, rx) = engine_at(61, bundle_lock, 60, 60, &fresh_log);
        service(engine, rx, &state).save_consensus_state();
    }
    let _ = std::fs::remove_file(&fresh_log);
    assert!(
        try_restart(state_dir.path(), &fresh_log).is_ok(),
        "re-synced, fresh journal"
    );

    let journal_at = |view: u64| {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("vote_log.bin");
        n42_consensus::VoteLogWriter::record_commit_vote(
            &FileVoteLog::open(log.clone()).unwrap(),
            view,
        )
        .unwrap();
        (dir, log)
    };
    let (_kept, kept_log) = journal_at(16);
    let refusal = try_restart(state_dir.path(), &kept_log)
        .err()
        .expect("an old journal without its lock file");
    assert!(refusal.contains("view 16"), "{refusal}");
    let old_lock = {
        let (engine, _rx) = engine_at(16, QuorumCertificate::genesis(), 0, 0, &vote_log);
        qc(&engine, 16, P14)
    };
    n42_consensus::VoteLogWriter::record_lock(
        &FileVoteLog::open(kept_log.clone()).unwrap(),
        &old_lock,
    )
    .unwrap();
    assert!(
        try_restart(state_dir.path(), &kept_log).is_ok(),
        "re-synced, old journal and lock kept"
    );
    let (_ahead, ahead_log) = journal_at(70);
    n42_consensus::VoteLogWriter::record_lock(
        &FileVoteLog::open(ahead_log.clone()).unwrap(),
        &old_lock,
    )
    .unwrap();
    let refusal = try_restart(state_dir.path(), &ahead_log)
        .err()
        .expect("a kept journal above the bundle's lock");
    assert!(
        refusal.contains("view 60") && refusal.contains("view 70"),
        "{refusal}"
    );
}

// ── Review of 9170936a (task 7): bypass by deletion, real kill -9 ───────────

/// Bypass: the guard's only evidence is the vote journal. Restore the old
/// snapshot (lock QC(14)) and delete `vote_log.bin` and `locked_qc.bin`: the
/// journal classifies as missing, `restart_lock` passes (R2 watermark = the
/// old snapshot's 14), and the node that commit-voted (16, C) signs a
/// Round-1 vote in 15 for B2, a block that does not extend C, justified by
/// QC(14). With a floor (AM43, Profile 1 after V14-1) the same lowered lock
/// signs a Round-1 vote in 21 for X justified by QC(14); the intact restart
/// (lock 16) signs neither.
#[tokio::test]
async fn review_deleting_both_journal_files_passes_the_guard_with_the_old_lock() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let (old, _, saved) = commit_vote_in_16(state_dir.path(), &vote_log).await;
    assert_eq!(load_vote_log(&vote_log).unwrap().last_commit_voted_view, 16);

    let run = |floor: Option<u64>| {
        let state_dir = state_dir.path().to_path_buf();
        let vote_log = vote_log.clone();
        async move {
            let mut orch = try_restart(&state_dir, &vote_log)?;
            let q14 = qc(&orch.engine, 14, P14);
            let mut votes = Vec::new();
            match floor {
                None => {
                    let b2 = B256::repeat_byte(0xB2);
                    let p = proposal(&orch.engine, 15, b2, q14);
                    event(&mut orch, ConsensusMessage::Proposal(p));
                    import(&mut orch, b2);
                    votes.extend(pump_votes(&mut orch).await.0);
                }
                Some(floor) => {
                    orch.engine.set_vote_floor(floor);
                    let nv = new_view(&orch.engine, floor, q14.clone());
                    event(&mut orch, ConsensusMessage::NewView(nv));
                    pump_votes(&mut orch).await;
                    let x = B256::repeat_byte(0x2A);
                    let p = proposal(&orch.engine, floor + 1, x, q14);
                    event(&mut orch, ConsensusMessage::Proposal(p));
                    import(&mut orch, x);
                    votes.extend(pump_votes(&mut orch).await.0);
                }
            }
            Ok::<_, String>((orch.engine.locked_qc().view, votes))
        }
    };

    // As written (lock 16, journal 16): no vote in either case.
    for floor in [None, Some(20)] {
        Disk::write(
            &saved.snapshot,
            saved.lock.as_deref(),
            &saved.journal,
            state_dir.path(),
            &vote_log,
        );
        let (lock, votes) = run(floor).await.expect("as written");
        assert_eq!(lock, 16);
        assert!(votes.is_empty(), "intact, floor {floor:?}: {votes:?}");
    }

    // An older snapshot as a live node writes it at 15 once its durable lock
    // is QC(14) (`build_snapshot` persists `durable_locked_qc`): the
    // harness's `before` snapshot with that lock. Restored, and both
    // journal files deleted.
    let state = state_dir.path().join("consensus_state.json");
    let rollback = {
        std::fs::write(&state, &old.snapshot).unwrap();
        let mut snapshot = load_consensus_state(&state).unwrap().unwrap();
        let (engine, _rx) = {
            let dir = tempfile::tempdir().unwrap();
            engine_at(
                15,
                QuorumCertificate::genesis(),
                0,
                0,
                &dir.path().join("v"),
            )
        };
        snapshot.locked_qc = qc(&engine, 14, P14);
        assert_eq!(
            (snapshot.last_commit_voted_view, snapshot.current_view),
            (14, 15)
        );
        persistence::save_consensus_state(&state, &snapshot).unwrap();
        std::fs::read(&state).unwrap()
    };
    for (floor, expected) in [(None, vec![15u64]), (Some(20), vec![21u64])] {
        Disk::write(&rollback, None, &saved.journal, state_dir.path(), &vote_log);
        std::fs::remove_file(&vote_log).unwrap();
        assert_eq!(
            persistence::classify_journal(&vote_log).unwrap(),
            persistence::JournalState::Missing
        );
        // main.rs: a non-Profile-1 start (abstain_path false) gets no floor
        // without the operator's; a Profile-1 validator abstains until one.
        assert_eq!(
            persistence::plan_vote_floor(persistence::JournalState::Missing, None, false),
            persistence::VoteFloorPlan::None
        );
        assert_eq!(
            persistence::plan_vote_floor(persistence::JournalState::Missing, None, true),
            persistence::VoteFloorPlan::Abstain
        );
        let (lock, votes) = run(floor).await.expect("the guard passes");
        assert_eq!(lock, 14, "the lock is back below CommitVote(16)");
        assert_eq!(votes, expected, "floor {floor:?}");
    }
}

/// gov5 -> Rust cutover (`n42-bootstrap --consensus-state-out`,
/// devlog-142): a v1 HotStuff state has no vote clocks, so the tool sets
/// both watermarks to the current view (`bootstrap_main.rs` 130-139) and
/// keeps gov5's lock, which is below the current view. The first start has
/// that snapshot, no journal and no `locked_qc.bin`; the guard refuses it.
/// The tool's own v2 fixture (lock 3, R2 7) is refused the same way. The
/// snapshot fields are the ones `snapshot_from_gov5_state` writes. Since
/// ce2aec0c the tool itself refuses to write such state (and any Profile-1
/// genesis), so the guard is the second line here.
#[test]
fn review_a_gov5_v1_cutover_snapshot_is_refused() {
    let (engine, _rx) = {
        let dir = tempfile::tempdir().unwrap();
        engine_at(
            10,
            QuorumCertificate::genesis(),
            0,
            0,
            &dir.path().join("v"),
        )
    };
    let lock = qc(&engine, 3, P14);
    // v1: current view 9, both watermarks := current view.
    let v1_lcvv = 9u64.max(lock.view);
    let refusal = persistence::restart_lock(lock.clone(), None, v1_lcvv).unwrap_err();
    assert!(
        refusal.contains("view 3") && refusal.contains("view 9"),
        "{refusal}"
    );
    // The v2 fixture of `preserves_v2_vote_clocks_above_committed_qc`: R2 7.
    assert!(persistence::restart_lock(lock, None, 7).is_err());
}

// ── kill -9 ─────────────────────────────────────────────────────────────────

const K9_ROLE: &str = "N42_REVIEW_K9_CHILD_DIR";
const K9_PAUSE_VIEW: &str = "N42_REVIEW_K9_PAUSE_VIEW";
const K9_PAUSE_AT: &str = "N42_REVIEW_K9_PAUSE_AT";
const K9_MARKER: &str = "paused";
/// Child option: start on a snapshot alone (no vote log, no `locked_qc.bin`),
/// the AM43 "missing journal" start, so the first vote is the CommitVote.
const K9_FRESH: &str = "N42_REVIEW_K9_FRESH";
/// review2 child option (with `K9_FRESH`): main.rs's order, the vote log
/// opened (32 zero bytes) before the journal-open marker is written.
const K9_MAIN_ORDER: &str = "N42_REVIEW2_K9_MAIN_ORDER";
/// review2 child option (with `K9_MAIN_ORDER`): park just `before` or
/// `after` `record_journal_open`.
const K9_PARK_MARK: &str = "N42_REVIEW2_K9_PARK_MARK";
/// review2 child option (with `K9_FRESH`): the snapshot already carries
/// vote clocks (R1 = R2 = 14) and the lock QC(14) it names, but no journal
/// exists (a plan-`None` start of a member whose journal is missing beside a
/// snapshot with non-zero clocks; the delta review's narrowed shape).
const K9_CLOCKED: &str = "N42_REVIEW2_K9_CLOCKED";

/// The real file I/O, except that it can park the process inside the R2
/// watermark write of one view: before the `pwrite` (the lock is already
/// renamed into place and its directory synced) or after the `fdatasync`
/// of the watermark. The parent kills it there with SIGKILL.
#[derive(Debug)]
struct ParkingIo {
    view: Option<u64>,
    after: bool,
    marker: std::path::PathBuf,
}

impl ParkingIo {
    fn park(&self) -> ! {
        std::fs::write(&self.marker, b"").unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}

impl crate::view_entry::JournalIo for ParkingIo {
    fn write_at(
        &self,
        file: crate::view_entry::JournalFile,
        handle: &mut std::fs::File,
        offset: u64,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let r2 = |b: &[u8]| {
            file == crate::view_entry::JournalFile::VoteLog
                && offset == 8
                && <[u8; 8]>::try_from(b).ok().map(u64::from_le_bytes) == self.view
        };
        if r2(bytes) && !self.after {
            self.park();
        }
        handle.seek(SeekFrom::Start(offset))?;
        handle.write_all(bytes)?;
        if r2(bytes) && self.after {
            handle.sync_data()?;
            self.park();
        }
        Ok(())
    }
}

/// The child: a live member from view 15 (durable lock QC(14)), one
/// CommitVote per view through the real `FileVoteLog` and orchestrator save
/// path, TC(v) into v + 1, the snapshot saved every third view (it lags the
/// journal, as between commits on a live node). Runs until killed.
async fn k9_child(dir: &Path) {
    use n42_consensus::VoteLogWriter as _;
    let state = dir.join("consensus_state.json");
    let vote_log = dir.join("vote_log.bin");
    let view = std::env::var(K9_PAUSE_VIEW)
        .ok()
        .map(|v| v.parse().unwrap());
    let after = std::env::var(K9_PAUSE_AT).is_ok_and(|v| v == "after");
    let fresh = std::env::var(K9_FRESH).is_ok();
    if !fresh {
        // A member that has voted before: R1 14 and R2 14 journalled.
        let mut seed = [0u8; 32];
        seed[..8].copy_from_slice(&14u64.to_le_bytes());
        seed[8..16].copy_from_slice(&14u64.to_le_bytes());
        std::fs::write(&vote_log, seed).unwrap();
    } else if std::env::var(K9_MAIN_ORDER).is_err() {
        // main.rs on a missing journal with plan `None`: the journal-open
        // marker, durable before consensus starts.
        assert_eq!(
            persistence::classify_journal(&vote_log).unwrap(),
            persistence::JournalState::Missing
        );
        persistence::record_journal_open(&vote_log).unwrap();
    }
    let io = Arc::new(ParkingIo {
        view,
        after,
        marker: dir.join(K9_MARKER),
    });
    let main_order = fresh && std::env::var(K9_MAIN_ORDER).is_ok();
    if main_order {
        // review2: main.rs's own order: classify (2950), FileVoteLog::open
        // (2969, creates the 32-byte all-zero log), then the marker (4862).
        assert_eq!(
            persistence::classify_journal(&vote_log).unwrap(),
            persistence::JournalState::Missing
        );
    }
    let log = Arc::new(FileVoteLog::open_with_io(vote_log.clone(), io.clone()).unwrap());
    if main_order {
        let park_mark = std::env::var(K9_PARK_MARK).ok();
        if park_mark.as_deref() == Some("before") {
            io.park();
        }
        log.mark_journal_open().unwrap();
        if park_mark.as_deref() == Some("after") {
            io.park();
        }
    }
    let (output_tx, rx) = mpsc::channel(256);
    // A fresh member (no journal) has no vote clocks: a snapshot claiming
    // CommitVote 14 beside the genesis lock is the state the lock-journal
    // guard refuses, and a kill right after the first snapshot save left
    // exactly that (CI e7f55387, sweep iteration 16).
    let clocked = fresh && std::env::var(K9_CLOCKED).is_ok();
    let clocks = if fresh && !clocked { 0 } else { 14 };
    // The clocked shape names its lock in the snapshot: QC(14), built with a
    // scratch engine's signing profile (its own scratch vote log).
    let snapshot_lock = if clocked {
        let (scratch, _rx) = engine_at(
            15,
            QuorumCertificate::genesis(),
            0,
            0,
            &dir.join("scratch_vote_log.bin"),
        );
        qc(&scratch, 14, P14)
    } else {
        QuorumCertificate::genesis()
    };
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(ME),
        test_key(ME),
        EpochManager::new(vset()),
        60_000,
        120_000,
        output_tx,
        15,
        snapshot_lock,
        QuorumCertificate::genesis(),
        0,
        clocks,
        clocks,
        log.clone(),
    );
    engine.enable_h2_v4_signing(n42_primitives::consensus::H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x42),
    });
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    let mut orch = service(engine, rx, &state);
    if !fresh {
        log.record_lock(&qc(&orch.engine, 14, P14)).unwrap();
    }
    orch.save_consensus_state();
    for v in 15u64.. {
        let mut block = [0u8; 32];
        block[..8].copy_from_slice(&v.to_be_bytes());
        block[31] = 0xEE;
        let block = B256::from(block);
        import(&mut orch, block);
        let q = qc(&orch.engine, v, block);
        event(
            &mut orch,
            ConsensusMessage::PrepareQC(PrepareQC {
                view: v,
                block_hash: block,
                qc: q.clone(),
            }),
        );
        assert_eq!(pump(&mut orch).await, vec![v], "CommitVote({v})");
        if v % 3 == 0 {
            orch.save_consensus_state();
        }
        let nv = new_view(&orch.engine, v, q);
        event(&mut orch, ConsensusMessage::NewView(nv));
        pump(&mut orch).await;
        assert_eq!(orch.engine.current_view(), v + 1);
    }
}

/// What main.rs decides on the files a kill left: the journal classifies,
/// and `restart_lock` takes the snapshot's lock, `locked_qc.bin` and
/// max(snapshot R2, journal R2). `None`: killed before the first snapshot.
fn k9_restart(dir: &Path) -> Option<Result<(u64, u64), String>> {
    let vote_log = dir.join("vote_log.bin");
    let snapshot = load_consensus_state(&dir.join("consensus_state.json"))
        .map_err(|e| e.to_string())
        .transpose()?;
    Some((|| {
        let snapshot = snapshot?;
        let journal = persistence::classify_journal(&vote_log).map_err(|e| e.to_string())?;
        let record = load_vote_log(&vote_log).map_err(|e| e.to_string())?;
        let durable = load_durable_lock(&vote_log).map_err(|e| e.to_string())?;
        // main.rs `hold_votes_through_restart` (§5.1(b)): a marked all-zero
        // vote log beside a durable lock.
        let hold = journal == persistence::JournalState::Missing
            && durable.is_some()
            && persistence::load_journal_open(&vote_log).map_err(|e| e.to_string())?;
        let lcvv = snapshot
            .last_commit_voted_view
            .max(record.last_commit_voted_view);
        let lock = persistence::restart_lock(snapshot.locked_qc, durable, lcvv)?;
        // The restart itself (the harness's mirror of main.rs) builds, then
        // takes the restart view and, on the §5.1(b) shape, holds every vote
        // through it, journalled before the node runs.
        let mut service = try_restart(dir, &vote_log)?;
        let restart = service.restore_restart_view().map_err(|e| e.to_string())?;
        if hold {
            let floor = service
                .hold_votes_through(restart.view)
                .map_err(|e| e.to_string())?;
            assert!(
                floor >= restart.view,
                "held through {floor} < restart view {}",
                restart.view
            );
            let journalled = load_vote_log(&vote_log).map_err(|e| e.to_string())?;
            assert!(
                journalled.vote_floor >= restart.view,
                "the hold is journalled before the node runs"
            );
        }
        drop(service);
        Ok((lock.view, lcvv))
    })())
}

/// A real `kill -9` of a process mid-run, at random times and parked at the
/// two points around the R2 watermark write: no kill leaves files the guard
/// refuses, and the restarted lock is never below the R2 watermark.
/// Process death, not power loss: the page cache survives, so this checks
/// the write order, not fsync durability.
#[tokio::test]
async fn review_kill9_during_commit_votes_never_leaves_a_refused_start() {
    if let Ok(dir) = std::env::var(K9_ROLE) {
        k9_child(Path::new(&dir)).await;
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let name = "orchestrator::tests::r2_after_r1_restart::review_kill9_during_commit_votes_never_leaves_a_refused_start";
    let iterations: u64 = std::env::var("N42_REVIEW_K9_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = |bound: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % bound
    };
    let (mut window, mut checked, mut early) = (0u64, 0u64, 0u64);
    let mut max_lcvv = 0u64;
    for i in 0..iterations {
        let dir = tempfile::tempdir().unwrap();
        let mode = i % 3; // 0 random, 1 parked before the R2 write, 2 after it
        let mut cmd = std::process::Command::new(&exe);
        cmd.args([name, "--exact", "--nocapture", "--test-threads", "1"])
            .env(K9_ROLE, dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let pause_view = 15 + next(25);
        if mode != 0 {
            cmd.env(K9_PAUSE_VIEW, pause_view.to_string());
            cmd.env(K9_PAUSE_AT, if mode == 1 { "before" } else { "after" });
        }
        let mut child = cmd.spawn().unwrap();
        if mode == 0 {
            std::thread::sleep(std::time::Duration::from_millis(50 + next(1500)));
        } else {
            let marker = dir.path().join(K9_MARKER);
            let start = std::time::Instant::now();
            while !marker.exists() {
                assert!(
                    start.elapsed().as_secs() < 120,
                    "child never reached view {pause_view}"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();
        match k9_restart(dir.path()) {
            None => early += 1,
            Some(Err(refusal)) => {
                panic!("iteration {i} (mode {mode}, view {pause_view}): refused: {refusal}")
            }
            Some(Ok((lock, lcvv))) => {
                assert!(lock >= lcvv, "iteration {i}: lock {lock} < R2 {lcvv}");
                if mode == 1 {
                    assert_eq!(
                        (lock, lcvv),
                        (pause_view, pause_view - 1),
                        "parked before R2({pause_view})"
                    );
                }
                if mode == 2 {
                    assert_eq!(
                        (lock, lcvv),
                        (pause_view, pause_view),
                        "parked after R2({pause_view})"
                    );
                }
                if lock > lcvv {
                    window += 1;
                }
                max_lcvv = max_lcvv.max(lcvv);
                checked += 1;
            }
        }
    }
    eprintln!(
        "kill -9: {iterations} kills, {checked} restarts checked, {early} before the first snapshot, \
         {window} with the lock written and the R2 record not, highest R2 watermark {max_lcvv}"
    );
}

/// Spawns the kill -9 child of the test above, parks it before the R2
/// write of `view`, kills it, and returns its state directory.
fn k9_kill_parked(fresh: bool, view: u64, after: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let name = "orchestrator::tests::r2_after_r1_restart::review_kill9_during_commit_votes_never_leaves_a_refused_start";
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([name, "--exact", "--nocapture", "--test-threads", "1"])
        .env(K9_ROLE, dir.path())
        .env(K9_PAUSE_VIEW, view.to_string())
        .env(K9_PAUSE_AT, if after { "after" } else { "before" })
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if fresh {
        cmd.env(K9_FRESH, "1");
    }
    let mut child = cmd.spawn().unwrap();
    let start = std::time::Instant::now();
    while !dir.path().join(K9_MARKER).exists() {
        assert!(start.elapsed().as_secs() < 120, "child never parked");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    dir
}

/// Formerly a false refusal from a real kill -9 (AM43 rule 5): a member
/// started on a snapshot alone (AM43 "missing journal", plan `None`: an
/// observer, a non-Profile-1 node or a one-member set, no operator floor)
/// whose first vote after the start is a CommitVote. The lock is renamed
/// into place before the R2 record (AM35), so a kill between the two leaves
/// `locked_qc.bin` beside an all-zero vote log. With the journal-open marker
/// that start wrote, the restart classifies as missing and keeps the lock
/// (15); without the marker (a truly partial journal) it is still refused,
/// and so it is when the vote log itself is gone (the marker goes with it).
/// The same files a moment later (killed after the R2 write) start.
#[test]
fn review_kill9_between_the_lock_and_the_first_r2_record_restarts() {
    let parked = k9_kill_parked(true, 15, false);
    let vote_log = parked.path().join("vote_log.bin");
    assert!(load_vote_log(&vote_log).unwrap().is_empty());
    assert_eq!(
        load_durable_lock(&vote_log).unwrap().map(|qc| qc.view),
        Some(15)
    );
    assert_eq!(
        persistence::classify_journal(&vote_log).unwrap(),
        persistence::JournalState::Missing
    );
    assert_eq!(k9_restart(parked.path()).unwrap(), Ok((15, 0)));

    // The marker lives in the vote log: the all-zero 32-byte log without it.
    std::fs::write(&vote_log, [0u8; 32]).unwrap();
    let refusal = persistence::classify_journal(&vote_log)
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("partial (AM43)"), "{refusal}");

    std::fs::remove_file(&vote_log).unwrap();
    assert!(persistence::classify_journal(&vote_log).is_err());

    let later = k9_kill_parked(true, 15, true);
    assert!(k9_restart(later.path()).unwrap().is_ok());
}

/// The marker cannot outlive the vote log: a plan-None member that started
/// with the marker and then commit-voted (R2 watermark in the marked log,
/// `locked_qc.bin` beside it) whose vote log is later lost or deleted is
/// refused, as before the marker; it never starts again as "missing" and
/// re-votes in views it voted in.
#[test]
fn a_voted_marked_member_whose_vote_log_is_removed_is_refused() {
    let killed = k9_kill_parked(true, 17, true);
    let vote_log = killed.path().join("vote_log.bin");
    assert!(persistence::load_journal_open(&vote_log).unwrap());
    let record = load_vote_log(&vote_log).unwrap();
    assert_eq!(record.last_commit_voted_view, 17);
    assert!(k9_restart(killed.path()).unwrap().is_ok());

    std::fs::remove_file(&vote_log).unwrap();
    assert!(!persistence::load_journal_open(&vote_log).unwrap());
    let refusal = persistence::classify_journal(&vote_log)
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("partial (AM43)"), "{refusal}");
}

/// Formerly the same refusal without any crash: a snapshot-only start whose
/// plan writes nothing to the vote log (plan `None`), then a Decide above
/// the lock. `advance_durable_lock_on_commit` writes `locked_qc.bin` (AM35)
/// though this node has voted nothing. With the journal-open marker the
/// start wrote (main.rs, plan `None` on a missing journal), a clean stop and
/// restart starts with the lock at 15; without it, it is still refused.
#[tokio::test]
async fn review_a_commit_without_a_vote_after_a_journal_free_start_restarts() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    // The snapshot a member had at 15 (lock QC(14), R2 14), no journal.
    {
        let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, &vote_log);
        let q14 = qc(&engine, 14, P14);
        let orch = service(engine, rx, &state_dir.path().join("consensus_state.json"));
        orch.save_consensus_state();
        let state = state_dir.path().join("consensus_state.json");
        let mut snapshot = load_consensus_state(&state).unwrap().unwrap();
        snapshot.locked_qc = q14;
        persistence::save_consensus_state(&state, &snapshot).unwrap();
    }
    let _ = std::fs::remove_file(&vote_log);
    let _ = std::fs::remove_file(persistence::durable_lock_path(&vote_log));
    assert_eq!(
        persistence::classify_journal(&vote_log).unwrap(),
        persistence::JournalState::Missing
    );
    assert_eq!(
        persistence::plan_vote_floor(persistence::JournalState::Missing, None, false),
        persistence::VoteFloorPlan::None
    );
    persistence::record_journal_open(&vote_log).unwrap();
    let mut orch = try_restart(state_dir.path(), &vote_log).expect("snapshot-only start");
    // Decide(15, X): a CommitQC(15) signed by 0, 1, 2, 4, 5.
    let x = B256::repeat_byte(0x15);
    import(&mut orch, x);
    let profile = orch.engine.signing_profile();
    let message = profile.commit_message(15, x, B256::ZERO);
    let mut collector = VoteCollector::new(15, x, u32::from(N));
    for i in [0u8, 1, 2, 4, 5] {
        collector
            .add_vote(u32::from(i), profile.sign(&test_key(i), &message))
            .unwrap();
    }
    let commit_qc = collector
        .build_qc_with_profile_message(&vset(), &message, profile)
        .unwrap();
    event(
        &mut orch,
        ConsensusMessage::Decide(n42_primitives::consensus::Decide {
            view: 15,
            block_hash: x,
            commit_qc,
            validator_changes_hash: B256::ZERO,
        }),
    );
    let (votes, _) = pump_votes(&mut orch).await;
    assert!(votes.is_empty(), "no vote: {votes:?}");
    orch.save_consensus_state();
    drop(orch);
    assert!(
        load_vote_log(&vote_log).unwrap().is_empty(),
        "nothing voted"
    );
    assert_eq!(
        load_durable_lock(&vote_log).unwrap().map(|qc| qc.view),
        Some(15)
    );
    assert_eq!(
        persistence::classify_journal(&vote_log).unwrap(),
        persistence::JournalState::Missing
    );
    let orch = try_restart(state_dir.path(), &vote_log).expect("the restart starts");
    assert_eq!(orch.engine.locked_qc().view, 15, "the lock is kept");
    drop(orch);

    // The marker lives in the vote log: the all-zero 32-byte log without it.
    std::fs::write(&vote_log, [0u8; 32]).unwrap();
    let refusal = persistence::classify_journal(&vote_log)
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("partial (AM43)"), "{refusal}");
}

// ── review2 (task 19): the journal-open marker inside vote_log.bin ──────────
//
// Tests written for the review of b1a4e950. They state the behaviour found,
// not a requirement: where a test asserts that a start passes, that is the
// finding, not an endorsement.

const REVIEW2_K9_TEST: &str = "orchestrator::tests::r2_after_r1_restart::review_kill9_during_commit_votes_never_leaves_a_refused_start";

/// Spawns the kill -9 child on a missing journal in main.rs's order
/// (classify, open the vote log, write the marker, then consensus), with
/// `envs`; waits for it to park (`sleep_ms` `None`) or sleeps `sleep_ms`,
/// then SIGKILLs it and returns its data directory.
fn review2_kill(envs: &[(&str, String)], sleep_ms: Option<u64>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        REVIEW2_K9_TEST,
        "--exact",
        "--nocapture",
        "--test-threads",
        "1",
    ])
    .env(K9_ROLE, dir.path())
    .env(K9_FRESH, "1")
    .env(K9_MAIN_ORDER, "1")
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().unwrap();
    let start = std::time::Instant::now();
    let mut longest = 0;
    loop {
        longest = longest.max(vote_log_len(dir.path()).unwrap_or(0));
        match sleep_ms {
            Some(ms) if start.elapsed().as_millis() >= u128::from(ms) => break,
            None if dir.path().join(K9_MARKER).exists() => break,
            _ => assert!(start.elapsed().as_secs() < 120, "child never parked"),
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    child.kill().unwrap(); // SIGKILL
    child.wait().unwrap();
    check_log_kept(dir.path(), longest);
    dir
}

fn vote_log_len(dir: &Path) -> Option<u64> {
    let meta = std::fs::metadata(dir.join("vote_log.bin"));
    meta.ok().map(|meta| meta.len())
}

/// After a kill: the vote log is not shorter than it was seen (`longest`), and
/// one of under 32 bytes is alone in its directory, so it never held a record:
/// the kill fell between the creation of the file and its first bytes.
fn check_log_kept(dir: &Path, longest: u64) {
    let len = vote_log_len(dir);
    assert!(
        len.unwrap_or(0) >= longest,
        "the vote log had {longest} bytes, now {len:?}"
    );
    if len.is_some_and(|len| len < 32) {
        let beside: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "vote_log.bin")
            .collect();
        assert!(beside.is_empty(), "a vote log of {len:?} beside {beside:?}");
    }
}

/// The check of the kill tests is red for a log that lost what it held.
#[test]
fn a_vote_log_that_became_shorter_is_seen() {
    let red = |dir: &Path, longest| {
        let check = std::panic::AssertUnwindSafe(|| check_log_kept(dir, longest));
        std::panic::catch_unwind(check).is_err()
    };
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("vote_log.bin");
    assert!(!red(dir.path(), 0), "no log yet");
    std::fs::write(&log, []).unwrap();
    assert!(!red(dir.path(), 0), "created, nothing written");
    assert!(red(dir.path(), 32), "emptied");
    std::fs::write(dir.path().join("locked_qc.bin"), [1]).unwrap();
    assert!(red(dir.path(), 0), "empty beside a lock");
    std::fs::write(&log, [0; 32]).unwrap();
    assert!(!red(dir.path(), 32), "kept");
    assert!(red(dir.path(), 40), "cut");
    std::fs::remove_file(&log).unwrap();
    assert!(red(dir.path(), 32), "gone");
}

/// What one start of main.rs does with the files: classify the journal
/// (2950; an error is the refusal), open the vote log (2969), write the
/// marker on a missing journal (plan `None`, 4862), then the restore branch
/// when a snapshot exists (`k9_restart`: `restart_lock` and the harness's
/// restart). Returns the classification, the vote log's length after the
/// start and the restored (lock view, R2 watermark) when a snapshot exists.
#[allow(clippy::type_complexity)]
fn review2_start(
    dir: &Path,
) -> Result<(persistence::JournalState, u64, Option<(u64, u64)>), String> {
    let vote_log = dir.join("vote_log.bin");
    let journal = persistence::classify_journal(&vote_log).map_err(|e| e.to_string())?;
    drop(FileVoteLog::open(vote_log.clone()).map_err(|e| e.to_string())?);
    if journal == persistence::JournalState::Missing {
        persistence::record_journal_open(&vote_log).map_err(|e| e.to_string())?;
    }
    let len = std::fs::metadata(&vote_log).unwrap().len();
    let restored = match k9_restart(dir) {
        None => None,
        Some(result) => Some(result?),
    };
    Ok((journal, len, restored))
}

/// Task 19 question 2: a real kill -9 parked at each point from the marker
/// to the first R2 record, in main.rs's order, then two starts each. No
/// point is refused, every restart keeps the lock at or above the R2
/// watermark, and the marker is never lost by a start.
#[test]
fn review2_kill9_at_each_point_from_the_marker_to_the_first_r2_record_restarts() {
    use persistence::JournalState::{Missing, Present};
    let lock_of = |dir: &Path| {
        load_durable_lock(&dir.join("vote_log.bin"))
            .unwrap()
            .map(|qc| qc.view)
    };
    let open_of = |dir: &Path| persistence::load_journal_open(&dir.join("vote_log.bin")).unwrap();
    let len_of = |dir: &Path| std::fs::metadata(dir.join("vote_log.bin")).unwrap().len();

    // 1. Vote log opened (32 zero bytes), marker not yet written.
    let d = review2_kill(&[(K9_PARK_MARK, "before".into())], None);
    assert_eq!(
        (len_of(d.path()), open_of(d.path()), lock_of(d.path())),
        (32, false, None)
    );
    for _ in 0..2 {
        assert_eq!(review2_start(d.path()).unwrap(), (Missing, 40, None));
    }

    // 2. Marker written and synced, nothing else yet.
    let d = review2_kill(&[(K9_PARK_MARK, "after".into())], None);
    assert_eq!(
        (len_of(d.path()), open_of(d.path()), lock_of(d.path())),
        (40, true, None)
    );
    for _ in 0..2 {
        assert_eq!(review2_start(d.path()).unwrap(), (Missing, 40, None));
    }

    // 3. First CommitVote: lock QC(15) renamed into place, R2 record not
    //    written (the former review-B window).
    let d = review2_kill(
        &[(K9_PAUSE_VIEW, "15".into()), (K9_PAUSE_AT, "before".into())],
        None,
    );
    assert_eq!(
        (len_of(d.path()), open_of(d.path()), lock_of(d.path())),
        (40, true, Some(15))
    );
    assert!(
        load_vote_log(&d.path().join("vote_log.bin"))
            .unwrap()
            .is_empty()
    );
    // The first start holds every vote through the restart view (§5.1(b))
    // and journals that floor, so the second start finds a journal: the
    // floor, no vote records, the lock still at 15.
    assert_eq!(
        review2_start(d.path()).unwrap(),
        (Missing, 40, Some((15, 0)))
    );
    let (journal, len, restored) = review2_start(d.path()).unwrap();
    assert!(
        matches!(journal, Present(r) if r.vote_floor >= 16
            && r.last_voted_view == 0
            && r.last_commit_voted_view == 0),
        "{journal:?}"
    );
    assert_eq!((len, restored), (40, Some((15, 0))));

    // 4. First R2 record written and synced (not yet signed out).
    let d = review2_kill(
        &[(K9_PAUSE_VIEW, "15".into()), (K9_PAUSE_AT, "after".into())],
        None,
    );
    assert_eq!(
        (len_of(d.path()), open_of(d.path()), lock_of(d.path())),
        (40, true, Some(15))
    );
    for _ in 0..2 {
        let (journal, len, restored) = review2_start(d.path()).unwrap();
        assert!(
            matches!(journal, Present(r) if r.last_commit_voted_view == 15),
            "{journal:?}"
        );
        assert_eq!((len, restored), (40, Some((15, 15))));
    }

    // 5. The second CommitVote's lock written, its R2 record not.
    let d = review2_kill(
        &[(K9_PAUSE_VIEW, "16".into()), (K9_PAUSE_AT, "before".into())],
        None,
    );
    for _ in 0..2 {
        let (journal, _, restored) = review2_start(d.path()).unwrap();
        assert!(
            matches!(journal, Present(r) if r.last_commit_voted_view == 15),
            "{journal:?}"
        );
        assert_eq!(restored, Some((16, 15)));
    }
}

/// Task 19 question 2, sweep: real kill -9 of a marked (plan `None`) start
/// at random times and parked at random points (marker, R2 of views 15-20),
/// each followed by two main.rs starts. `N42_REVIEW2_K9_ITERATIONS`
/// (default 40).
#[test]
fn review2_kill9_sweep_on_a_marked_start_never_refuses() {
    let iterations: u64 = std::env::var("N42_REVIEW2_K9_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let mut seed: u64 = 0xD1B5_4A32_D192_ED03;
    let mut next = |bound: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % bound
    };
    // counts: unmarked 32-byte log, marked without lock, marked + lock with an
    // empty log (the former B window), records present, no file at all.
    let (mut unmarked, mut marked_bare, mut window, mut present, mut none) = (0, 0, 0, 0, 0);
    let mut clocked = 0u64;
    let mut max_lcvv = 0u64;
    for i in 0..iterations {
        let mode = i % 5;
        let view = 15 + next(6);
        let d = match mode {
            0 => review2_kill(&[], Some(next(900))),
            1 => review2_kill(
                &[
                    (K9_PAUSE_VIEW, view.to_string()),
                    (K9_PAUSE_AT, "before".into()),
                ],
                None,
            ),
            2 => review2_kill(
                &[
                    (K9_PAUSE_VIEW, view.to_string()),
                    (K9_PAUSE_AT, "after".into()),
                ],
                None,
            ),
            3 => review2_kill(
                &[(
                    K9_PARK_MARK,
                    if next(2) == 0 { "before" } else { "after" }.into(),
                )],
                None,
            ),
            _ => {
                clocked += 1;
                review2_kill(
                    &[
                        (K9_CLOCKED, "1".into()),
                        (K9_PAUSE_VIEW, view.to_string()),
                        (
                            K9_PAUSE_AT,
                            if next(2) == 0 { "before" } else { "after" }.into(),
                        ),
                    ],
                    None,
                )
            }
        };
        let vote_log = d.path().join("vote_log.bin");
        match std::fs::metadata(&vote_log).map(|m| m.len()) {
            Err(_) => none += 1,
            // Killed between the two steps that create the log. A start takes it as lost.
            Ok(0) => unmarked += 1,
            Ok(len) => {
                let empty = load_vote_log(&vote_log).unwrap().is_empty();
                let lock = load_durable_lock(&vote_log).unwrap().is_some();
                match (len, empty, lock) {
                    (40, true, false) => marked_bare += 1,
                    (40, true, true) => window += 1,
                    (_, false, _) => present += 1,
                    _ => unmarked += 1,
                }
            }
        }
        for start in 0..2 {
            match review2_start(d.path()) {
                Err(refusal) => {
                    panic!(
                        "iteration {i} (mode {mode}, view {view}), start {start}: refused: {refusal}"
                    )
                }
                Ok((_, len, restored)) => {
                    assert_eq!(len, 40, "iteration {i}: the marker survives every start");
                    if let Some((lock, lcvv)) = restored {
                        assert!(lock >= lcvv, "iteration {i}: lock {lock} < R2 {lcvv}");
                        max_lcvv = max_lcvv.max(lcvv);
                    }
                }
            }
        }
    }
    eprintln!(
        "review2 kill -9: {iterations} kills; states: no log {none}, unmarked 32-byte {unmarked}, \
         marked no lock {marked_bare}, marked+lock+empty {window}, records present {present}; \
         clocked snapshot (R1 = R2 = 14, lock QC(14), no journal) {clocked}; \
         highest R2 watermark {max_lcvv}; every state restarted twice"
    );
    assert!(clocked > 0, "the clocked snapshot shape ran");
}

/// Task 19 question 1: the vote log's damaged shapes, against a durable lock
/// (and without one). Synthetic files, not produced by a kill: a torn marker
/// (40 bytes, the mark zero) is what a power loss could leave if the size
/// reached disk before the data; kill -9 cannot produce it.
#[test]
fn review2_damaged_truncated_and_lost_logs() {
    use persistence::JournalState::{Missing, Present};
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let mut marked = [0u8; 40];
    marked[32..].copy_from_slice(b"N42OPEN1");
    // The bytes record_journal_open writes.
    persistence::record_journal_open(&vote_log).unwrap();
    assert_eq!(std::fs::read(&vote_log).unwrap(), marked);
    std::fs::remove_file(&vote_log).unwrap();
    let (engine, _rx) = engine_at(15, QuorumCertificate::genesis(), 0, 0, &vote_log);
    let q15 = qc(&engine, 15, P14);
    drop(engine);
    let classify =
        |bytes: Option<&[u8]>, lock: bool| -> Result<persistence::JournalState, String> {
            let _ = std::fs::remove_file(&vote_log);
            let _ = std::fs::remove_file(persistence::durable_lock_path(&vote_log));
            if lock {
                let log = FileVoteLog::open(vote_log.clone()).unwrap();
                n42_consensus::VoteLogWriter::record_lock(&log, &q15).unwrap();
                drop(log);
                std::fs::remove_file(&vote_log).unwrap();
            }
            if let Some(bytes) = bytes {
                std::fs::write(&vote_log, bytes).unwrap();
            }
            persistence::classify_journal(&vote_log).map_err(|e| e.to_string())
        };
    let voted = {
        let mut b = marked;
        b[..8].copy_from_slice(&18u64.to_le_bytes());
        b[8..16].copy_from_slice(&18u64.to_le_bytes());
        b
    };
    let mut torn = marked;
    torn[32..].copy_from_slice(&[0u8; 8]);

    // Lost.
    assert!(classify(None, true).is_err(), "lost log + lock: refused");
    assert_eq!(
        classify(None, false).unwrap(),
        Missing,
        "lost log, no lock: missing (variant A)"
    );
    // Marker damaged or torn: refused with or without a lock.
    assert!(classify(Some(&torn), true).is_err());
    assert!(
        classify(Some(&torn), false).is_err(),
        "torn marker, nothing voted: refused"
    );
    // Truncated: to 32 the marker is lost (refused beside a lock); to 36 the
    // length is invalid; to 0 the file reads as absent.
    assert!(classify(Some(&marked[..32]), true).is_err());
    assert!(classify(Some(&marked[..36]), true).is_err());
    assert!(classify(Some(&[]), true).is_err());
    // A voted, marked log truncated to an older format length loads as that
    // format (fields beyond it read 0).
    assert!(
        matches!(classify(Some(&voted[..32]), true).unwrap(), Present(r) if r.last_commit_voted_view == 18)
    );
    assert!(
        matches!(classify(Some(&voted[..16]), true).unwrap(), Present(r) if r.last_commit_voted_view == 18)
    );
    assert!(
        matches!(classify(Some(&voted[..8]), true).unwrap(), Present(r) if r.last_commit_voted_view == 18)
    );
    // The finding: the records zeroed (or an older marked copy restored)
    // with the marker intact beside the lock passes as a missing journal,
    // where the same zero records without the marker (the pre-fix 32-byte
    // log) are refused.
    assert_eq!(classify(Some(&marked), true).unwrap(), Missing);
    assert!(classify(Some(&[0u8; 32]), true).is_err());
}

/// main.rs's restore branch for a start whose journal classifies as
/// missing (the vote log's records all zero): the vote clocks come from the
/// snapshot alone, the lock is the higher copy, the view-entry record is
/// restored with `Missing`, and the restart view is entered
/// (`restore_restart_view`, main.rs 5476). As main.rs does, a marked log
/// beside a durable lock then holds votes through the restart view
/// (§5.1(b) ruling, `hold_votes_through`).
fn review2_restart_missing(state_dir: &Path, vote_log: &Path) -> (ConsensusService, u64) {
    let state = state_dir.join("consensus_state.json");
    let snapshot = load_consensus_state(&state).unwrap().expect("snapshot");
    let record = load_vote_log(vote_log).unwrap();
    assert!(record.is_empty());
    let durable = load_durable_lock(vote_log).unwrap();
    let hold = durable.is_some() && persistence::load_journal_open(vote_log).unwrap();
    let lvv = snapshot.last_voted_view.max(record.last_voted_view);
    let lcvv = snapshot
        .last_commit_voted_view
        .max(record.last_commit_voted_view);
    let lock = persistence::restart_lock(snapshot.locked_qc.clone(), durable, lcvv).unwrap();
    let (mut engine, rx) = engine_at(snapshot.current_view, lock, lvv, lcvv, vote_log);
    engine.set_proposal_floor(snapshot.current_view);
    engine.set_timeout_floor(record.last_timeout_view);
    let _ = crate::view_entry::restore_view_entry(
        &mut engine,
        vote_log,
        persistence::JournalState::Missing,
    );
    let mut orch = service(engine, rx, &state);
    let restart = orch.restore_restart_view().unwrap();
    if hold {
        assert!(orch.hold_votes_through(restart.view).unwrap() >= restart.view);
    }
    (orch, restart.view)
}

/// Task 19 questions 1 and 3: a plan-`None` member started with the marker,
/// commit-voted in 15, moved by TC(15) and TC(16) into 17 and signed a
/// Round-1 vote for X there (snapshot at 16). Its vote log is then replaced
/// by the 40-byte marked log of its own first start (an older copy; the
/// same bytes as its records zeroed, or any other plan-`None` member's
/// fresh log), `locked_qc.bin` and `view_entry.bin` kept. The start passes
/// as a missing journal, enters 17 again (from the view-entry record) with
/// the Round-1 clock back at the snapshot's, and signs a second Round-1
/// vote in 17, for Y. The pre-fix bytes (the 32-byte all-zero log beside
/// the lock) are refused. With the untouched log the same start does not
/// sign. Ruling (2026-12-14): the marked empty log beside the lock holds
/// votes through the restart view, so the rolled-back start signs nothing
/// in 17 either, and the floor is journalled.
#[tokio::test]
async fn review2_an_older_marked_log_beside_the_kept_lock_does_not_resign_round1() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let state = state_dir.path().join("consensus_state.json");
    // The snapshot a member had at 15 (lock QC(14), R1/R2 14), no journal.
    {
        let (engine, rx) = engine_at(15, QuorumCertificate::genesis(), 14, 14, &vote_log);
        let q14 = qc(&engine, 14, P14);
        let orch = service(engine, rx, &state);
        orch.save_consensus_state();
        let mut snapshot = load_consensus_state(&state).unwrap().unwrap();
        snapshot.locked_qc = q14;
        persistence::save_consensus_state(&state, &snapshot).unwrap();
    }
    let _ = std::fs::remove_file(&vote_log);
    let _ = std::fs::remove_file(persistence::durable_lock_path(&vote_log));
    assert_eq!(
        persistence::classify_journal(&vote_log).unwrap(),
        persistence::JournalState::Missing
    );
    drop(FileVoteLog::open(vote_log.clone()).unwrap());
    persistence::record_journal_open(&vote_log).unwrap();
    let first_start_copy = std::fs::read(&vote_log).unwrap();
    assert_eq!(first_start_copy.len(), 40);

    let (mut orch, view) = review2_restart_missing(state_dir.path(), &vote_log);
    assert_eq!(view, 15);
    let b15 = B256::repeat_byte(0x15);
    import(&mut orch, b15);
    let q15 = qc(&orch.engine, 15, b15);
    event(
        &mut orch,
        ConsensusMessage::PrepareQC(PrepareQC {
            view: 15,
            block_hash: b15,
            qc: q15.clone(),
        }),
    );
    assert_eq!(pump(&mut orch).await, vec![15], "CommitVote(15)");
    let nv = new_view(&orch.engine, 15, q15.clone());
    event(&mut orch, ConsensusMessage::NewView(nv));
    pump(&mut orch).await;
    assert_eq!(orch.engine.current_view(), 16);
    orch.save_consensus_state();
    let nv = new_view(&orch.engine, 16, q15.clone());
    event(&mut orch, ConsensusMessage::NewView(nv));
    pump(&mut orch).await;
    assert_eq!(orch.engine.current_view(), 17);
    let x = B256::repeat_byte(0x17);
    let y = B256::repeat_byte(0x71);
    let vote_17 = |orch: &mut ConsensusService, block: B256| {
        let p = proposal(&orch.engine, 17, block, q15.clone());
        let _ = orch
            .engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: block,
                parent_hash: b15,
            });
        event(orch, ConsensusMessage::Proposal(p));
    };
    vote_17(&mut orch, x);
    let (votes, _) = pump_votes(&mut orch).await;
    assert_eq!(votes, vec![17], "Round-1 vote for X in 17");
    drop(orch);
    let record = load_vote_log(&vote_log).unwrap();
    assert_eq!(
        (record.last_voted_view, record.last_commit_voted_view),
        (17, 15)
    );
    let voted_log = std::fs::read(&vote_log).unwrap();
    let snap = load_consensus_state(&state).unwrap().unwrap();
    eprintln!(
        "review2: snapshot view {} R1 {} R2 {}; journal R1 {} R2 {}",
        snap.current_view, snap.last_voted_view, snap.last_commit_voted_view, 17, 15
    );

    // Control: the untouched log. The harness's Present restart; no second
    // Round-1 vote in 17.
    {
        let mut orch = restart(state_dir.path(), &vote_log);
        let _ = orch.restore_restart_view().unwrap();
        let at = orch.engine.current_view();
        vote_17(&mut orch, y);
        let (votes, _) = pump_votes(&mut orch).await;
        assert!(votes.is_empty(), "control at view {at}: {votes:?}");
    }
    std::fs::write(&vote_log, &voted_log).unwrap();

    // Pre-fix bytes: the 32-byte all-zero log beside the lock is refused.
    std::fs::write(&vote_log, [0u8; 32]).unwrap();
    assert!(persistence::classify_journal(&vote_log).is_err());

    // The finding: the older marked copy beside the kept lock.
    std::fs::write(&vote_log, &first_start_copy).unwrap();
    assert_eq!(
        persistence::classify_journal(&vote_log).unwrap(),
        persistence::JournalState::Missing
    );
    persistence::record_journal_open(&vote_log).unwrap(); // main.rs: a no-op
    let (mut orch, view) = review2_restart_missing(state_dir.path(), &vote_log);
    eprintln!(
        "review2: restart view after the rollback {view}, lock {}",
        orch.engine.locked_qc().view
    );
    assert_eq!(orch.engine.locked_qc().view, 15, "the lock is kept");
    assert_eq!(view, 17, "back in 17");
    vote_17(&mut orch, y);
    let (votes, _) = pump_votes(&mut orch).await;
    assert!(votes.is_empty(), "no second Round-1 vote in 17: {votes:?}");
    // No CommitVote in 17 either (a PrepareQC for Y), and no proposal.
    let qy = qc(&orch.engine, 17, y);
    event(
        &mut orch,
        ConsensusMessage::PrepareQC(PrepareQC {
            view: 17,
            block_hash: y,
            qc: qy,
        }),
    );
    let (votes, commit_votes) = pump_votes(&mut orch).await;
    assert!(
        votes.is_empty() && commit_votes.is_empty(),
        "{votes:?} {commit_votes:?}"
    );
    assert!(orch.engine.vote_floor() >= 17);
    assert!(orch.engine.may_propose(17).is_err());
    drop(orch);
    // Journalled before consensus starts, and kept by the next start: the
    // journal reads as present and main.rs's plan is the floor.
    let record = load_vote_log(&vote_log).unwrap();
    assert_eq!(record.vote_floor, 17, "the hold is journalled");
    assert!(persistence::load_journal_open(&vote_log).unwrap());
    let journal = persistence::classify_journal(&vote_log).unwrap();
    assert!(matches!(journal, persistence::JournalState::Present(_)));
    assert_eq!(
        persistence::plan_vote_floor(journal, None, false),
        persistence::VoteFloorPlan::Floor(17)
    );
}

/// A member that commit-voted in view 14 on lock 14, both on disk, as a run
/// that stopped in view 15 leaves it.
async fn voted_in_14(state_dir: &Path, vote_log: &Path) -> (ConsensusService, QuorumCertificate) {
    use n42_consensus::VoteLogWriter;
    let (probe, _) = engine_at(1, QuorumCertificate::genesis(), 0, 0, vote_log);
    let q14 = qc(&probe, 14, P14);
    let log = FileVoteLog::open(vote_log.to_path_buf()).unwrap();
    log.record_lock(&q14).unwrap();
    log.record_vote(14).unwrap();
    log.record_commit_vote(14).unwrap();
    let (engine, rx) = engine_at(15, q14.clone(), 14, 14, vote_log);
    let orch = service(engine, rx, &state_dir.join("consensus_state.json"));
    orch.save_consensus_state();
    (orch, q14)
}

/// The member goes to `view` by a TC on `high` and gets a proposal there on that
/// certificate's block. Returns the Round-1 votes it signs.
async fn votes_in(orch: &mut ConsensusService, view: u64, high: QuorumCertificate) -> Vec<u64> {
    let next = new_view(&orch.engine, view - 1, high.clone());
    event(orch, ConsensusMessage::NewView(next));
    let block = B256::repeat_byte(0x77);
    let parent = high.block_hash;
    let p = proposal(&orch.engine, view, block, high);
    event(orch, ConsensusMessage::Proposal(p));
    let _ = orch
        .engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: block,
            parent_hash: parent,
        });
    pump_votes(orch).await.0
}

/// The start compares the lock with the last CommitVote only. Views left by
/// Timeout alone put the timeout view above the lock: the member starts, with
/// the snapshot from before the timeouts and with the one saved after them.
#[tokio::test]
async fn a_member_starts_after_timeouts_above_its_lock() {
    for saved_after in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let (mut orch, q14) = voted_in_14(dir.path(), &vote_log).await;
        for view in [15, 16] {
            for _ in 0..2 {
                orch.engine.on_timeout().unwrap();
                pump(&mut orch).await;
            }
            if view == 15 {
                let next = new_view(&orch.engine, 15, q14.clone());
                event(&mut orch, ConsensusMessage::NewView(next));
                pump(&mut orch).await;
            }
        }
        if saved_after {
            orch.save_shutdown_state();
        }
        drop(orch);
        let record = load_vote_log(&vote_log).unwrap();
        assert_eq!(record.last_timeout_view, 16);
        assert_eq!(record.last_commit_voted_view, 14);
        let mut restarted = try_restart(dir.path(), &vote_log).expect("it starts");
        assert_eq!(restarted.engine.locked_qc().view, 14);
        assert_eq!(restarted.engine.last_timeout_view(), 16);
        assert_eq!(votes_in(&mut restarted, 18, q14).await, vec![18]);
    }
}

/// An operator's vote floor far above the lock is journalled by one start, in
/// the order of main.rs. The next starts, without the floor given, are not
/// refused and keep it.
#[tokio::test]
async fn a_member_starts_after_an_operator_floor_above_its_lock() {
    use n42_consensus::VoteLogWriter;
    use persistence::VoteFloorPlan;
    const FLOOR: u64 = 500;
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let (_, q14) = voted_in_14(dir.path(), &vote_log).await;
    for (operator_floor, view) in [(Some(FLOOR), 501), (None, 502), (None, 503)] {
        let snapshot = load_consensus_state(&dir.path().join("consensus_state.json")).unwrap();
        let journal = persistence::classify_journal(&vote_log).unwrap();
        persistence::refuse_older_vote_log(&vote_log, operator_floor).unwrap();
        persistence::refuse_floor_for_lost_vote_log(&vote_log, operator_floor, snapshot.as_ref())
            .unwrap();
        persistence::begin_vote_floor_request(&vote_log, journal, operator_floor).unwrap();
        let plan = persistence::plan_vote_floor(journal, operator_floor, true);
        assert_eq!(plan, VoteFloorPlan::Floor(FLOOR));
        let log = FileVoteLog::open(vote_log.clone()).unwrap();
        log.record_vote_floor(FLOOR).unwrap();
        persistence::finish_vote_floor_request(&vote_log).unwrap();
        drop(log);
        let record = load_vote_log(&vote_log).unwrap();
        assert_eq!(
            (record.vote_floor, record.last_commit_voted_view),
            (FLOOR, 14)
        );
        let mut restarted = try_restart(dir.path(), &vote_log).expect("it starts");
        assert_eq!(restarted.engine.vote_floor(), FLOOR);
        assert_eq!(
            votes_in(&mut restarted, view, q14.clone()).await,
            vec![view]
        );
        restarted.save_shutdown_state();
    }
}

/// A member that has cast Round-1 votes and Timeouts only holds no lock file
/// yet: it starts, on the genesis lock.
#[tokio::test]
async fn a_member_starts_without_a_lock_file_before_its_first_commit_vote() {
    use n42_consensus::VoteLogWriter;
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let (engine, rx) = engine_at(1, QuorumCertificate::genesis(), 0, 0, &vote_log);
    let mut orch = service(engine, rx, &dir.path().join("consensus_state.json"));
    orch.save_consensus_state();
    let log = FileVoteLog::open(vote_log.clone()).unwrap();
    log.record_vote(1).unwrap();
    for _ in 0..3 {
        orch.engine.on_timeout().unwrap();
        pump(&mut orch).await;
    }
    drop(orch);
    let record = load_vote_log(&vote_log).unwrap();
    assert_eq!((record.last_voted_view, record.last_timeout_view), (1, 1));
    assert_eq!(record.last_commit_voted_view, 0);
    assert!(!persistence::durable_lock_path(&vote_log).exists());
    let mut restarted = try_restart(dir.path(), &vote_log).expect("it starts");
    assert_eq!(restarted.engine.locked_qc().view, 0);
    let q1 = qc(&restarted.engine, 1, P14);
    assert_eq!(votes_in(&mut restarted, 2, q1).await, vec![2]);
}

/// The vote log holds a CommitVote, the snapshot is older and the lock file is
/// gone: the start is refused, and nothing is written in the file's place.
#[tokio::test]
async fn a_member_without_its_lock_file_after_a_commit_vote_is_refused() {
    use n42_consensus::VoteLogWriter;
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let (orch, _) = voted_in_14(dir.path(), &vote_log).await;
    let q16 = qc(&orch.engine, 16, C);
    drop(orch);
    let log = FileVoteLog::open(vote_log.clone()).unwrap();
    log.record_lock(&q16).unwrap();
    log.record_vote(16).unwrap();
    log.record_commit_vote(16).unwrap();
    drop(log);
    let started = try_restart(dir.path(), &vote_log).expect("with the file it starts");
    assert_eq!(started.engine.locked_qc().view, 16);
    drop(started);
    let lock_file = persistence::durable_lock_path(&vote_log);
    std::fs::remove_file(&lock_file).unwrap();
    let refusal = try_restart(dir.path(), &vote_log).err().expect("refused");
    assert!(refusal.contains("view 16"), "{refusal}");
    assert!(!lock_file.exists());
}

/// The snapshot's own lock is high enough: a lost lock file is refused all the
/// same.
#[tokio::test]
async fn a_lost_lock_file_is_refused_beside_a_high_enough_snapshot_lock() {
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let (orch, q14) = voted_in_14(dir.path(), &vote_log).await;
    drop(orch);
    let snapshot = load_consensus_state(&dir.path().join("consensus_state.json"))
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.locked_qc, q14);
    std::fs::remove_file(persistence::durable_lock_path(&vote_log)).unwrap();
    let refusal = try_restart(dir.path(), &vote_log).err().expect("refused");
    assert!(refusal.contains("view 14"), "{refusal}");
}

/// Seven members, two of them faulty, commit block C in view 16 with three sound
/// signers. A fork from block 14 in view 23 gets the two sound members that did
/// not sign, and the faulty ones: four votes. A signer whose lock went back to
/// 14 would be the fifth, a quorum. It does not start.
#[tokio::test]
async fn a_signer_with_a_lowered_lock_would_complete_a_fork() {
    let state_dir = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();
    let vote_log = log_dir.path().join("vote_log.bin");
    let (old, _, voted) = commit_vote_in_16(state_dir.path(), &vote_log).await;
    let faulty = 2;
    let mut votes = faulty;
    for me in [0u8, 1] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, QuorumCertificate::genesis(), 0, 0, &log);
        let q14 = qc(&probe, 14, P14);
        let (engine, rx) = member_at(me, 15, q14.clone(), 14, 0, &log);
        let mut orch = service(engine, rx, &dir.path().join("consensus_state.json"));
        votes += votes_in(&mut orch, 23, q14).await.len();
    }
    assert_eq!(votes, 4);
    let q14 = {
        let (probe, _) = engine_at(1, QuorumCertificate::genesis(), 0, 0, &vote_log);
        qc(&probe, 14, P14)
    };
    for (snapshot, lock) in [
        (&old.snapshot, old.lock.as_deref()),
        (&old.snapshot, None),
        (&voted.snapshot, None),
    ] {
        Disk::write(snapshot, lock, &voted.journal, state_dir.path(), &vote_log);
        assert!(try_restart(state_dir.path(), &vote_log).is_err());
    }
    let quorum = vset().quorum_size();
    for (disk, fork) in [(&old, true), (&voted, false)] {
        Disk::write(
            &disk.snapshot,
            disk.lock.as_deref(),
            &voted.journal,
            state_dir.path(),
            &vote_log,
        );
        let mut signer = restart_unguarded(state_dir.path(), &vote_log);
        let with_signer = votes + votes_in(&mut signer, 23, q14.clone()).await.len();
        assert_eq!(with_signer >= quorum, fork);
    }
}

/// A Profile-1 start of member `me` as main.rs orders it, with or without a
/// snapshot, on the files in `dir`.
fn start(me: u8, dir: &Path) -> Result<ConsensusService, String> {
    let vote_log = dir.join("vote_log.bin");
    let state = dir.join("consensus_state.json");
    let snapshot = load_consensus_state(&state).unwrap();
    persistence::refuse_cut_vote_log(&vote_log).map_err(|error| error.to_string())?;
    let journal = persistence::classify_journal(&vote_log).map_err(|error| error.to_string())?;
    persistence::refuse_votes_without_snapshot(&vote_log, snapshot.as_ref())
        .map_err(|error| error.to_string())?;
    persistence::refuse_missing_lock_file(&vote_log)?;
    let journal = persistence::journal_beside_snapshot(journal, snapshot.as_ref());
    // A new directory gets the operator's floor 0.
    let floor = snapshot.is_none().then_some(0);
    persistence::refuse_older_vote_log(&vote_log, floor).map_err(|error| error.to_string())?;
    let log = FileVoteLog::open(vote_log.clone()).unwrap();
    let record = load_vote_log(&vote_log).unwrap();
    let durable = load_durable_lock(&vote_log).unwrap();
    let genesis = QuorumCertificate::genesis;
    let commit_view = record.last_commit_voted_view;
    let (view, lock) = match &snapshot {
        Some(snapshot) => (
            snapshot.current_view,
            persistence::restart_lock(snapshot.locked_qc.clone(), durable, commit_view)?,
        ),
        None => (1, durable.unwrap_or_else(genesis)),
    };
    let voted = record.last_voted_view;
    let (mut engine, rx) = member_at(me, view, lock, voted, commit_view, &vote_log);
    if let Some(snapshot) = &snapshot {
        engine.set_proposal_floor(snapshot.current_view);
    }
    engine.set_timeout_floor(record.last_timeout_view);
    if persistence::plan_vote_floor(journal, floor, true) == persistence::VoteFloorPlan::Abstain {
        engine.allow_floor_from_reports();
        persistence::begin_abstention(&mut engine, &log, &vote_log, 0, view).unwrap();
    }
    let mut orch = service(engine, rx, &state);
    orch.restore_restart_view().unwrap();
    orch.save_first_snapshot()
        .map_err(|error| error.to_string())?;
    Ok(orch)
}

/// The names and bytes of the files in `dir`.
fn files(dir: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.file_name(), std::fs::read(entry.path()).unwrap()))
        .collect();
    files.sort();
    files
}

/// A new directory; the member votes in view 1, as the leader or a follower, and
/// stops before anything but the vote wrote a file. It starts again and votes.
#[tokio::test]
async fn a_stop_after_the_first_vote_in_view_1_starts_again() {
    for me in [1u8, ME] {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let mut orch = start(me, dir.path()).unwrap();
        let b1 = B256::repeat_byte(0x11);
        let _ = orch
            .engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: b1,
                parent_hash: B256::repeat_byte(0x42),
            });
        if me == 1 {
            orch.engine
                .process_event(ConsensusEvent::BlockReady(b1, None))
                .unwrap();
        } else {
            let p = proposal(&orch.engine, 1, b1, QuorumCertificate::genesis());
            event(&mut orch, ConsensusMessage::Proposal(p));
        }
        assert_eq!(load_vote_log(&vote_log).unwrap().last_voted_view, 1, "{me}");
        drop(orch);

        let mut again = start(me, dir.path()).expect("it starts");
        assert_eq!(again.engine.last_voted_view(), 1);
        let q1 = qc(&again.engine, 1, b1);
        assert_eq!(votes_in(&mut again, 2, q1).await, vec![2], "{me}");
    }
}

/// A vote on record and no snapshot: the start is refused and writes nothing.
#[test]
fn votes_on_record_without_a_snapshot_are_refused_and_nothing_is_written() {
    use n42_consensus::VoteLogWriter;
    for commit in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let vote_log = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, QuorumCertificate::genesis(), 0, 0, &vote_log);
        let log = FileVoteLog::open(vote_log).unwrap();
        log.record_lock(&qc(&probe, 14, P14)).unwrap();
        log.record_vote(14).unwrap();
        if commit {
            log.record_commit_vote(14).unwrap();
        }
        drop((probe, log));
        let before = files(dir.path());
        let refusal = start(ME, dir.path()).err().expect("refused");
        assert!(refusal.contains("no consensus snapshot"), "{refusal}");
        assert_eq!(files(dir.path()), before);
    }
}

/// The first snapshot cannot be written: no start, and nothing was signed.
#[test]
fn a_first_snapshot_that_cannot_be_written_refuses_the_start() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("consensus_state.json.tmp")).unwrap();
    assert!(start(ME, dir.path()).is_err());
    let vote_log = dir.path().join("vote_log.bin");
    assert!(load_vote_log(&vote_log).unwrap().is_empty());
    std::fs::remove_dir(dir.path().join("consensus_state.json.tmp")).unwrap();
    assert!(start(ME, dir.path()).is_ok());
}

/// A stop between creating the vote log and filling it leaves 0 bytes: nothing is
/// recorded. A new directory starts and gets its snapshot; beside a snapshot the
/// log is lost and the member abstains; beside a lock file it is refused.
#[test]
fn an_empty_vote_log_records_nothing() {
    use n42_consensus::VoteLogWriter;
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let state = dir.path().join("consensus_state.json");
    std::fs::write(&vote_log, []).unwrap();
    // The network service counts such a start as one that may abstain.
    let journal = crate::persistence::classify_journal(&vote_log).unwrap();
    assert!(!journal.rules_out_abstention());
    let orch = start(ME, dir.path()).expect("it starts");
    assert!(!orch.engine.is_abstaining());
    assert!(state.exists());
    drop(orch);

    std::fs::write(&vote_log, []).unwrap();
    let orch = start(ME, dir.path()).expect("it starts");
    assert!(orch.engine.is_abstaining());
    drop(orch);
    // The same again, now with the record of that loss beside it.
    std::fs::write(&vote_log, []).unwrap();
    let orch = start(ME, dir.path()).expect("it starts");
    assert!(orch.engine.is_abstaining());
    let log = FileVoteLog::open(vote_log.clone()).unwrap();
    log.record_lock(&qc(&orch.engine, 14, P14)).unwrap();
    drop((orch, log));
    std::fs::write(&vote_log, []).unwrap();
    let before = files(dir.path());
    let refusal = start(ME, dir.path()).err().expect("refused");
    assert!(refusal.contains("partial"), "{refusal}");
    assert_eq!(files(dir.path()), before);
}

/// Only Timeouts on record and no snapshot: the member starts, gets the snapshot,
/// and keeps the timeout floor.
#[tokio::test]
async fn timeouts_on_record_without_a_snapshot_start_and_keep_their_floor() {
    use n42_consensus::VoteLogWriter;
    let dir = tempfile::tempdir().unwrap();
    let vote_log = dir.path().join("vote_log.bin");
    let log = FileVoteLog::open(vote_log.clone()).unwrap();
    log.record_timeout(1).unwrap();
    drop(log);
    let mut orch = start(ME, dir.path()).expect("it starts");
    let state = dir.path().join("consensus_state.json");
    let snapshot = load_consensus_state(&state).unwrap().expect("written");
    assert_eq!((snapshot.current_view, snapshot.last_voted_view), (1, 0));
    assert_eq!(orch.engine.last_timeout_view(), 1);
    let p = proposal(&orch.engine, 1, B, QuorumCertificate::genesis());
    event(&mut orch, ConsensusMessage::Proposal(p));
    import(&mut orch, B);
    assert!(
        pump_votes(&mut orch).await.0.is_empty(),
        "no vote in view 1"
    );
    let q1 = qc(&orch.engine, 1, P14);
    assert_eq!(votes_in(&mut orch, 2, q1).await, vec![2]);
}

/// An abstaining member signs nothing and gets no first snapshot.
#[test]
fn an_abstaining_member_writes_no_first_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("consensus_state.json");
    let vote_log = dir.path().join("vote_log.bin");
    let (mut engine, rx) = engine_at(1, QuorumCertificate::genesis(), 0, 0, &vote_log);
    engine.allow_floor_from_reports();
    engine.abstain_without_vote_floor();
    service(engine, rx, &state).save_first_snapshot().unwrap();
    assert!(!state.exists());
}

/// Before it takes a vote floor an abstaining member has its snapshot on disk, but
/// not beside a vote on record.
#[test]
fn an_abstaining_member_has_a_snapshot_before_its_floor_and_never_beside_a_vote() {
    for (voted, commit_voted) in [(0, 0), (5, 0), (0, 5)] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("consensus_state.json");
        let vote_log = dir.path().join("vote_log.bin");
        let (mut engine, rx) = engine_at(
            6,
            QuorumCertificate::genesis(),
            voted,
            commit_voted,
            &vote_log,
        );
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        let written = service(engine, rx, &state).snapshot_before_vote_floor();
        let sound = voted.max(commit_voted) == 0;
        assert_eq!((written.is_ok(), state.exists()), (sound, sound));
    }
}
