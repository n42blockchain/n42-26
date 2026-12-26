//! V14-1 through four in-process orchestrators (no libp2p: the commands one
//! node sends are handed to the others as network events). Node 0 starts
//! without its journal and abstains; the other three answer its rounds; its
//! floor VAT(N0) (W0 + 2 at tenure 1) is journalled over the "unknown"
//! marker and survives a restart.

use super::*;
use crate::persistence::{
    CheckedStart, FileVoteLog, StoredViews, VoteFloorPlan, begin_abstention, check_stored_views,
    classify_journal,
    load_durable_lock, load_durable_lock_record, load_vote_log, plan_vote_floor, record_new_key,
    refuse_floor_for_lost_vote_log,
};
use n42_consensus::{
    ConsensusEvent, EntryCertificate, JoinCertificate, LeaderSchedule, VOTE_FLOOR_UNKNOWN,
    VoteLogWriter,
};
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_network::view_report::{EnterRule, ReportCertKind, ViewReport, check_report};
use n42_primitives::consensus::{
    TimeoutCertificate, h2_v4_timeout_signing_message, h2_v4_vote_signing_message,
};

mod arrived;
mod halts;
mod given_floor;
mod handed;
mod lock_alone;
mod lost_records;
mod new_key;
mod unexplained_floor;
mod wait_log;
mod withheld_certificate;

const N: u8 = 4;

fn identity() -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x42),
    }
}

fn validator_set() -> ValidatorSet {
    let validators: Vec<_> = (0..N)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: test_key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&validators, 1)
}

/// A Vote-domain H2-v4 QC for `view`, signed by members 1, 2 and 3.
fn vote_qc(view: u64) -> QuorumCertificate {
    vote_qc_for(view, B256::repeat_byte(view as u8))
}

fn vote_qc_for(view: u64, block_hash: B256) -> QuorumCertificate {
    let message = h2_v4_vote_signing_message(identity(), view, block_hash);
    signed_without(0, &message, view, block_hash)
}

/// The certificate over `message` that everybody but `member` signed.
fn signed_without(member: u8, message: &[u8], view: u64, block_hash: B256) -> QuorumCertificate {
    let signatures: Vec<_> = others(member)
        .iter()
        .map(|i| test_key(*i).sign_h2_v4(message))
        .collect();
    let refs: Vec<_> = signatures.iter().collect();
    QuorumCertificate {
        view,
        block_hash,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..N).map(|i| i != member).collect(),
    }
}

/// The members beside `member`: a quorum.
fn others(member: u8) -> [u8; 3] {
    let others: Vec<u8> = (0..N).filter(|i| *i != member).collect();
    others.try_into().unwrap()
}

fn index_of(node: &Node) -> u8 {
    node.orch.engine.my_index() as u8
}

/// `qc` as the others signed it. A certificate that names a key which signed nothing in
/// its view stops the member of that key, so what comes to `node` here has the others'.
fn by_others(node: &Node, qc: &QuorumCertificate) -> QuorumCertificate {
    if qc.view == 0 {
        return qc.clone();
    }
    let message = h2_v4_vote_signing_message(identity(), qc.view, qc.block_hash);
    signed_without(index_of(node), &message, qc.view, qc.block_hash)
}

/// `tc` as the others signed it.
fn tc_by_others(node: &Node, tc: &TimeoutCertificate) -> TimeoutCertificate {
    let high_qc = by_others(node, &tc.high_qc);
    quorum_tc(tc.view, others(index_of(node)), high_qc)
}

struct Node {
    orch: ConsensusService,
    commands: mpsc::Receiver<NetworkCommand>,
    peer: PeerId,
    _outputs_tx: mpsc::Sender<NetworkEvent>,
    /// Requests for blocks go this way.
    priority: mpsc::Receiver<NetworkCommand>,
}

/// The service of a member with `engine`, under Profile 1's vote rules.
fn node(mut engine: ConsensusEngine, output_rx: mpsc::Receiver<EngineOutput>) -> Node {
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    let (cmd_tx, commands) = mpsc::channel(64);
    let (priority_tx, priority) = mpsc::channel(64);
    let (net_tx, net_rx) = mpsc::channel(64);
    let orch = ConsensusService::new(
        engine,
        Arc::new(NetworkHandle::new(cmd_tx, priority_tx)),
        net_rx,
        output_rx,
    )
    .with_h2_v4_participant(identity())
    .with_view_report();
    Node {
        orch,
        commands,
        peer: PeerId::random(),
        _outputs_tx: net_tx,
        priority,
    }
}

/// The snapshot-less start of `bin/n42-node` (AM43): a durable lock is kept;
/// without a journal the marker, then abstain.
fn abstaining_node(vote_log_path: &std::path::Path) -> Node {
    started_member(0, vote_log_path, None)
}

/// The check of an operator floor against the files beside the vote log, as
/// `bin/n42-node` makes it (`stored_view.rs`), under tenure 8.
fn floor_check(
    vote_log_path: &std::path::Path,
    operator_floor: Option<u64>,
) -> std::io::Result<CheckedStart> {
    let journal = classify_journal(vote_log_path)?;
    check_stored_views(vote_log_path, journal, operator_floor, true, || {
        let entry = crate::view_entry::load_view_entry(vote_log_path).certificate();
        let (certified, entered) = match &entry {
            Some(EntryCertificate::Qc(qc)) => (qc.view, qc.view + 1),
            Some(EntryCertificate::Tc(tc)) => {
                (tc.high_qc.view, tenure8().view_after_tc(tc.view, 0))
            }
            Some(EntryCertificate::Jc(jc)) => (0, jc.enter()),
            None => (0, 0),
        };
        let locked = load_durable_lock(vote_log_path)
            .unwrap()
            .map_or(0, |qc| qc.view);
        Ok(StoredViews {
            block: Some(certified.max(locked)).filter(|view| *view > 0),
            entered,
            ..Default::default()
        })
    })
}

/// CommitQC(`view`) for `block_hash`, signed by all but member 0.
fn commit_qc_for(view: u64, block_hash: B256) -> QuorumCertificate {
    commit_qc_without(0, view, block_hash)
}

fn commit_qc_without(member: u8, view: u64, block_hash: B256) -> QuorumCertificate {
    let message = n42_primitives::consensus::h2_v4_commit_signing_message(
        identity(),
        view,
        block_hash,
        B256::ZERO,
    );
    signed_without(member, &message, view, block_hash)
}

/// The Decide of `view` for `block_hash` comes in.
fn decide(node: &mut Node, view: u64, block_hash: B256) {
    let commit_qc = commit_qc_without(index_of(node), view, block_hash);
    node.orch
        .engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
            n42_primitives::consensus::Decide {
                view,
                block_hash,
                commit_qc,
                validator_changes_hash: B256::ZERO,
            },
        )))
        .unwrap();
}

/// A block of `view` is imported and committed. Returns its CommitQC.
fn commit(node: &mut Node, view: u64) -> QuorumCertificate {
    let block_hash = vote_qc(view).block_hash;
    node.orch
        .engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash,
            parent_hash: identity().genesis_hash,
        })
        .unwrap();
    decide(node, view, block_hash);
    commit_qc_without(index_of(node), view, block_hash)
}

/// The ticket that `node` asks for, when its end is due.
fn ticket(node: &mut Node) -> Option<u64> {
    node.orch.drive_abstention_end();
    std::iter::from_fn(|| node.priority.try_recv().ok())
        .filter_map(|command| match command {
            NetworkCommand::MarkArrivals { ticket } => Some(ticket),
            _ => None,
        })
        .last()
}

/// The floor that the member collected and doesn't sign by yet (ruling 52 (h)).
fn collected(node: &Node) -> Option<u64> {
    assert!(node.orch.engine.is_abstaining());
    node.orch.engine.collected_floor()
}

/// [`abstaining_node`] for member `index`, with the operator floor given.
fn started_member(index: u8, vote_log_path: &std::path::Path, operator_floor: Option<u64>) -> Node {
    started_member_with(index, vote_log_path, operator_floor, None)
}

fn started_member_with(
    index: u8,
    vote_log_path: &std::path::Path,
    operator_floor: Option<u64>,
    journal: Option<Arc<crate::block_journal::BlockJournal>>,
) -> Node {
    let given = crate::given_floor::given_floor_of_a_start(
        vote_log_path,
        classify_journal(vote_log_path).unwrap(),
        operator_floor, None)
    .unwrap();
    let operator_floor = given.beside(operator_floor);
    let checked = floor_check(vote_log_path, operator_floor).unwrap();
    given.record(vote_log_path).unwrap();
    let lock = load_durable_lock_record(vote_log_path).unwrap();
    let mut log = FileVoteLog::open(vote_log_path.to_path_buf()).unwrap();
    if let Some(journal) = journal {
        log = log.with_block_journal(journal);
    }
    let log = Arc::new(log);
    let (output_tx, output_rx) = mpsc::channel(64);
    // The views signed in come from the log, as at a start of the node.
    let record = load_vote_log(vote_log_path).unwrap();
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(index),
        test_key(index),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        1,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        log.clone(),
    );
    engine.set_timeout_floor(record.last_timeout_view);
    if let Some((qc, ext)) = lock {
        engine.restore_lock_without_snapshot(qc, ext);
    }
    crate::persistence::watch_own_key(&mut engine, vote_log_path).unwrap();
    match checked.hold(plan_vote_floor(checked.journal, operator_floor, true)) {
        VoteFloorPlan::Abstain => {
            engine.allow_floor_from_reports();
            begin_abstention(&mut engine, log.as_ref(), vote_log_path, 0, 0).unwrap();
        }
        VoteFloorPlan::Floor(floor) => {
            match floor {
                0 => log.mark_new_key().unwrap(),
                floor => log.record_vote_floor(floor).unwrap(),
            }
            engine.set_vote_floor(floor);
        }
        VoteFloorPlan::None => {}
    }
    node(engine, output_rx)
}

