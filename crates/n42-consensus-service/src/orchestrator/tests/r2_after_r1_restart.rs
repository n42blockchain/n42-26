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
    let (output_tx, output_rx) = mpsc::channel(256);
    let lock_view = lock.view;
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
    assert!(
        try_restart(state_dir.path(), &kept_log).is_ok(),
        "re-synced, old journal kept"
    );
    let (_ahead, ahead_log) = journal_at(70);
    let refusal = try_restart(state_dir.path(), &ahead_log)
        .err()
        .expect("a kept journal above the bundle's lock");
    assert!(
        refusal.contains("view 60") && refusal.contains("view 70"),
        "{refusal}"
    );
}