/// A responder in `view` holding `locked` (genesis or a verified QC).
fn responder(index: u8, view: u64, locked: QuorumCertificate) -> Node {
    let (output_tx, output_rx) = mpsc::channel(64);
    let engine = ConsensusEngine::with_recovered_state(
        u32::from(index),
        test_key(index),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        view,
        locked,
        QuorumCertificate::genesis(),
        0,
        0,
    );
    node(engine, output_rx)
}

fn drain(rx: &mut mpsc::Receiver<NetworkCommand>) -> Vec<NetworkCommand> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// Node 0's requests of the current round: `(peer, nonce)`.
fn requests(requester: &mut Node) -> Vec<(PeerId, B256)> {
    drain(&mut requester.commands)
        .into_iter()
        .filter_map(|command| match command {
            NetworkCommand::RequestViewReport { peer, nonce } => Some((peer, nonce)),
            _ => None,
        })
        .collect()
}

/// Hands one request to the responder and returns its body.
async fn answer(responder: &mut Node, from: PeerId, nonce: B256) -> Option<Vec<u8>> {
    responder
        .orch
        .handle_network_event(NetworkEvent::ViewReportRequest {
            peer: from,
            request_id: 7,
            nonce,
        })
        .await;
    drain(&mut responder.commands)
        .into_iter()
        .find_map(|command| match command {
            NetworkCommand::RespondViewReport { request_id, body } => {
                assert_eq!(request_id, 7);
                Some(body)
            }
            _ => None,
        })
        .expect("the responder answers or declines")
}

async fn deliver(requester: &mut Node, from: PeerId, nonce: B256, body: Vec<u8>) {
    requester
        .orch
        .handle_network_event(NetworkEvent::ViewReportResponse {
            peer: from,
            nonce,
            outcome: Ok(body),
        })
        .await;
}

async fn connect(requester: &mut Node, peers: &[PeerId]) {
    for peer in peers {
        requester
            .orch
            .handle_network_event(NetworkEvent::PeerConnected(*peer))
            .await;
    }
    drain(&mut requester.commands);
}

#[tokio::test]
async fn v14_1_floor_from_three_members_is_journalled_and_final() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let mut requester = abstaining_node(&path);
    assert!(requester.orch.engine.is_abstaining());
    // Member 2 holds a QC for view 5 (in view 6); 1 and 3 genesis only.
    let mut responders = [
        responder(1, 1, QuorumCertificate::genesis()),
        responder(2, 6, vote_qc(5)),
        responder(3, 1, QuorumCertificate::genesis()),
    ];
    let peers: Vec<PeerId> = responders.iter().map(|r| r.peer).collect();
    connect(&mut requester, &peers).await;
    requester.orch.init_view_report_requester();
    assert!(requester.orch.view_report_collecting());

    // Round 1: only two members answer; it does not complete.
    requester.orch.start_view_report_round();
    let round1 = requests(&mut requester);
    assert_eq!(round1.len(), 3, "every connected peer is asked");
    let nonce1 = round1[0].1;
    assert!(round1.iter().all(|(_, nonce)| *nonce == nonce1));
    let late = answer(&mut responders[2], requester.peer, nonce1)
        .await
        .unwrap();
    for i in 0..2 {
        let body = answer(&mut responders[i], requester.peer, nonce1)
            .await
            .unwrap();
        deliver(&mut requester, peers[i], nonce1, body).await;
    }
    assert!(requester.orch.engine.is_abstaining());

    // A garbage reply in round 1 costs its sender one penalty (check 1).
    deliver(&mut requester, peers[2], nonce1, vec![1, 2, 3]).await;
    let penalties: Vec<_> = drain(&mut requester.commands)
        .into_iter()
        .filter(|c| matches!(c, NetworkCommand::PenalizeViewReportPeer { .. }))
        .collect();
    assert_eq!(penalties.len(), 1);

    // Round 2 discards round 1: member 3's late round-1 reply is stale and
    // the two round-1 counts do not carry over.
    requester.orch.start_view_report_round();
    let nonce2 = requests(&mut requester)[0].1;
    assert_ne!(nonce1, nonce2);
    deliver(&mut requester, peers[2], nonce1, late).await;
    assert!(
        requester.orch.engine.is_abstaining(),
        "stale reply not counted"
    );
    assert!(
        drain(&mut requester.commands).is_empty(),
        "stale: no penalty"
    );
    for i in 0..3 {
        let body = answer(&mut responders[i], requester.peer, nonce2)
            .await
            .unwrap();
        deliver(&mut requester, peers[i], nonce2, body).await;
    }

    // W0 = 5 (member 2's QC), floor 7. The member abstains until a commit
    // above it; a restart before that collects again.
    assert_eq!(collected(&requester), Some(7));
    assert!(!requester.orch.view_report_collecting());
    assert_eq!(requester.orch.view_report_round_deadline(), None);
    assert_eq!(load_vote_log(&path).unwrap().vote_floor, VOTE_FLOOR_UNKNOWN);
    drop(requester);
    let mut requester = abstaining_node(&path);
    assert_eq!(collected(&requester), None);
    requester.orch.init_view_report_requester();
    connect(&mut requester, &peers).await;
    full_round(&mut requester, &mut responders).await;
    assert_eq!(collected(&requester), Some(7));

    // The floor covers the view that the commit led to.
    let committed = commit(&mut requester, 8);
    assert!(!requester.orch.engine.is_abstaining());
    assert_eq!(requester.orch.engine.vote_floor(), 9);
    assert_eq!(load_vote_log(&path).unwrap().vote_floor, 9);
    drop(requester);

    // Restart without the knob: the journalled floor holds; no collection.
    let mut restarted = abstaining_node(&path);
    assert!(!restarted.orch.engine.is_abstaining());
    assert_eq!(restarted.orch.engine.vote_floor(), 9);
    // The commit that ended the abstention is the durable lock.
    assert_eq!(load_durable_lock(&path).unwrap().as_ref(), Some(&committed));
    assert_eq!(restarted.orch.engine.locked_qc(), &committed);
    assert_eq!(restarted.orch.engine.durable_locked_qc(), &committed);
    let restart = restarted.orch.restore_restart_view().unwrap();
    assert_eq!((restart.view, restart.unverified_lock), (9, None));
    restarted.orch.init_view_report_requester();
    assert!(!restarted.orch.view_report_collecting());
}

/// A member that never had a snapshot has one before it takes the collected floor,
/// so before a commit can end the abstention. Without it no floor is taken.
#[tokio::test]
async fn v14_1_the_first_snapshot_is_on_disk_before_the_floor_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("consensus_state.json");
    let mut requester = abstaining_node(&dir.path().join("vote_log.bin"));
    requester.orch = requester.orch.with_state_persistence(state.clone());
    requester.orch.save_first_snapshot().unwrap();
    let mut responders = [1, 2, 3].map(|i| responder(i, 1, QuorumCertificate::genesis()));
    let peers: Vec<PeerId> = responders.iter().map(|r| r.peer).collect();
    connect(&mut requester, &peers).await;
    requester.orch.init_view_report_requester();
    let blocked = dir.path().join("consensus_state.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    full_round(&mut requester, &mut responders).await;
    assert_eq!((collected(&requester), state.exists()), (None, false));
    std::fs::remove_dir(&blocked).unwrap();
    full_round(&mut requester, &mut responders).await;
    assert_eq!((collected(&requester), state.exists()), (Some(2), true));
    assert!(requester.orch.engine.is_abstaining());
}

/// [`started_with`] no operator floor.
fn started_in(dir: &std::path::Path) -> Result<Node, String> {
    started_with(dir, None)
}

/// [`started_by`] a command that allows a floor from view reports.
fn started_with(dir: &std::path::Path, operator_floor: Option<u64>) -> Result<Node, String> {
    started_by(dir, operator_floor, true)
}

/// Member 0 started on the files in `dir`, with the checks of `bin/n42-node` in
/// their order; it collects when it abstains and its command allows that.
fn started_by(
    dir: &std::path::Path,
    operator_floor: Option<u64>,
    from_reports: bool,
) -> Result<Node, String> {
    use crate::persistence as p;
    let text = |error: std::io::Error| error.to_string();
    let path = dir.join("vote_log.bin");
    let state = dir.join("consensus_state.json");
    let snapshot = p::load_consensus_state(&state).map_err(text)?;
    p::refuse_restore_corruption_marker(&path)?;
    p::refuse_cut_vote_log(&path).map_err(text)?;
    let p::JournalAtStart {
        state: journal,
        lock_alone,
    } = p::classify_journal_at_start(&path, operator_floor, true).map_err(text)?;
    p::refuse_votes_without_snapshot(&path, snapshot.as_ref()).map_err(text)?;
    p::refuse_missing_lock_file(&path)?;
    let journal = p::journal_beside_snapshot(journal, snapshot.as_ref());
    // The network service is told here.
    let may_abstain = !journal.rules_out_abstention();
    let given = crate::given_floor::given_floor_of_a_start(&path, journal, operator_floor, None)
        .map_err(text)?;
    let operator_floor = given.beside(operator_floor);
    p::refuse_older_vote_log(&path, operator_floor).map_err(text)?;
    refuse_floor_for_lost_vote_log(&path, operator_floor, snapshot.as_ref()).map_err(text)?;
    given.record(&path).map_err(text)?;
    p::begin_vote_floor_request(&path, journal, operator_floor).map_err(text)?;
    let log = Arc::new(FileVoteLog::open(path.clone()).map_err(text)?);
    let record = load_vote_log(&path).map_err(text)?;
    let lock = load_durable_lock(&path).map_err(text)?;
    let view = snapshot
        .as_ref()
        .map_or(0, |snapshot| snapshot.current_view);
    let checked = check_stored_views(&path, journal, operator_floor, true, || {
        Ok(StoredViews {
            snapshot: snapshot.as_ref().map(|snapshot| snapshot.current_view),
            ..Default::default()
        })
    })
    .map_err(text)?;
    crate::given_floor::prove_given_floor(&path, || Ok(0)).map_err(text)?;
    let genesis = QuorumCertificate::genesis;
    let (snapshot_lock, committed) = snapshot.map_or_else(
        || (genesis(), genesis()),
        |snapshot| (snapshot.locked_qc, snapshot.last_committed_qc),
    );
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        view.max(1),
        p::restart_lock(snapshot_lock, lock, record.last_commit_voted_view)?,
        committed,
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        log.clone(),
    );
    engine.set_timeout_floor(record.last_timeout_view);
    let plan = checked.hold(plan_vote_floor(checked.journal, operator_floor, true));
    p::refuse_signing_with_a_lock_alone(lock_alone, plan).map_err(text)?;
    p::watch_own_key(&mut engine, &path).map_err(text)?;
    match plan {
        VoteFloorPlan::Abstain => {
            if from_reports {
                engine.allow_floor_from_reports();
            }
            begin_abstention(&mut engine, log.as_ref(), &path, 0, view).map_err(text)?;
        }
        VoteFloorPlan::Floor(floor) => {
            match floor {
                0 => log.mark_new_key().map_err(text)?,
                floor => log.record_vote_floor(floor).unwrap(),
            }
            engine.set_vote_floor(floor);
        }
        VoteFloorPlan::None => {}
    }
    assert!(may_abstain || !engine.is_abstaining());
    crate::view_entry::restore_view_entry(&mut engine, &path, journal);
    let mut member = node(engine, output_rx);
    member.orch = member.orch.with_state_persistence(state);
    member.orch.restore_restart_view().unwrap();
    member.orch.save_first_snapshot().map_err(text)?;
    member.orch.init_view_report_requester();
    member.orch.engine.wait_for_arrived_messages();
    Ok(member)
}

/// Members 1, 2 and 3; member 2 holds the certificate of `view`.
fn three_reporters(view: u64) -> [Node; 3] {
    let held = match view {
        0 => QuorumCertificate::genesis(),
        view => vote_qc(view),
    };
    [
        responder(1, 1, QuorumCertificate::genesis()),
        responder(2, view + 1, held),
        responder(3, 1, QuorumCertificate::genesis()),
    ]
}

async fn collect_from(member: &mut Node, reporters: &mut [Node; 3]) {
    let peers = reporters.each_ref().map(|reporter| reporter.peer);
    connect(member, &peers).await;
    full_round(member, reporters).await;
}

/// The member is killed when its first snapshot is written and the floor is not
/// taken, or taken in memory only. The next start abstains again without a floor,
/// collects a new one, and a commit above that ends the abstention.
#[tokio::test]
async fn v14_1_a_kill_between_the_first_snapshot_and_the_floor_collects_again() {
    for floor_taken in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let state = dir.path().join("consensus_state.json");
        let mut member = started_in(dir.path()).unwrap();
        assert!(!state.exists());
        if floor_taken {
            collect_from(&mut member, &mut three_reporters(0)).await;
            assert_eq!(collected(&member), Some(2));
        } else {
            member.orch.snapshot_before_vote_floor().unwrap();
            assert_eq!(collected(&member), None);
        }
        drop(member);
        assert!(state.exists());
        assert_eq!(load_vote_log(&path).unwrap().vote_floor, VOTE_FLOOR_UNKNOWN);

        let mut member = started_in(dir.path()).expect("it starts");
        assert_eq!(collected(&member), None);
        assert_eq!(member.orch.engine.vote_floor(), 0);
        assert!(member.orch.view_report_collecting());
        collect_from(&mut member, &mut three_reporters(5)).await;
        assert_eq!(collected(&member), Some(7));
        assert_eq!(ticket(&mut member), None);
        commit(&mut member, 8);
        let asked = ticket(&mut member).expect("the end is due");
        assert_eq!(load_vote_log(&path).unwrap().vote_floor, VOTE_FLOOR_UNKNOWN);
        for data in [false, true] {
            assert!(member.orch.engine.is_abstaining());
            member.orch.note_arrivals_handed_up(asked, data, true, true);
            member.orch.drive_abstention_end();
        }
        assert!(!member.orch.engine.is_abstaining());
        assert_eq!(load_vote_log(&path).unwrap().vote_floor, 9);
    }
}

/// A lost message drops the collected floor beside the first snapshot. The member
/// collects a new one, with or without a restart between, and never without the
/// snapshot on disk; the end needs a commit above the new floor.
#[tokio::test]
async fn v14_1_a_dropped_floor_is_collected_again_beside_the_first_snapshot() {
    for restart in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let state = dir.path().join("consensus_state.json");
        let recorded = || load_vote_log(&path).unwrap().vote_floor;
        let mut member = started_in(dir.path()).unwrap();
        collect_from(&mut member, &mut three_reporters(5)).await;
        assert_eq!((collected(&member), state.exists()), (Some(7), true));
        commit(&mut member, 8);
        let asked = ticket(&mut member).expect("the end is due");
        for data in [false, true] {
            member.orch.note_arrivals_handed_up(asked, data, data, true);
        }
        member.orch.drive_abstention_end();
        assert_eq!((collected(&member), recorded()), (None, VOTE_FLOOR_UNKNOWN));
        assert!(member.orch.view_report_collecting());

        let mut reporters = three_reporters(20);
        if restart {
            drop(member);
            member = started_in(dir.path()).expect("it starts");
            assert_eq!((collected(&member), recorded()), (None, VOTE_FLOOR_UNKNOWN));
            assert!(member.orch.view_report_collecting());
            collect_from(&mut member, &mut reporters).await;
        } else {
            std::fs::remove_file(&state).unwrap();
            let blocked = dir.path().join("consensus_state.json.tmp");
            std::fs::create_dir(&blocked).unwrap();
            drain(&mut member.commands);
            full_round(&mut member, &mut reporters).await;
            assert_eq!((collected(&member), state.exists()), (None, false));
            std::fs::remove_dir(&blocked).unwrap();
            full_round(&mut member, &mut reporters).await;
        }
        assert_eq!((collected(&member), state.exists()), (Some(22), true));
        assert_eq!(ticket(&mut member), None, "8 is not above 22");
        commit(&mut member, 23);
        let asked = ticket(&mut member).expect("the end is due");
        for data in [false, true] {
            member.orch.note_arrivals_handed_up(asked, data, true, true);
        }
        member.orch.drive_abstention_end();
        assert!(!member.orch.engine.is_abstaining());
        assert_eq!(recorded(), 24);
    }
}

/// What a member signs, by kind.
#[derive(Debug, Default, PartialEq, Eq)]
struct Signed {
    votes: Vec<(u64, B256)>,
    commit_votes: Vec<u64>,
    proposals: Vec<u64>,
    report: bool,
}

/// The members of these tests run under Profile 1's vote rules: the data of a block
/// without its execution gets neither a vote nor a CommitVote.
#[test]
fn v14_1_the_members_sign_only_for_a_block_they_executed() {
    let dir = tempfile::tempdir().unwrap();
    let mut started = tenure8_member(1, &log_of(&dir, 1), Some(0));
    let mut answering = responder(1, 1, QuorumCertificate::genesis());
    let block_hash = B256::repeat_byte(0xA1);
    for member in [&mut started, &mut answering] {
        let signs = |member: &mut Node| {
            std::iter::from_fn(|| member.orch.output_rx.try_recv().ok())
                .filter(|output| matches!(output, EngineOutput::SendToValidator(..)))
                .count()
        };
        let prepared = n42_primitives::consensus::PrepareQC {
            view: 1,
            block_hash,
            qc: by_others(member, &vote_qc_for(1, block_hash)),
        };
        for event in [
            ConsensusEvent::BlockImported(block_hash),
            ConsensusEvent::Message(ConsensusMessage::PrepareQC(prepared)),
        ] {
            member.orch.engine.process_event(event).unwrap();
            assert_eq!(signs(member), 0);
        }
        let executed = ConsensusEvent::BlockImportedWithParent {
            block_hash,
            parent_hash: identity().genesis_hash,
        };
        member.orch.engine.process_event(executed).unwrap();
        assert_eq!(signs(member), 1, "the CommitVote");
    }
}

/// Nothing is committed: genesis is the committed head of `member`. It gets a valid
/// proposal on genesis with its import, in the view after TC(`others`), then the
/// PrepareQC, then a block of its own in the view after TC(`own`), which it leads,
/// then a request for a report.
async fn signs_on_genesis(member: &mut Node, others: u64, own: u64) -> Signed {
    use crate::committed_head_resolver::{HashBoundLinks, MarkerResolver};
    use n42_consensus::committed_head::{CommittedHeadResolver, Marker};
    let genesis_hash = identity().genesis_hash;
    let raw = n42_consensus::Gov5NativeHeader::from_header(alloy_consensus::Header {
        parent_hash: genesis_hash,
        number: 1,
        timestamp: others,
        ..Default::default()
    })
    .encode();
    let block = alloy_primitives::keccak256(&raw);
    let raw: Arc<[u8]> = raw.into();
    let links = HashBoundLinks::new(move |hash: &B256| (*hash == block).then(|| raw.clone()));
    let resolver = Arc::new(
        MarkerResolver::new(Marker::Genesis { hash: genesis_hash }, links)
            .with_reseed(identity(), validator_set())
            .with_store_head(Box::new(move || Some((0, genesis_hash)))),
    );
    let engine = &mut member.orch.engine;
    engine.set_committed_head_resolver(resolver.clone());
    engine.set_leader_schedule(tenure8());

    let genesis = QuorumCertificate::genesis;
    let tc = quorum_tc(others, [1, 2, 3], genesis());
    let mut signed = Signed {
        votes: offer_after_tc(member, &tc, block),
        ..Default::default()
    };
    let engine = &mut member.orch.engine;
    let view = engine.current_view();
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
            n42_primitives::consensus::PrepareQC {
                view,
                block_hash: block,
                qc: vote_qc_for(view, block),
            },
        )))
        .unwrap();
    engine
        .process_view_cert_tc(quorum_tc(own, [1, 2, 3], genesis()))
        .unwrap();
    let mine = B256::repeat_byte(0xD1);
    let _ = engine.process_event(ConsensusEvent::BlockReady(mine, None));
    engine.recheck_committed_head().unwrap();
    engine.enter_known_commit().unwrap();
    assert_eq!(resolver.committed_view(), None);
    assert_eq!(resolver.marker(), Marker::Genesis { hash: genesis_hash });
    while let Ok(output) = member.orch.output_rx.try_recv() {
        match output {
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote)) => {
                signed.votes.push((vote.view, vote.block_hash));
            }
            EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(vote)) => {
                signed.commit_votes.push(vote.view);
            }
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(proposal)) => {
                signed.proposals.push(proposal.view);
            }
            _ => {}
        }
    }
    let nonce = B256::repeat_byte(0x4E);
    signed.report = answer(member, PeerId::random(), nonce).await.is_some();
    signed
}

/// Before the first commit genesis is the committed head, but no commit above a
/// collected floor: the member signs nothing in the views above it, not after a
/// restart and not after a new round of reports, and it goes on abstaining. One
/// with floor 0 and a sound record signs.
#[tokio::test]
async fn v14_1_genesis_as_the_committed_head_ends_no_abstention() {
    let dir = tempfile::tempdir().unwrap();
    let mut member = started_in(dir.path()).unwrap();
    // No report names a certificate, so the lock stays genesis.
    collect_from(&mut member, &mut three_reporters(0)).await;
    for (start, others, own) in [("first", 9, 24), ("restart", 32, 56), ("new round", 64, 88)] {
        if start != "first" {
            drop(member);
            member = started_in(dir.path()).expect("it starts");
        }
        if start == "new round" {
            collect_from(&mut member, &mut three_reporters(0)).await;
        }
        let floor = member.orch.engine.collected_floor();
        assert_eq!(floor.is_some(), start != "restart");
        assert!(floor.is_none_or(|floor| floor > 0 && floor < tenure8().view_after_tc(others, 0)));
        let signed = signs_on_genesis(&mut member, others, own).await;
        assert_eq!(signed, Signed::default(), "{start}");
        assert_eq!(ticket(&mut member), None, "{start}: no end is due");
        assert!(!member.orch.engine.end_abstention(), "{start}");
        assert!(member.orch.engine.is_abstaining(), "{start}");
        assert_eq!(member.orch.engine.collected_floor(), floor, "{start}");
    }

    let dir = tempfile::tempdir().unwrap();
    let mut member = started_with(dir.path(), Some(0)).unwrap();
    let signed = signs_on_genesis(&mut member, 9, 24).await;
    assert_eq!(signed.votes.len(), 1);
    assert_eq!(signed.votes[0].0, 16);
    assert_eq!(
        (signed.commit_votes, signed.proposals),
        (vec![16], vec![32])
    );
    assert!(signed.report);
}

/// Asks `member` for a view report: `(v_m, enter)`, none if it sends none.
async fn reported(member: &mut Node) -> Option<(u64, u64)> {
    let nonce = B256::repeat_byte(0x5F);
    let body = answer(member, PeerId::random(), nonce).await?;
    let rule = EnterRule {
        schedule: tenure8(),
        epoch_length: 0,
    };
    let set = member.orch.engine.epoch_manager().current_validator_set();
    let report = check_report(identity(), set, Some(1), nonce, &body, rule).unwrap();
    Some((report.v_m, report.enter))
}

/// A member with its whole record, last vote V, starts with an operator floor F. Its
/// view report covers the higher of the two. It sends none before its entry record
/// leads there, also after one more start without the flag.
#[tokio::test]
async fn v14_1_a_report_beside_a_whole_record_covers_the_floor_and_the_last_vote() {
    // V, the view that the certificates lead to at the start, and F.
    for (voted, entered, floor) in [
        (16, 16, 0),
        (16, 16, 9),
        (16, 16, 16),
        (16, 16, 17),
        (16, 16, 24),
        (16, 16, 40),
        (24, 16, 0),
        (24, 16, 20),
        (24, 16, 23),
        (24, 16, 25),
    ] {
        let at = format!("V {voted}, entered {entered}, F {floor}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let mut member = started_with(dir.path(), Some(0)).unwrap();
        let engine = &mut member.orch.engine;
        engine.set_leader_schedule(tenure8());
        let justify = vote_qc(entered - 1);
        engine.adopt_view_report_qc(&justify).unwrap();
        let block = B256::repeat_byte(0xA1);
        assert_eq!(
            offer(&mut member, entered, &justify, block),
            [(entered, block)],
            "{at}"
        );
        assert_eq!(reported(&mut member).await, Some((entered, entered)));
        member.orch.save_shutdown_state();
        drop(member);
        if voted > entered {
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_vote(voted).unwrap();
        }
        assert!(!load_vote_log(&path).unwrap().is_empty());

        let covers = voted.max(floor);
        for given in [Some(floor), None] {
            let mut member = started_with(dir.path(), given).unwrap();
            let engine = &mut member.orch.engine;
            engine.set_leader_schedule(tenure8());
            assert!(!engine.is_abstaining(), "{at}");
            assert_eq!(
                (engine.last_voted_view(), engine.vote_floor()),
                (voted, floor),
                "{at}"
            );
            let expected = (entered >= covers).then_some((entered, entered));
            assert_eq!(reported(&mut member).await, expected, "{at}, {given:?}");
            if given.is_some() || entered >= covers {
                continue;
            }
            // A start goes on in the view of its last vote. The certificate that
            // leads just there moves nothing, so it isn't written as the entry
            // record; the next one is. No report before that is intended: a report
            // rests on a certificate that is on record and covers the floor.
            let in_view = voted == covers;
            for view in [covers - 1, covers, covers + 1] {
                let at = format!("{at}, in {view}");
                let engine = &mut member.orch.engine;
                engine.adopt_view_report_qc(&vote_qc(view - 1)).unwrap();
                assert_eq!(engine.current_view(), view.max(voted), "{at}");
                let enough = view > covers || (view == covers && !in_view);
                assert_eq!(engine.durable_entry_enter() >= covers, enough, "{at}");
                let expected = enough.then_some((view, view));
                assert_eq!(reported(&mut member).await, expected, "{at}");
            }
        }
    }
}

/// An abstaining member without a snapshot is killed twice and then stopped
/// cleanly: each start is accepted and abstains, and the last one collects.
#[tokio::test]
async fn v14_1_an_abstaining_member_without_a_snapshot_restarts_again_and_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let state = dir.path().join("consensus_state.json");
    for _ in 0..3 {
        let member = started_in(dir.path()).expect("it starts");
        assert_eq!(collected(&member), None);
        assert_eq!(load_vote_log(&path).unwrap().vote_floor, VOTE_FLOOR_UNKNOWN);
        assert!(!state.exists());
    }
    let member = started_in(dir.path()).expect("it starts");
    member.orch.save_shutdown_state();
    drop(member);
    assert!(state.exists());
    let mut member = started_in(dir.path()).expect("it starts after a clean stop");
    assert_eq!(collected(&member), None);
    collect_from(&mut member, &mut three_reporters(5)).await;
    assert_eq!(collected(&member), Some(7));
}

/// One full round: every member of `responders` answers `requester`.
async fn full_round(requester: &mut Node, responders: &mut [Node]) {
    requester.orch.start_view_report_round();
    let nonce = requests(requester)[0].1;
    for responder in responders {
        let body = answer(responder, requester.peer, nonce).await.unwrap();
        deliver(requester, responder.peer, nonce, body).await;
    }
}

/// No floor is collected while a report's QC can't be adopted, and the abstention
/// doesn't end while the lock of the commit above the floor can't be written.
#[tokio::test]
async fn v14_1_no_end_of_the_abstention_without_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let mut requester = abstaining_node(&path);
    let mut responders = [
        responder(1, 1, QuorumCertificate::genesis()),
        responder(2, 6, vote_qc(5)),
        responder(3, 1, QuorumCertificate::genesis()),
    ];
    let peers: Vec<PeerId> = responders.iter().map(|r| r.peer).collect();
    connect(&mut requester, &peers).await;
    requester.orch.init_view_report_requester();
    // A directory in the file's place makes its write fail.
    let entry = dir.path().join("view_entry.bin");
    std::fs::create_dir(&entry).unwrap();
    full_round(&mut requester, &mut responders).await;
    assert_eq!(collected(&requester), None);
    std::fs::remove_dir(&entry).unwrap();
    full_round(&mut requester, &mut responders).await;
    assert_eq!(collected(&requester), Some(7));

    let lock = dir.path().join("locked_qc.bin.tmp");
    std::fs::create_dir(&lock).unwrap();
    let committed = commit(&mut requester, 8);
    assert_eq!(collected(&requester), Some(7));
    assert_eq!(load_vote_log(&path).unwrap().vote_floor, VOTE_FLOOR_UNKNOWN);
    assert_eq!(load_durable_lock(&path).unwrap(), None);
    std::fs::remove_dir(&lock).unwrap();
    // The timer alone tries again: no message may come any more.
    let engine = &mut requester.orch.engine;
    engine.on_timeout().unwrap();
    assert!(!engine.is_abstaining());
    assert_eq!(load_vote_log(&path).unwrap().vote_floor, 9);
    assert_eq!(load_durable_lock(&path).unwrap(), Some(committed));
}

/// The node's vote log; notes the lock on disk when the floor is written.
#[derive(Debug)]
struct FloorOrderLog {
    log: FileVoteLog,
    path: std::path::PathBuf,
    floors: std::sync::Mutex<Vec<(u64, Option<QuorumCertificate>)>>,
}

impl VoteLogWriter for FloorOrderLog {
    fn record_vote(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        self.log.record_vote(view)
    }
    fn record_commit_vote(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        self.log.record_commit_vote(view)
    }
    fn record_timeout(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        self.log.record_timeout(view)
    }
    fn record_vote_floor(&self, view: u64) -> n42_consensus::error::ConsensusResult<()> {
        let lock = load_durable_lock(&self.path).unwrap();
        self.floors.lock().unwrap().push((view, lock));
        self.log.record_vote_floor(view)
    }
    fn record_lock_ext(
        &self,
        qc: &QuorumCertificate,
        ext: Option<&n42_consensus::DurableLockExt>,
    ) -> n42_consensus::error::ConsensusResult<()> {
        self.log.record_lock_ext(qc, ext)
    }
    fn record_view_entry(
        &self,
        cert: &EntryCertificate,
    ) -> n42_consensus::error::ConsensusResult<()> {
        self.log.record_view_entry(cert)
    }
}

/// Durability audit F6: the vote log (and the lock file) is lost beside a
/// snapshot that records votes. An operator floor is refused, before and
/// after an abstaining start; that start collects its floor from the
/// reports, with the reported lock on disk before the floor; the floor then
/// lets the node start as any other.
#[tokio::test]
async fn v14_1_an_abstaining_start_beside_a_snapshot_collects_its_floor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let snapshot = crate::persistence::ConsensusSnapshot {
        version: 5,
        current_view: 4,
        locked_qc: vote_qc(3),
        last_committed_qc: QuorumCertificate::genesis(),
        consecutive_timeouts: 0,
        timeout_count_view: 0,
        scheduled_epoch_transition: None,
        authorized_verifiers: Vec::new(),
        committed_block_count: 0,
        last_voted_view: 4,
        last_commit_voted_view: 3,
        current_epoch_validators: None,
        execution_validated_head_view: 0,
        execution_validated_head_hash: B256::ZERO,
    };
    let with_floor =
        || crate::persistence::refuse_floor_for_lost_vote_log(&path, Some(100), Some(&snapshot));
    assert!(with_floor().is_err(), "the log is lost");

    // The start without a floor.
    let journal = classify_journal(&path).unwrap();
    assert_eq!(plan_vote_floor(journal, None, true), VoteFloorPlan::Abstain);
    let log = Arc::new(FloorOrderLog {
        log: FileVoteLog::open(path.clone()).unwrap(),
        path: path.clone(),
        floors: Default::default(),
    });
    log.log.record_vote_floor(VOTE_FLOOR_UNKNOWN).unwrap();
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        snapshot.current_view,
        snapshot.locked_qc.clone(),
        snapshot.last_committed_qc.clone(),
        0,
        snapshot.last_voted_view,
        snapshot.last_commit_voted_view,
        log.clone(),
    );
    engine.allow_floor_from_reports();
    engine.abstain_without_vote_floor();
    let mut requester = node(engine, output_rx);
    assert!(with_floor().is_err(), "a stop here does not open the way");

    let mut responders = [
        responder(1, 1, QuorumCertificate::genesis()),
        responder(2, 10, vote_qc(9)),
        responder(3, 1, QuorumCertificate::genesis()),
    ];
    let peers: Vec<PeerId> = responders.iter().map(|r| r.peer).collect();
    connect(&mut requester, &peers).await;
    requester.orch.init_view_report_requester();
    full_round(&mut requester, &mut responders).await;
    assert_eq!(collected(&requester), Some(11));
    assert!(with_floor().is_err(), "a stop here does not open the way");
    let committed = commit(&mut requester, 12);
    assert!(!requester.orch.engine.is_abstaining());
    assert_eq!(
        *log.floors.lock().unwrap(),
        [(13, Some(committed))],
        "the commit is the lock on disk when the floor is written"
    );
    assert_eq!(load_vote_log(&path).unwrap().vote_floor, 13);
    with_floor().unwrap();
    let journal = classify_journal(&path).unwrap();
    assert_eq!(
        plan_vote_floor(journal, None, true),
        VoteFloorPlan::Floor(13)
    );
}

#[tokio::test]
async fn v14_1_genesis_only_fleet_gives_floor_2() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let mut requester = abstaining_node(&path);
    let mut responders: Vec<Node> = (1..N)
        .map(|i| responder(i, 1, QuorumCertificate::genesis()))
        .collect();
    let peers: Vec<PeerId> = responders.iter().map(|r| r.peer).collect();
    connect(&mut requester, &peers).await;
    requester.orch.init_view_report_requester();
    requester.orch.start_view_report_round();
    let nonce = requests(&mut requester)[0].1;
    // An abstaining member sends no report.
    assert_eq!(answer(&mut requester, peers[0], nonce).await, None);
    for (i, responder) in responders.iter_mut().enumerate() {
        let body = answer(responder, requester.peer, nonce).await.unwrap();
        deliver(&mut requester, peers[i], nonce, body).await;
    }
    assert_eq!(collected(&requester), Some(2));
    assert_eq!(load_vote_log(&path).unwrap().vote_floor, VOTE_FLOOR_UNKNOWN);
}

#[tokio::test]
async fn v14_1_voting_node_does_not_collect_and_non_h2_node_does_not_serve() {
    // A node with a floor (here: none needed) never asks.
    let mut voter = responder(1, 1, QuorumCertificate::genesis());
    voter.orch.init_view_report_requester();
    assert!(!voter.orch.view_report_collecting());

    // Without the H2-v4 profile there is nothing to sign: no reply.
    let (engine, output_rx) = make_test_engine_with_validator_count(4, 1);
    let (cmd_tx, mut commands) = mpsc::channel(8);
    let (ptx, _prx) = mpsc::channel(8);
    let (_net_tx, net_rx) = mpsc::channel(8);
    let mut native = ConsensusService::new(
        engine,
        Arc::new(NetworkHandle::new(cmd_tx, ptx)),
        net_rx,
        output_rx,
    )
    .with_view_report();
    native
        .handle_network_event(NetworkEvent::ViewReportRequest {
            peer: PeerId::random(),
            request_id: 1,
            nonce: B256::repeat_byte(1),
        })
        .await;
    assert!(matches!(
        commands.try_recv().unwrap(),
        NetworkCommand::RespondViewReport { body: None, .. }
    ));
}

/// v1.4 entry record: a member whose journal is unbacked (it signed in
/// view 12 but holds no durable certificate entering 12: a first upgrade)
/// keeps its vote log but sends no view report, so it is not counted
/// towards 2f+1. Once it enters a view by a certificate with enter >= S
/// (journalled at the entry, AM48 F8), it answers again.
#[tokio::test]
async fn v14_1_unbacked_member_withholds_its_report_until_an_entry_backs_it() {
    let dir = tempfile::tempdir().unwrap();
    let requester_path = dir.path().join("requester_vote_log.bin");
    let mut requester = abstaining_node(&requester_path);

    let member_dir = dir.path().join("member1");
    let member_path = member_dir.join("vote_log.bin");
    let log = Arc::new(FileVoteLog::open(member_path.clone()).unwrap());
    log.record_vote(12).unwrap();
    let journal = classify_journal(&member_path).unwrap();
    let (output_tx, output_rx) = mpsc::channel(64);
    let engine = ConsensusEngine::with_recovered_state_and_vote_log(
        1,
        test_key(1),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        12,
        vote_qc(10),
        QuorumCertificate::genesis(),
        0,
        12,
        12,
        log,
    );
    let mut unbacked = node(engine, output_rx);
    let (start, _) =
        crate::view_entry::restore_view_entry(&mut unbacked.orch.engine, &member_path, journal);
    assert_eq!(
        start,
        n42_consensus::ViewEntryStart::Unbacked {
            enter: 11,
            signed: 12
        }
    );

    let mut others = [
        responder(2, 1, QuorumCertificate::genesis()),
        responder(3, 1, QuorumCertificate::genesis()),
    ];
    let peers = [unbacked.peer, others[0].peer, others[1].peer];
    connect(&mut requester, &peers).await;
    requester.orch.init_view_report_requester();
    requester.orch.start_view_report_round();
    let nonce = requests(&mut requester)[0].1;
    assert_eq!(
        answer(&mut unbacked, requester.peer, nonce).await,
        None,
        "an unbacked member does not answer"
    );
    for (i, other) in others.iter_mut().enumerate() {
        let body = answer(other, requester.peer, nonce).await.unwrap();
        deliver(&mut requester, peers[i + 1], nonce, body).await;
    }
    assert!(
        requester.orch.engine.is_abstaining(),
        "two members are not 2f+1"
    );

    // A verified QC for 13 moves it to 14, and the entry (enter 14 >= S) is
    // journalled at the entry itself, before the lock or the view moves
    // (AM48 F8): the member is backed again without signing anything.
    unbacked
        .orch
        .engine
        .adopt_view_report_qc(&vote_qc(13))
        .unwrap();
    assert_eq!(unbacked.orch.engine.current_view(), 14);
    assert!(
        unbacked.orch.engine.view_reports_backed(),
        "the entry is journalled at the entry"
    );
    assert_eq!(
        crate::view_entry::load_view_entry(&member_path)
            .certificate()
            .map(|cert| unbacked.orch.engine.entry_enter(&cert)),
        Some(14)
    );
    let body = answer(&mut unbacked, requester.peer, nonce)
        .await
        .expect("a backed member answers");
    deliver(&mut requester, peers[0], nonce, body).await;
    assert_eq!(collected(&requester), Some(15), "W0 = 13, floor 15");
}

fn tenure8() -> LeaderSchedule {
    LeaderSchedule {
        tenure: 8,
        rotate_on_timeout_from: Some(0),
    }
}

/// A TC for `view` (members 1, 2 and 3) whose HighQC is `vote_qc(view - 1)`.
fn timeout_cert(view: u64) -> TimeoutCertificate {
    let message = h2_v4_timeout_signing_message(identity(), view);
    let signatures: Vec<_> = (1..N).map(|i| test_key(i).sign_h2_v4(&message)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    TimeoutCertificate {
        view,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..N).map(|i| i != 0).collect(),
        high_qc: vote_qc(view - 1),
    }
}

/// A JC of `(signer, view)` Timeouts.
fn join_cert(entries: &[(u32, u64)]) -> JoinCertificate {
    let signatures: Vec<_> = entries
        .iter()
        .map(|(signer, view)| {
            test_key(*signer as u8).sign_h2_v4(&h2_v4_timeout_signing_message(identity(), *view))
        })
        .collect();
    let refs: Vec<_> = signatures.iter().collect();
    JoinCertificate {
        entries: entries.to_vec(),
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
    }
}

/// Tenure 8 (rotation from view 0): member 1 entered 48 by TC(40) and is
/// locked on QC(41), of a higher view but entering only 42; member 2's best
/// certificate is the JC of an f+1 join into 57; member 3 holds the genesis
/// QC. Each reports its
/// maximal-enter certificate (kinds 3, 4 and 1 on the wire), the requester
/// counts all three, and its floor is VAT(N0) = VAT(57) = 64, where the
/// pre-amendment rule (W0 + 2 = 58) would be too low.
#[tokio::test]
async fn v14_1_tenure8_reports_by_max_enter_and_the_floor_is_vat_of_n0() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let mut requester = abstaining_node(&path);
    requester.orch.engine.set_leader_schedule(tenure8());

    let held = |index: u8, view: u64, lock: QuorumCertificate, entry: Option<EntryCertificate>| {
        let mut node = responder(index, view, lock);
        node.orch.engine.set_leader_schedule(tenure8());
        if let Some(entry) = entry {
            node.orch.engine.restore_view_entry(Some(entry), true);
        }
        node
    };
    let mut responders = [
        held(
            1,
            48,
            vote_qc(41),
            Some(EntryCertificate::Tc(Box::new(timeout_cert(40)))),
        ),
        held(
            2,
            57,
            QuorumCertificate::genesis(),
            Some(EntryCertificate::Jc(join_cert(&[(3, 57), (1, 57)]))),
        ),
        held(3, 1, QuorumCertificate::genesis(), None),
    ];
    let peers: Vec<PeerId> = responders.iter().map(|r| r.peer).collect();
    connect(&mut requester, &peers).await;
    requester.orch.init_view_report_requester();
    requester.orch.start_view_report_round();
    let nonce = requests(&mut requester)[0].1;
    let expected = [
        (ReportCertKind::Tc, 40, 48),
        (ReportCertKind::Jc, 56, 57),
        (ReportCertKind::VoteQc, 0, 1),
    ];
    for (i, responder) in responders.iter_mut().enumerate() {
        let body = answer(responder, requester.peer, nonce).await.unwrap();
        let report = ViewReport::decode(&body).unwrap();
        let (kind, _view, v_m) = expected[i];
        assert_eq!(
            (report.kind, report.v_m),
            (kind as u8, v_m),
            "member {}",
            i + 1
        );
        deliver(&mut requester, peers[i], nonce, body).await;
        assert!(
            drain(&mut requester.commands)
                .iter()
                .all(|c| !matches!(c, NetworkCommand::PenalizeViewReportPeer { .. })),
            "member {}: counted, not penalized",
            i + 1
        );
    }
    assert_eq!(collected(&requester), Some(64), "VAT(57) at tenure 8");
}

/// A member backed only by a JC that has no wire form (a repeated
/// `(signer, view)`): the remaining certificates (the genesis QC) enter
/// below its signed watermark S, so it stays silent instead of reporting a
/// view below S.
#[tokio::test]
async fn v14_1_member_stays_silent_when_its_backing_jc_cannot_be_sent() {
    let (output_tx, output_rx) = mpsc::channel(64);
    let engine = ConsensusEngine::with_recovered_state(
        2,
        test_key(2),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        57,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        56,
    );
    let mut member = node(engine, output_rx);
    let jc = join_cert(&[(3, 57), (3, 57), (1, 57)]);
    assert!(n42_network::view_report::WireJoinCertificate::from_engine(&jc).is_none());
    member
        .orch
        .engine
        .restore_view_entry(Some(EntryCertificate::Jc(jc)), true);
    assert_eq!(member.orch.engine.signed_watermark(), 56);
    assert!(
        member.orch.engine.view_reports_backed(),
        "the JC backs S in the journal"
    );
    assert_eq!(
        answer(&mut member, PeerId::random(), B256::repeat_byte(0x5a)).await,
        None,
        "no sendable certificate enters at or above S: silent"
    );

    // Control: with a sendable JC the same member answers with it.
    let (output_tx, output_rx) = mpsc::channel(64);
    let engine = ConsensusEngine::with_recovered_state(
        2,
        test_key(2),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        57,
        QuorumCertificate::genesis(),
        QuorumCertificate::genesis(),
        0,
        56,
    );
    let mut member = node(engine, output_rx);
    member.orch.engine.restore_view_entry(
        Some(EntryCertificate::Jc(join_cert(&[(3, 57), (1, 57)]))),
        true,
    );
    let body = answer(&mut member, PeerId::random(), B256::repeat_byte(0x5a))
        .await
        .expect("a sendable JC is reported");
    assert_eq!(
        ViewReport::decode(&body).unwrap().kind,
        ReportCertKind::Jc as u8
    );
}

// ---- Members that start without a vote record (devlog-294) ----

/// A member's directory: its vote log, its lock and its entry record.
fn log_of(dir: &tempfile::TempDir, member: u8) -> std::path::PathBuf {
    dir.path().join(format!("m{member}")).join("vote_log.bin")
}

/// The member stops and loses everything beside its vote log.
fn lose_record(node: Node, path: &std::path::Path) {
    drop(node);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

/// A start of `member` under tenure 8, as `bin/n42-node` does it.
fn tenure8_member(member: u8, path: &std::path::Path, operator_floor: Option<u64>) -> Node {
    tenure8_member_with(member, path, operator_floor, None)
}

fn tenure8_member_with(
    member: u8,
    path: &std::path::Path,
    operator_floor: Option<u64>,
    blocks: Option<Arc<crate::block_journal::BlockJournal>>,
) -> Node {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let journal = classify_journal(path).unwrap();
    let mut node = started_member_with(member, path, operator_floor, blocks);
    node.orch.engine.set_leader_schedule(tenure8());
    crate::view_entry::restore_view_entry(&mut node.orch.engine, path, journal);
    node
}

/// TC(`view`) of `signers` with HighQC `high_qc`.
fn quorum_tc(view: u64, signers: [u8; 3], high_qc: QuorumCertificate) -> TimeoutCertificate {
    let message = h2_v4_timeout_signing_message(identity(), view);
    let signatures: Vec<_> = signers
        .iter()
        .map(|i| test_key(*i).sign_h2_v4(&message))
        .collect();
    let refs: Vec<_> = signatures.iter().collect();
    TimeoutCertificate {
        view,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..N).map(|i| signers.contains(&i)).collect(),
        high_qc,
    }
}

/// `node` enters by `tc`; the leader of that view proposes `block` on the
/// TC's HighQC and the block is imported. Returns `node`'s Round-1 votes.
fn offer_after_tc(node: &mut Node, tc: &TimeoutCertificate, block: B256) -> Vec<(u64, B256)> {
    let tc = tc_by_others(node, tc);
    let engine = &mut node.orch.engine;
    engine.process_view_cert_tc(tc.clone()).unwrap();
    let view = tenure8().view_after_tc(tc.view, 0);
    assert_eq!(engine.current_view(), view);
    offer(node, view, &tc.high_qc, block)
}

/// Offers `block` on `justify` in `view`, where the member is; returns the
/// Round-1 votes it sends.
fn offer(node: &mut Node, view: u64, justify: &QuorumCertificate, block: B256) -> Vec<(u64, B256)> {
    let justify = by_others(node, justify);
    let engine = &mut node.orch.engine;
    let proposer = (view / 8 % u64::from(N)) as u8;
    let message = engine
        .signing_profile()
        .proposal_message(view, block, &None);
    let signature = engine.signing_profile().sign(&test_key(proposer), &message);
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            n42_primitives::consensus::Proposal {
                view,
                block_hash: block,
                justify_qc: justify.clone(),
                proposer: u32::from(proposer),
                signature,
                prepare_qc: None,
                tx_root_hash: None,
                validator_changes: None,
            },
        )))
        .unwrap();
    let parent_hash = match justify.view {
        0 => identity().genesis_hash,
        _ => justify.block_hash,
    };
    engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: block,
            parent_hash,
        })
        .unwrap();
    std::iter::from_fn(|| node.orch.output_rx.try_recv().ok())
        .filter_map(|output| match output {
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote)) => {
                Some((vote.view, vote.block_hash))
            }
            _ => None,
        })
        .collect()
}

/// `requester` collects one round from `members`; one that sends no report
/// is skipped. Returns how many answered.
async fn collect(requester: &mut Node, members: &mut [&mut Node]) -> usize {
    let peers: Vec<PeerId> = members.iter().map(|member| member.peer).collect();
    connect(requester, &peers).await;
    if !requester.orch.view_report_collecting() {
        requester.orch.init_view_report_requester();
    }
    requester.orch.start_view_report_round();
    let nonce = requests(requester)[0].1;
    let mut answered = 0;
    for member in members {
        if let Some(body) = answer(member, requester.peer, nonce).await {
            deliver(requester, member.peer, nonce, body).await;
            answered += 1;
        }
    }
    answered
}

/// The set-up of one run: n = 4, tenure 8. Members 0 and 1 start again without
/// a record, one after the other; `helper` answers with the genesis QC; `slow`
/// holds the given view and lock and not `tc`.
struct LostRecords {
    tc: TimeoutCertificate,
    helper: u8,
    slow: (u8, u64, QuorumCertificate),
    /// Member 0 collects its floor before member 1 loses its record.
    first_collects: bool,
}

/// TC(9) without a higher QC, view 16.
fn tc9_view16(first_collects: bool) -> LostRecords {
    LostRecords {
        tc: quorum_tc(9, [0, 1, 2], QuorumCertificate::genesis()),
        helper: 2,
        slow: (3, 1, QuorumCertificate::genesis()),
        first_collects,
    }
}

/// TC(16) with QC(8), view 24.
fn tc16_view24(first_collects: bool) -> LostRecords {
    LostRecords {
        tc: quorum_tc(16, [0, 1, 3], vote_qc(8)),
        helper: 3,
        slow: (2, 9, vote_qc(8)),
        first_collects,
    }
}

/// Members 0 and 1 start again without a record (devlog-294). Expected: member 0
/// sends no report and member 1 abstains, until member 0 enters a view at its
/// floor.
#[tokio::test]
async fn v14_1_two_members_without_a_record() {
    for (name, run, view) in [
        ("TC(9), 0 has a floor", tc9_view16(true), 16),
        ("TC(9), 0 abstains", tc9_view16(false), 16),
        ("TC(16), 0 has a floor", tc16_view24(true), 24),
        ("TC(16), 0 abstains", tc16_view24(false), 24),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let paths = [log_of(&dir, 0), log_of(&dir, 1)];
        let (first, second) = (B256::repeat_byte(0xA1), B256::repeat_byte(0xB2));
        assert_eq!(tenure8().view_after_tc(run.tc.view, 0), view, "{name}");
        let mut m0 = tenure8_member(0, &paths[0], Some(0));
        let mut m1 = tenure8_member(1, &paths[1], Some(0));
        let mut helper = responder(run.helper, 1, QuorumCertificate::genesis());
        let (slow, slow_view, slow_lock) = run.slow;
        let mut slow = responder(slow, slow_view, slow_lock);
        for node in [&mut helper, &mut slow] {
            node.orch.engine.set_leader_schedule(tenure8());
        }

        // Members 0 and 1 vote in the view.
        for node in [&mut m0, &mut m1] {
            let votes = offer_after_tc(node, &run.tc, first);
            assert_eq!(votes, [(view, first)], "{name}");
        }

        lose_record(m0, &paths[0]);
        let mut m0 = tenure8_member(0, &paths[0], None);
        assert!(m0.orch.engine.is_abstaining());
        if run.first_collects {
            // All others answer: the floor covers the view.
            let answered = collect(&mut m0, &mut [&mut m1, &mut slow, &mut helper]).await;
            assert_eq!(answered, 3, "{name}");
            assert!(collected(&m0) >= Some(view), "{name}");
        }

        lose_record(m1, &paths[1]);
        let mut m1 = tenure8_member(1, &paths[1], None);
        let answered = collect(&mut m1, &mut [&mut m0, &mut slow, &mut helper]).await;
        assert_eq!(answered, 2, "{name}: member 0 is silent");
        assert_eq!(offer_after_tc(&mut m1, &run.tc, second), [], "{name}");
        assert!(m1.orch.engine.is_abstaining(), "{name}");
        if !run.first_collects {
            continue;
        }

        // The chain commits past member 0's floor: it answers again, and
        // member 1 gets a floor above everything its key signed.
        let floor = collected(&m0).unwrap();
        commit(&mut m0, floor + 1);
        assert!(!m0.orch.engine.is_abstaining(), "{name}");
        let answered = collect(&mut m1, &mut [&mut m0, &mut slow, &mut helper]).await;
        assert_eq!(answered, 3, "{name}");
        assert!(collected(&m1) > Some(floor), "{name}");
    }
}

/// A restart of `member` in `view` with its record, as `bin/n42-node` does it
/// from a snapshot: lock, vote record, timeout view and floor are read back.
fn restarted_member(
    member: u8,
    path: &std::path::Path,
    view: u64,
    lock: QuorumCertificate,
) -> Node {
    let journal = classify_journal(path).unwrap();
    let record = load_vote_log(path).unwrap();
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        u32::from(member),
        test_key(member),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        view,
        lock,
        QuorumCertificate::genesis(),
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        Arc::new(FileVoteLog::open(path.to_path_buf()).unwrap()),
    );
    engine.set_timeout_floor(record.last_timeout_view);
    engine.set_leader_schedule(tenure8());
    match plan_vote_floor(journal, None, true) {
        VoteFloorPlan::Floor(floor) => engine.set_vote_floor(floor),
        VoteFloorPlan::Abstain => engine.abstain_without_vote_floor(),
        VoteFloorPlan::None => {}
    }
    crate::view_entry::restore_view_entry(&mut engine, path, journal);
    node(engine, output_rx)
}

/// A start from a bundle with an operator floor (the hand-off): the anchor QC
/// enters below the floor, so the member sends no report until it enters a
/// view at the floor. After that it answers at once after every restart, also
/// when the whole chain stopped in a view it signed a Timeout in.
#[tokio::test]
async fn v14_1_an_operator_floor_is_silent_until_reached_and_then_survives_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 1);
    let nonce = B256::repeat_byte(0x5a);
    // A key that is new here; the floor rises before its first signature.
    drop(tenure8_member(1, &path, Some(0)));
    let mut member = tenure8_member(1, &path, Some(24));
    let engine = &mut member.orch.engine;
    engine.adopt_view_report_qc(&vote_qc(9)).unwrap();
    assert_eq!(engine.current_view(), 10);
    assert_eq!(answer(&mut member, PeerId::random(), nonce).await, None);

    // Stopped before it reached the floor: still silent.
    drop(member);
    let mut member = restarted_member(1, &path, 10, vote_qc(9));
    assert_eq!(member.orch.engine.vote_floor(), 24);
    assert_eq!(answer(&mut member, PeerId::random(), nonce).await, None);

    // TC(16) enters 24, the floor itself: the report covers it. No vote at
    // the floor, but a Timeout.
    let tc = quorum_tc(16, [0, 2, 3], vote_qc(9));
    assert_eq!(
        offer_after_tc(&mut member, &tc, B256::repeat_byte(0xC3)),
        []
    );
    member.orch.engine.on_timeout().unwrap();
    let report = |body: Option<Vec<u8>>| {
        let report = ViewReport::decode(&body.expect("a report")).unwrap();
        (report.kind, report.v_m)
    };
    let expected = (ReportCertKind::Tc as u8, 24);
    let body = answer(&mut member, PeerId::random(), nonce).await;
    assert_eq!(report(body), expected);

    // The chain stops there and every member restarts with its record.
    drop(member);
    assert_eq!(load_vote_log(&path).unwrap().last_timeout_view, 24);
    let mut member = restarted_member(1, &path, 24, vote_qc(9));
    let body = answer(&mut member, PeerId::random(), nonce).await;
    assert_eq!(report(body), expected);
}

/// A brand-new chain: members that abstain do not start it by answering each
/// other; members told so by the operator floor 0 answer from the start.
#[tokio::test]
async fn v14_1_a_new_chain_is_started_by_a_statement_not_by_abstaining_members() {
    for statement in [None, Some(0)] {
        let dir = tempfile::tempdir().unwrap();
        let mut others: Vec<Node> = (1..N)
            .map(|i| tenure8_member(i, &log_of(&dir, i), statement))
            .collect();
        let mut late = tenure8_member(0, &log_of(&dir, 0), None);
        let answered = collect(&mut late, &mut others.iter_mut().collect::<Vec<_>>()).await;
        let engine = &late.orch.engine;
        match statement {
            None => {
                assert_eq!(answered, 0);
                assert!(engine.is_abstaining());
            }
            Some(_) => {
                assert_eq!(answered, 3);
                assert_eq!(engine.collected_floor(), Some(8));
            }
        }
    }
}

/// The statement holds after a restart without the flag, for one member and for
/// a chain stopped as a whole before anything was signed, also when the members
/// had abstained first. A member whose log is really lost still abstains.
#[tokio::test]
async fn v14_1_a_new_chain_restarted_before_its_first_signature_goes_on() {
    for abstained_first in [false, true] {
        for restarted in [vec![1], (0..N).collect::<Vec<_>>()] {
            let dir = tempfile::tempdir().unwrap();
            let mut nodes: Vec<Node> = Vec::new();
            for i in 0..N {
                let path = log_of(&dir, i);
                if abstained_first {
                    assert!(tenure8_member(i, &path, None).orch.engine.is_abstaining());
                }
                nodes.push(tenure8_member(i, &path, Some(0)));
            }
            for i in &restarted {
                drop(nodes.remove(usize::from(*i)));
                let node = tenure8_member(*i, &log_of(&dir, *i), None);
                assert!(!node.orch.engine.is_abstaining(), "member {i}");
                nodes.insert(usize::from(*i), node);
            }
            let tc = quorum_tc(9, [0, 1, 2], QuorumCertificate::genesis());
            let block = B256::repeat_byte(0xA1);
            // Member 2 leads view 16.
            for i in [0, 1, 3] {
                assert_eq!(offer_after_tc(&mut nodes[i], &tc, block), [(16, block)]);
            }
            lose_record(nodes.remove(3), &log_of(&dir, 3));
            let lost = tenure8_member(3, &log_of(&dir, 3), None);
            assert!(lost.orch.engine.is_abstaining());
        }
    }
}

/// An ordinary stall silences nobody: every member entered view 16 by TC(9),
/// which covers its Timeouts there. One wiped member gets its floor from the
/// other three.
#[tokio::test]
async fn v14_1_a_stall_does_not_silence_the_members() {
    let dir = tempfile::tempdir().unwrap();
    let tc = quorum_tc(9, [0, 1, 2], QuorumCertificate::genesis());
    let mut nodes: Vec<Node> = (0..N)
        .map(|i| {
            let mut node = tenure8_member(i, &log_of(&dir, i), Some(0));
            let tc = tc_by_others(&node, &tc);
            let engine = &mut node.orch.engine;
            engine.process_view_cert_tc(tc).unwrap();
            assert_eq!(engine.current_view(), 16);
            for _ in 0..3 {
                engine.on_timeout().unwrap();
            }
            assert_eq!((engine.current_view(), engine.signed_watermark()), (16, 16));
            node
        })
        .collect();
    let path = log_of(&dir, 0);
    lose_record(nodes.remove(0), &path);
    let mut wiped = tenure8_member(0, &path, None);
    let mut others: Vec<&mut Node> = nodes.iter_mut().collect();
    assert_eq!(collect(&mut wiped, &mut others).await, 3);
    assert_eq!(collected(&wiped), Some(24));
}

/// Every member of a new chain stopped after its first snapshot and before a signature,
/// and each log is 32 zero bytes without a marker. No floor is accepted there; all
/// abstain, none sends a report or signs. New directories with one common floor go on.
#[tokio::test]
async fn v14_1_a_whole_chain_with_empty_logs_beside_snapshots_waits_for_new_directories() {
    let dir = tempfile::tempdir().unwrap();
    let block = B256::repeat_byte(0xA1);
    let tc9 = quorum_tc(9, [0, 1, 2], QuorumCertificate::genesis());
    let mut nodes = Vec::new();
    for i in 0..N {
        let path = log_of(&dir, i);
        let first = tenure8_member(i, &path, Some(0));
        let snapshot = first.orch.build_snapshot();
        drop(first);
        assert_eq!((snapshot.last_voted_view, snapshot.locked_qc.view), (0, 0));
        std::fs::write(&path, [0u8; 32]).unwrap();
        for floor in [0, 9] {
            refuse_floor_for_lost_vote_log(&path, Some(floor), Some(&snapshot)).unwrap_err();
        }
        crate::persistence::record_started(&path).unwrap();
        nodes.push(tenure8_member(i, &path, None));
    }
    for _ in 0..N {
        let mut asker = nodes.remove(0);
        let mut others: Vec<&mut Node> = nodes.iter_mut().collect();
        assert_eq!(collect(&mut asker, &mut others).await, 0);
        assert_eq!(collected(&asker), None);
        nodes.push(asker);
    }
    for (i, node) in (0..N).zip(&mut nodes) {
        // Member 2 leads view 16.
        if i != 2 {
            assert_eq!(offer_after_tc(node, &tc9, block), []);
        }
        node.orch.engine.on_timeout().unwrap();
        assert!(node.orch.engine.is_abstaining());
        let record = load_vote_log(&log_of(&dir, i)).unwrap();
        assert_eq!(record.vote_floor, VOTE_FLOOR_UNKNOWN);
        let signed = record.last_voted_view + record.last_commit_voted_view;
        assert_eq!(signed + record.last_timeout_view, 0);
    }
    drop(nodes);

    let dir = tempfile::tempdir().unwrap();
    for i in [0, 1, 3] {
        let mut node = tenure8_member(i, &log_of(&dir, i), Some(9));
        assert_eq!(offer_after_tc(&mut node, &tc9, block), [], "it waits with it");
    }
}

/// The members of a new chain waited without a floor until TC(9) took them to
/// view 16. The view change saves a snapshot, and beside it a start refuses every
/// floor before anything else is checked (F6). Only a member killed before that save
/// takes a floor above the view that the refusal names; it votes in view 24.
#[tokio::test]
async fn v14_1_a_new_chain_that_waited_takes_no_floor_beside_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let tc9 = quorum_tc(9, [0, 1, 2], QuorumCertificate::genesis());
    for i in 0..N {
        let path = log_of(&dir, i);
        let mut waiting = tenure8_member(i, &path, None);
        waiting
            .orch
            .engine
            .process_view_cert_tc(tc9.clone())
            .unwrap();
        waiting.orch.engine.on_timeout().unwrap();
        assert!(waiting.orch.engine.is_abstaining());
        let snapshot = waiting.orch.build_snapshot();
        assert_eq!(snapshot.current_view, 16);
        drop(waiting);
        for floor in [0, 17, 1_000] {
            let refused = refuse_floor_for_lost_vote_log(&path, Some(floor), Some(&snapshot));
            let error = refused.unwrap_err().to_string();
            assert!(
                error.contains("every member takes a new data directory"),
                "{error}"
            );
        }
        for floor in [0, 16] {
            let error = floor_check(&path, Some(floor)).unwrap_err().to_string();
            assert!(error.contains("least accepted floor is 17"), "{error}");
        }
        // Without the snapshot it is a used directory all the same.
        let journal = classify_journal(&path).unwrap();
        for floor in [17, 1_000] {
            let refused =
                crate::given_floor::given_floor_of_a_start(&path, journal, Some(floor), None);
            assert!(refused.is_err(), "{floor}");
        }
    }
}

/// The members waited up to view 16 and signed Timeouts; TC(9) made of them is still
/// valid. All start over in new data directories. With floor 0 there a member could be
/// taken into view 16 and vote. With one common floor 17 nobody votes there, and nobody
/// signs anything at all: every member waits for a commit.
#[tokio::test]
async fn v14_1_a_chain_with_a_common_floor_alone_waits() {
    let genesis = QuorumCertificate::genesis();
    let old_tc = quorum_tc(9, [0, 1, 2], genesis.clone());
    let block = B256::repeat_byte(0xA1);
    let (asker, nonce) = (PeerId::random(), B256::repeat_byte(7));

    let dir = tempfile::tempdir().unwrap();
    let mut unsafe_voter = tenure8_member(1, &log_of(&dir, 1), Some(0));
    let mut other = tenure8_member(0, &log_of(&dir, 0), Some(0));
    assert_eq!(
        offer_after_tc(&mut unsafe_voter, &old_tc, block),
        [(16, block)]
    );
    assert!(answer(&mut other, asker, nonce).await.is_some());

    let dir = tempfile::tempdir().unwrap();
    let mut nodes: Vec<Node> = (0..N)
        .map(|i| tenure8_member(i, &log_of(&dir, i), Some(17)))
        .collect();
    assert_eq!(offer_after_tc(&mut nodes[1], &old_tc, block), []);
    nodes.remove(1);
    let path = log_of(&dir, 1);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    nodes.insert(1, tenure8_member(1, &path, Some(17)));

    // With the floor alone every member waits, and nobody makes the commit.
    for node in nodes.iter_mut() {
        let view = node.orch.engine.current_view();
        while node.orch.output_rx.try_recv().is_ok() {}
        node.orch.engine.on_timeout().unwrap();
        while let Ok(output) = node.orch.output_rx.try_recv() {
            assert!(!matches!(output, EngineOutput::BroadcastMessage(_)));
        }
        assert_eq!(node.orch.engine.current_view(), view);
        assert_eq!(answer(node, asker, nonce).await, None);
    }
}

/// A marked log beside an entry record of view 16. Expected: no vote in 16, with
/// or without the flag, and votes in view 24.
#[tokio::test]
async fn v14_1_a_marked_log_beside_a_later_entry_record() {
    for floor in [None, Some(0)] {
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(&dir, 1);
        let mut member = tenure8_member(1, &path, Some(0));
        let copy = std::fs::read(&path).unwrap();
        assert_eq!(copy.len(), 40);
        let tc9 = quorum_tc(9, [0, 1, 2], QuorumCertificate::genesis());
        let (first, second) = (B256::repeat_byte(0xA1), B256::repeat_byte(0xB2));
        assert_eq!(offer_after_tc(&mut member, &tc9, first), [(16, first)]);
        assert_eq!(std::fs::read(&path).unwrap()[32..], *b"N42STRT1");
        drop(member);

        std::fs::write(&path, copy).unwrap();
        let mut member = tenure8_member(1, &path, floor);
        assert_eq!(member.orch.engine.vote_floor(), 16);
        assert_eq!(offer_after_tc(&mut member, &tc9, second), []);
        let tc16 = quorum_tc(16, [0, 1, 2], QuorumCertificate::genesis());
        assert_eq!(offer_after_tc(&mut member, &tc16, second), [(24, second)]);
    }
}
