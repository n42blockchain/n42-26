//! TC gap (`/rpc/view_cert/1`, rule draft 3) through in-process
//! orchestrators: the server's choice (R2), the client's triggers and
//! limits (R3), and receipt through the gossip path (R4) compared with the
//! same certificate received by gossip.

use super::*;
use crate::persistence::{FileVoteLog, classify_journal};
use n42_consensus::{EntryCertificate, LeaderSchedule, VoteLogWriter};
use n42_network::h2_bridge::{quorum_certificate_to_h2, timeout_certificate_to_h2};
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_network::h2_wire::{encode_h2_qc, encode_h2_tc};
use n42_network::view_cert::{ViewCertBody, ViewCertResponse};
use n42_network::view_report::ReportCertKind;
use n42_primitives::consensus::{
    Decide, NewView, PrepareQC, TimeoutCertificate, h2_v4_commit_signing_message,
    h2_v4_timeout_signing_message, h2_v4_vote_signing_message,
};

const N: u8 = 4;

fn identity() -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x42),
    }
}

fn profile() -> n42_consensus::protocol::quorum::ConsensusSigningProfile {
    n42_consensus::protocol::quorum::ConsensusSigningProfile::H2V4(identity())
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

fn tenure8() -> LeaderSchedule {
    LeaderSchedule {
        tenure: 8,
        rotate_on_timeout_from: Some(0),
    }
}

fn aggregate(messages: &[u8]) -> n42_primitives::bls::BlsSignature {
    let signatures: Vec<_> = (1..N).map(|i| test_key(i).sign_h2_v4(messages)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap()
}

/// A Vote-domain QC for `view`, signed by members 1-3.
fn vote_qc(view: u64) -> QuorumCertificate {
    let block_hash = B256::repeat_byte(view as u8);
    QuorumCertificate {
        view,
        block_hash,
        aggregate_signature: aggregate(&h2_v4_vote_signing_message(identity(), view, block_hash)),
        signers: (0..N).map(|i| i != 0).collect(),
    }
}

/// A Commit-domain QC for `view` signed over `changes_hash`.
fn commit_qc(view: u64, changes_hash: B256) -> QuorumCertificate {
    let block_hash = B256::repeat_byte(view as u8);
    QuorumCertificate {
        view,
        block_hash,
        aggregate_signature: aggregate(&h2_v4_commit_signing_message(
            identity(),
            view,
            block_hash,
            changes_hash,
        )),
        signers: (0..N).map(|i| i != 0).collect(),
    }
}

/// TC(`view`) over `signed_view`'s timeout message, HighQC `vote_qc(view - 1)`.
fn tc_signed_at(view: u64, signed_view: u64) -> TimeoutCertificate {
    TimeoutCertificate {
        view,
        aggregate_signature: aggregate(&h2_v4_timeout_signing_message(identity(), signed_view)),
        signers: (0..N).map(|i| i != 0).collect(),
        high_qc: vote_qc(view - 1),
    }
}

fn timeout_cert(view: u64) -> TimeoutCertificate {
    tc_signed_at(view, view)
}

fn tc_body(tc: &TimeoutCertificate) -> ViewCertBody {
    ViewCertBody {
        kind: ReportCertKind::Tc as u8,
        changes_hash: B256::ZERO,
        cert: encode_h2_tc(&timeout_certificate_to_h2(tc).unwrap()).unwrap(),
    }
}

fn qc_body(qc: &QuorumCertificate, kind: ReportCertKind, changes_hash: B256) -> ViewCertBody {
    ViewCertBody {
        kind: kind as u8,
        changes_hash,
        cert: encode_h2_qc(&quorum_certificate_to_h2(qc).unwrap()).unwrap(),
    }
}

/// Member `index` in `view` locked on `locked`, tenure 8, Profile 1 on
/// H2-v4, view report and view cert on. `peers` are the known bindings.
fn member(
    index: u8,
    view: u64,
    locked: QuorumCertificate,
    peers: Vec<(u32, PeerId)>,
) -> (ConsensusService, MockConsensusNetwork) {
    let (output_tx, output_rx) = mpsc::channel(256);
    let mut engine = ConsensusEngine::with_recovered_state(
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
    engine.set_leader_schedule(tenure8());
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    with_network(engine, output_rx, peers)
}

fn with_network(
    engine: ConsensusEngine,
    output_rx: mpsc::Receiver<EngineOutput>,
    peers: Vec<(u32, PeerId)>,
) -> (ConsensusService, MockConsensusNetwork) {
    let network = MockConsensusNetwork::with_peers(peers);
    let (_tx, net_rx) = mpsc::channel(64);
    let orch = ConsensusService::new(engine, Arc::new(network.clone()), net_rx, output_rx)
        .with_h2_v4_participant(identity())
        .with_view_report()
        .with_view_cert();
    (orch, network)
}

fn outputs(orch: &mut ConsensusService) -> Vec<String> {
    std::iter::from_fn(|| orch.output_rx.try_recv().ok())
        .map(|output| format!("{output:?}"))
        .collect()
}

async fn ask(
    server: &mut ConsensusService,
    network: &MockConsensusNetwork,
    view: u64,
) -> ViewCertResponse {
    server
        .handle_network_event(NetworkEvent::ViewCertRequest {
            peer: PeerId::random(),
            request_id: 5,
            view,
        })
        .await;
    let mut responses = network.take_view_cert_responses();
    assert_eq!(responses.len(), 1, "one answer per request");
    let (id, response) = responses.pop().unwrap();
    assert_eq!(id, 5);
    response
}

async fn reply(orch: &mut ConsensusService, peer: PeerId, asked: u64, body: ViewCertBody) {
    orch.handle_network_event(NetworkEvent::ViewCertResponse {
        peer,
        view: asked,
        outcome: Ok(ViewCertResponse::Cert(body)),
    })
    .await;
}

// ---------------------------------------------------------------- R2

/// Condition 2 and R2: the server returns a certificate it holds as
/// verified, the highest `enter()`, the QC on a tie, and only above the
/// asked view.
#[tokio::test]
async fn r2_server_answers_its_highest_enter_certificate_qc_on_a_tie() {
    // Locked on QC(15) (enters 16), entered 16 by TC(9) (VAT(9) = 16).
    let (mut server, network) = member(1, 16, vote_qc(15), vec![]);
    server
        .engine
        .restore_view_entry(Some(EntryCertificate::Tc(Box::new(timeout_cert(9)))), true);
    let ViewCertResponse::Cert(body) = ask(&mut server, &network, 15).await else {
        panic!("QC(15) enters 16 > 15");
    };
    assert_eq!(
        body.kind,
        ReportCertKind::VoteQc as u8,
        "tie in enter: the QC"
    );
    assert_eq!(
        body,
        qc_body(&vote_qc(15), ReportCertKind::VoteQc, B256::ZERO)
    );
    assert_eq!(
        ask(&mut server, &network, 16).await,
        ViewCertResponse::Unavailable,
        "nothing enters above 16"
    );

    // Locked on QC(12) (enters 13): TC(9) (enters 16) outranks it.
    let (mut server, network) = member(1, 16, vote_qc(12), vec![]);
    server
        .engine
        .restore_view_entry(Some(EntryCertificate::Tc(Box::new(timeout_cert(9)))), true);
    let ViewCertResponse::Cert(body) = ask(&mut server, &network, 12).await else {
        panic!("TC(9) enters 16 > 12");
    };
    assert_eq!(body, tc_body(&timeout_cert(9)));

    // A held QC that verifies in neither domain is never served.
    let mut forged = vote_qc(15);
    forged.aggregate_signature = vote_qc(14).aggregate_signature;
    let (mut server, network) = member(1, 16, forged, vec![]);
    assert_eq!(
        ask(&mut server, &network, 15).await,
        ViewCertResponse::Unavailable
    );

    // A Commit-domain QC is served as kind 2 with the zero changes_hash.
    let (mut server, network) = member(1, 16, commit_qc(15, B256::ZERO), vec![]);
    let ViewCertResponse::Cert(body) = ask(&mut server, &network, 15).await else {
        panic!("commit QC(15)");
    };
    assert_eq!(
        body,
        qc_body(
            &commit_qc(15, B256::ZERO),
            ReportCertKind::CommitQc,
            B256::ZERO
        )
    );
}

/// R2: unsigned, so a member whose entry journal does not back its vote log
/// (E < S: it sends no view report) still answers.
#[tokio::test]
async fn r2_server_answers_under_the_view_report_silence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let log = Arc::new(FileVoteLog::open(path.clone()).unwrap());
    log.record_vote(12).unwrap();
    let journal = classify_journal(&path).unwrap();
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
    let (mut server, network) = with_network(engine, output_rx, vec![]);
    crate::view_entry::restore_view_entry(&mut server.engine, &path, journal);
    assert!(!server.engine.view_reports_backed(), "E < S");
    let ViewCertResponse::Cert(body) = ask(&mut server, &network, 10).await else {
        panic!("answered despite E < S");
    };
    assert_eq!(
        body,
        qc_body(&vote_qc(10), ReportCertKind::VoteQc, B256::ZERO)
    );
}

// ---------------------------------------------------------------- R4

/// Condition 1: a TC by view_cert goes through the gossiped NewView's TC
/// path: the same view, lock and entry record, and the same engine outputs
/// (no signature beyond what the gossiped NewView causes).
#[tokio::test]
async fn r4_tc_reply_is_processed_exactly_as_the_gossiped_new_view() {
    let peer = PeerId::random();
    let tc = timeout_cert(9);
    let (mut by_cert, cert_net) = member(0, 9, vote_qc(7), vec![]);
    let (mut by_gossip, _) = member(0, 9, vote_qc(7), vec![]);

    reply(&mut by_cert, peer, 9, tc_body(&tc)).await;

    let leader = by_gossip.engine.leader_index_of_view(16);
    let new_view = NewView {
        view: 16,
        timeout_cert: tc.clone(),
        leader,
        signature: profile().sign(&test_key(leader as u8), &profile().new_view_message(16)),
    };
    by_gossip
        .handle_network_event(NetworkEvent::ConsensusMessage {
            source: peer,
            message: Box::new(ConsensusMessage::NewView(new_view)),
        })
        .await;

    for orch in [&by_cert, &by_gossip] {
        assert_eq!(orch.engine.current_view(), 16, "VAT(9) = 16");
        assert_eq!(orch.engine.locked_qc().view, 8, "HighQC adopted");
        assert_eq!(orch.engine.highest_verified_tc().map(|tc| tc.view), Some(9));
    }
    let (a, b) = (outputs(&mut by_cert), outputs(&mut by_gossip));
    assert!(!a.is_empty(), "the advance is announced");
    assert_eq!(a, b, "the same outputs as the gossiped NewView");
    assert!(
        a.iter()
            .all(|o| !o.starts_with("BroadcastMessage") && !o.starts_with("SendToValidator")),
        "nothing signed: {a:?}"
    );
    assert!(cert_net.take_view_cert_penalties().is_empty());
}

/// Condition 1: a QC by view_cert is the unsigned gossip message carrying
/// it (PrepareQC for kind 1): the same jump and outputs as by gossip.
#[tokio::test]
async fn r4_qc_reply_is_processed_exactly_as_the_gossiped_qc() {
    let peer = PeerId::random();
    let qc = vote_qc(20);
    let (mut by_cert, cert_net) = member(0, 9, vote_qc(7), vec![]);
    let (mut by_gossip, _) = member(0, 9, vote_qc(7), vec![]);
    reply(
        &mut by_cert,
        peer,
        9,
        qc_body(&qc, ReportCertKind::VoteQc, B256::ZERO),
    )
    .await;
    by_gossip
        .handle_network_event(NetworkEvent::ConsensusMessage {
            source: peer,
            message: Box::new(ConsensusMessage::PrepareQC(PrepareQC {
                view: 20,
                block_hash: qc.block_hash,
                qc: qc.clone(),
            })),
        })
        .await;
    for orch in [&by_cert, &by_gossip] {
        assert_eq!(orch.engine.current_view(), 21, "QC(20) enters 21");
        assert_eq!(orch.engine.locked_qc().view, 20);
    }
    assert_eq!(outputs(&mut by_cert), outputs(&mut by_gossip));
    assert!(cert_net.take_view_cert_penalties().is_empty());

    // Kind 2 with the zero changes_hash: the Decide path accepts it.
    let (mut node, net) = member(0, 9, vote_qc(7), vec![]);
    reply(
        &mut node,
        peer,
        9,
        qc_body(
            &commit_qc(20, B256::ZERO),
            ReportCertKind::CommitQc,
            B256::ZERO,
        ),
    )
    .await;
    assert_eq!(node.engine.current_view(), 21);
    assert!(net.take_view_cert_penalties().is_empty());
}

/// R4: a reply entering at or below the view is ignored without penalty; a
/// certificate that fails decoding or verification is one penalty and
/// changes nothing.
#[tokio::test]
async fn r4_low_replies_are_ignored_and_bad_certificates_penalized_once() {
    let peer = PeerId::random();
    // TC(9) enters 16: a node already in 16 ignores it.
    let (mut node, net) = member(0, 16, vote_qc(7), vec![]);
    reply(&mut node, peer, 16, tc_body(&timeout_cert(9))).await;
    assert_eq!(node.engine.current_view(), 16);
    assert!(
        net.take_view_cert_penalties().is_empty(),
        "late: no penalty"
    );
    // Even a forged one: nothing is verified below the view.
    reply(&mut node, peer, 16, tc_body(&tc_signed_at(9, 10))).await;
    assert!(net.take_view_cert_penalties().is_empty());

    let (mut node, net) = member(0, 9, vote_qc(7), vec![]);
    // A TC labelled 9 whose aggregate is over view 10.
    reply(&mut node, peer, 9, tc_body(&tc_signed_at(9, 10))).await;
    assert_eq!(node.engine.current_view(), 9);
    assert_eq!(net.take_view_cert_penalties().len(), 1, "one misbehaviour");
    // Certificate bytes that do not decode.
    let mut garbage = tc_body(&timeout_cert(9));
    garbage.cert.truncate(20);
    reply(&mut node, peer, 9, garbage).await;
    assert_eq!(net.take_view_cert_penalties().len(), 1);
    // A Commit QC signed in the Commit domain but sent as kind 1.
    reply(
        &mut node,
        peer,
        9,
        qc_body(
            &commit_qc(20, B256::ZERO),
            ReportCertKind::VoteQc,
            B256::ZERO,
        ),
    )
    .await;
    assert_eq!(net.take_view_cert_penalties().len(), 1);
    // H2-v4 Commit domain: a non-zero carried changes_hash is refused,
    // whether the QC was signed over it or over zero.
    for signed_over in [B256::repeat_byte(0x57), B256::ZERO] {
        reply(
            &mut node,
            peer,
            9,
            qc_body(
                &commit_qc(20, signed_over),
                ReportCertKind::CommitQc,
                B256::repeat_byte(0x57),
            ),
        )
        .await;
        assert_eq!(net.take_view_cert_penalties().len(), 1);
    }
    let mut tc = tc_body(&timeout_cert(9));
    tc.changes_hash = B256::repeat_byte(0x57);
    reply(&mut node, peer, 9, tc).await;
    assert_eq!(net.take_view_cert_penalties().len(), 1);
    assert_eq!(node.engine.current_view(), 9, "nothing applied");
    // An unavailable reply or a no-reply is nothing.
    node.handle_network_event(NetworkEvent::ViewCertResponse {
        peer,
        view: 9,
        outcome: Ok(ViewCertResponse::Unavailable),
    })
    .await;
    node.handle_network_event(NetworkEvent::ViewCertResponse {
        peer,
        view: 9,
        outcome: Err("timeout".into()),
    })
    .await;
    assert!(net.take_view_cert_penalties().is_empty());
}

/// Ruling A on the gossip path: a Decide whose CommitQC is carried with a
/// non-zero changes_hash is refused on H2-v4, whether the QC was signed over
/// that hash or over zero; the zero hash is accepted.
#[tokio::test]
async fn ruling_a_gossip_decide_with_a_non_zero_changes_hash_is_refused() {
    let peer = PeerId::random();
    let non_zero = B256::repeat_byte(0x57);
    let decide = |qc: QuorumCertificate, carried: B256| {
        Box::new(ConsensusMessage::Decide(Decide {
            view: qc.view,
            block_hash: qc.block_hash,
            commit_qc: qc,
            validator_changes_hash: carried,
        }))
    };
    for signed_over in [non_zero, B256::ZERO] {
        let (mut node, _) = member(0, 9, vote_qc(7), vec![]);
        node.handle_network_event(NetworkEvent::ConsensusMessage {
            source: peer,
            message: decide(commit_qc(20, signed_over), non_zero),
        })
        .await;
        assert_eq!(node.engine.current_view(), 9, "refused");
        assert_eq!(node.engine.last_committed_qc().view, 0);
    }
    let (mut node, _) = member(0, 9, vote_qc(7), vec![]);
    node.handle_network_event(NetworkEvent::ConsensusMessage {
        source: peer,
        message: decide(commit_qc(20, B256::ZERO), B256::ZERO),
    })
    .await;
    assert_eq!(node.engine.current_view(), 21);
}

/// R4 (draft 4): a reply this node cannot verify yet (its epoch's set is
/// unknown) is dropped, not buffered, and never a penalty; the scheduled
/// asks stay armed and the next one is still sent.
#[tokio::test]
async fn r4_unknown_epoch_reply_is_dropped_without_penalty_and_asks_continue() {
    let peers: Vec<PeerId> = (0..N).map(|_| PeerId::random()).collect();
    let bindings: Vec<(u32, PeerId)> = (0..N).map(|i| (u32::from(i), peers[i as usize])).collect();
    // Epochs of 20 views and no staged next set: views 20+ are unknown.
    let (output_tx, output_rx) = mpsc::channel(256);
    let mut engine = ConsensusEngine::with_recovered_state(
        0,
        test_key(0),
        EpochManager::with_epoch_length(validator_set(), 20),
        60_000,
        120_000,
        output_tx,
        9,
        vote_qc(7),
        QuorumCertificate::genesis(),
        0,
        0,
    );
    engine.set_leader_schedule(tenure8());
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    assert!(
        engine
            .epoch_manager()
            .known_validator_set_for_view(25)
            .is_none()
    );
    let (mut node, net) = with_network(engine, output_rx, bindings);
    for peer in &peers[1..] {
        node.handle_network_event(NetworkEvent::PeerConnected(*peer))
            .await;
    }
    // (b) armed by an own Timeout(9).
    node.engine.on_timeout().unwrap();
    while let Ok(output) = node.output_rx.try_recv() {
        node.handle_engine_output(output).await;
    }
    let _ = outputs(&mut node);

    // Kind 1 QC(25), kind 2 Commit QC(25), kind 3 TC(21) with HighQC(20):
    // each in the unknown epoch 1, each signed by the genesis set.
    for body in [
        qc_body(&vote_qc(25), ReportCertKind::VoteQc, B256::ZERO),
        qc_body(
            &commit_qc(25, B256::ZERO),
            ReportCertKind::CommitQc,
            B256::ZERO,
        ),
        tc_body(&timeout_cert(21)),
    ] {
        reply(&mut node, peers[1], 9, body).await;
        assert_eq!(node.engine.current_view(), 9, "not applied");
        assert!(net.take_view_cert_penalties().is_empty(), "never a penalty");
        assert!(outputs(&mut node).is_empty(), "nothing buffered or emitted");
    }
    assert!(node.view_cert_deadline().is_some(), "the asks stay armed");

    // The next scheduled ask is still sent to every member.
    let now = std::time::Instant::now();
    if let Some(cert) = node.view_cert.as_mut() {
        cert.asker.on_own_timeout(
            9,
            now - Duration::from_secs(1),
            now + Duration::from_secs(60),
        );
    }
    node.fire_view_cert_ask();
    assert_eq!(requested(&net), sorted(peers[1..].to_vec()));
}

// ---------------------------------------------------------------- R3

fn requested(net: &MockConsensusNetwork) -> Vec<PeerId> {
    let mut peers: Vec<PeerId> = net
        .take_view_cert_requests()
        .into_iter()
        .map(|(peer, _)| peer)
        .collect();
    peers.sort_unstable();
    peers
}

fn sorted(mut peers: Vec<PeerId>) -> Vec<PeerId> {
    peers.sort_unstable();
    peers
}

/// R3(a): after the AM42 start Timeout, in the start view, each member is
/// asked once as soon as its connection is up; (b) is armed by the same
/// Timeout; a view change cancels both.
#[tokio::test]
async fn r3a_start_view_asks_each_member_as_its_connection_comes_up() {
    let peers: Vec<PeerId> = (0..N).map(|_| PeerId::random()).collect();
    let bindings: Vec<(u32, PeerId)> = (0..N).map(|i| (u32::from(i), peers[i as usize])).collect();
    // Member 1 restarts in view 10 (stored view: AM42 start entry).
    let (mut node, net) = member(1, 10, vote_qc(7), bindings);
    node.engine.set_proposal_floor(1);
    node.am42.start_entry_pending = true;
    // Before the AM42 Timeout a connection-up asks nothing.
    for peer in [peers[0], peers[2], peers[3]] {
        node.handle_network_event(NetworkEvent::PeerConnected(peer))
            .await;
    }
    assert!(requested(&net).is_empty());
    node.handle_network_event(NetworkEvent::PeerDisconnected(peers[3]))
        .await;

    // The AM42 start entry announces Timeout(10): the connected members
    // (0 and 2; never itself) are asked for view 10 at once.
    node.track_am42().await;
    assert_eq!(node.engine.current_view(), 10);
    let asked = net.take_view_cert_requests();
    assert!(asked.iter().all(|(_, view)| *view == 10));
    assert_eq!(
        sorted(asked.into_iter().map(|(p, _)| p).collect()),
        sorted(vec![peers[0], peers[2]])
    );
    // Member 3 comes up: asked once; a reconnect asks nothing more.
    node.handle_network_event(NetworkEvent::PeerConnected(peers[3]))
        .await;
    assert_eq!(requested(&net), vec![peers[3]]);
    node.handle_network_event(NetworkEvent::PeerDisconnected(peers[3]))
        .await;
    node.handle_network_event(NetworkEvent::PeerConnected(peers[3]))
        .await;
    assert!(requested(&net).is_empty(), "one ask per member in (a)");

    // The AM42 Timeout is an own Timeout(10): (b) is armed once the loop
    // hands the output over.
    while let Ok(output) = node.output_rx.try_recv() {
        node.handle_engine_output(output).await;
    }
    let due = node.view_cert_deadline().expect("(b) armed");
    let wait = due.saturating_duration_since(tokio::time::Instant::now());
    assert!(
        wait <= Duration::from_secs(1),
        "first ask 1 s after the Timeout"
    );

    // A TC moves the view: every pending ask is cancelled.
    reply(&mut node, peers[0], 10, tc_body(&timeout_cert(10))).await;
    assert_eq!(node.engine.current_view(), 16);
    assert_eq!(node.view_cert_deadline(), None);
    node.handle_network_event(NetworkEvent::PeerConnected(PeerId::random()))
        .await;
    assert!(requested(&net).is_empty());
}

/// mxv1 case B (rule draft 5): a member restarts into its start view while
/// the others, having moved on, are silent. No member has sent a consensus
/// message and there are no bindings, so the validator peer map is empty
/// and every connected peer is unmapped. R3(a) and R3(b) ask the connected
/// unmapped peers (at most n per step), the TC arrives, and the node enters
/// its own tenure in time.
#[tokio::test]
async fn restart_with_an_empty_member_map_asks_the_silent_connected_peers() {
    // The other members' peers and one more connected peer: four, n = 4.
    let silent: Vec<PeerId> = (0..N).map(|_| PeerId::random()).collect();
    // The member leading the tenure that TC(10) leads to (VAT(10) = 16).
    let probe = member(0, 10, vote_qc(7), vec![]).0;
    let me = probe.engine.leader_index_of_view(16) as u8;
    let (mut node, net) = member(me, 10, vote_qc(7), vec![]);
    assert!(net.all_validator_peers().is_empty(), "nobody mapped");
    // Profile 1 without PeerId bindings (mxv1): connected peers count
    // toward AM42's quorum-of-peers gate.
    node.unbound_validator_peers = true;
    node.engine.set_proposal_floor(1);
    node.am42.start_entry_pending = true;
    for peer in &silent {
        node.handle_network_event(NetworkEvent::PeerConnected(*peer))
            .await;
    }

    // R3(a): the AM42 start Timeout(10) asks every connected peer.
    node.track_am42().await;
    assert_eq!(node.engine.current_view(), 10);
    let asked = net.take_view_cert_requests();
    assert!(!asked.is_empty(), "asked > 0");
    assert!(asked.iter().all(|(_, view)| *view == 10));
    assert_eq!(
        sorted(asked.into_iter().map(|(p, _)| p).collect()),
        sorted(silent.clone()),
        "the unmapped connected peers"
    );

    // R3(b): the own Timeout arms the schedule; a due step asks them again
    // (1.05 s after the (a) asks).
    while let Ok(output) = node.output_rx.try_recv() {
        node.handle_engine_output(output).await;
    }
    assert!(node.view_cert_deadline().is_some(), "(b) armed");
    let now = std::time::Instant::now();
    if let Some(cert) = node.view_cert.as_mut() {
        cert.asker.on_own_timeout(
            10,
            now - Duration::from_secs(1),
            now + Duration::from_secs(60),
        );
    }
    node.fire_view_cert_ask();
    let due = node.view_cert_deadline().expect("deferred (b) asks");
    tokio::time::sleep_until(due).await;
    node.fire_view_cert_ask();
    assert_eq!(requested(&net), sorted(silent.clone()), "(b) asks them too");

    // An unmapped peer answers with TC(10), verified as gossip: the node
    // enters view 16, the first view of its own tenure, with no penalty.
    reply(&mut node, silent[0], 10, tc_body(&timeout_cert(10))).await;
    assert_eq!(node.engine.current_view(), 16);
    assert_eq!(node.engine.leader_index_of_view(16), u32::from(me));
    assert!(net.take_view_cert_penalties().is_empty());
    assert_eq!(node.view_cert_deadline(), None, "asks cancelled");
}

/// mxv2: a cold start from a CP1 bundle (no journal, so no AM42 start
/// entry, and a vote floor above the start view, so no Timeout and no
/// R3(b)). The peers connected before the start view was set. Setting the
/// start view asks them (asked > 0), and a TC reply advances the view.
#[tokio::test]
async fn cold_start_asks_the_peers_connected_before_the_start_view() {
    let peers: Vec<PeerId> = (1..N).map(|_| PeerId::random()).collect();
    let (node, net) = member(0, 1, QuorumCertificate::genesis(), vec![]);
    let mut node = node.with_cp1_anchor_qc(commit_qc(40, B256::ZERO));
    assert!(
        !node.am42.start_entry_pending,
        "journal-less: no AM42 start entry"
    );
    for peer in &peers {
        node.handle_network_event(NetworkEvent::PeerConnected(*peer))
            .await;
    }
    assert!(
        requested(&net).is_empty(),
        "nothing armed before the start view"
    );

    node.enter_start_view();
    assert_eq!(node.engine.current_view(), 41, "the CP1 anchor's jump");
    let asked = net.take_view_cert_requests();
    assert!(!asked.is_empty(), "asked > 0");
    assert!(asked.iter().all(|(_, view)| *view == 41));
    assert_eq!(
        sorted(asked.into_iter().map(|(p, _)| p).collect()),
        sorted(peers.clone())
    );
    // Once per peer in the start view: a reconnection is not asked again.
    node.handle_network_event(NetworkEvent::PeerConnected(peers[0]))
        .await;
    assert!(requested(&net).is_empty());

    // A peer's TC(41) advances the view (VAT(41) = 48), with no penalty.
    reply(&mut node, peers[0], 41, tc_body(&timeout_cert(41))).await;
    assert_eq!(node.engine.current_view(), 48);
    assert!(net.take_view_cert_penalties().is_empty());
    assert_eq!(node.view_cert_deadline(), None, "asks cancelled");
}

/// R3 step bound (rule draft 5): every connected mapped member is asked in
/// each step, plus at most n unmapped connected peers, rotating through
/// them across steps; (a) asks at most n unmapped peers in the start view.
#[tokio::test]
async fn ask_steps_bound_unmapped_peers_to_n_and_rotate() {
    let peers: Vec<PeerId> = (0..N).map(|_| PeerId::random()).collect();
    // Members 0 and 1 are mapped (0 is this node); 2 and 3 are not yet.
    let bindings = vec![(0, peers[0]), (1, peers[1])];
    let (mut node, net) = member(0, 10, vote_qc(7), bindings);
    // Seven unmapped connected peers: more than n = 4.
    let unmapped: Vec<PeerId> = sorted((0..7).map(|_| PeerId::random()).collect());
    node.handle_network_event(NetworkEvent::PeerConnected(peers[1]))
        .await;
    for peer in &unmapped {
        node.handle_network_event(NetworkEvent::PeerConnected(*peer))
            .await;
    }

    // (a): the mapped member and the first n unmapped peers.
    node.view_cert_on_start_timeout(10);
    let asked = requested(&net);
    assert_eq!(asked.len(), 1 + N as usize);
    assert!(asked.contains(&peers[1]));
    assert!(!asked.contains(&peers[0]), "never itself");
    // A later connection is not asked under (a): n were already.
    let late = PeerId::random();
    node.handle_network_event(NetworkEvent::PeerConnected(late))
        .await;
    assert!(requested(&net).is_empty());
    node.handle_network_event(NetworkEvent::PeerDisconnected(late))
        .await;

    // (b) steps, 1.05 s apart so the client limit defers nothing.
    let mut steps = Vec::new();
    for _ in 0..2 {
        let now = std::time::Instant::now() + Duration::from_millis(1_100);
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        if let Some(cert) = node.view_cert.as_mut() {
            cert.asker.on_own_timeout(
                10,
                now - Duration::from_secs(1),
                now + Duration::from_secs(60),
            );
        }
        node.fire_view_cert_ask();
        let asked = requested(&net);
        assert_eq!(asked.len(), 1 + N as usize, "the member and n unmapped");
        assert!(asked.contains(&peers[1]), "a mapped member every step");
        steps.push(asked);
    }
    // Rotation: the two steps together reach all seven unmapped peers.
    let reached: std::collections::HashSet<PeerId> = steps
        .iter()
        .flatten()
        .copied()
        .filter(|p| *p != peers[1])
        .collect();
    assert_eq!(reached.len(), unmapped.len());
}

/// R3(b) and the limits: each scheduled ask sends one request to each
/// connected member (never itself), and no member is asked twice within
/// a second whatever the trigger. (Unmapped peers: the step-bound test.)
#[tokio::test]
async fn r3b_scheduled_asks_one_request_per_member_and_the_client_limit() {
    let peers: Vec<PeerId> = (0..N).map(|_| PeerId::random()).collect();
    let bindings: Vec<(u32, PeerId)> = (0..N).map(|i| (u32::from(i), peers[i as usize])).collect();
    let (mut node, net) = member(0, 10, vote_qc(7), bindings);
    for peer in peers.iter().skip(1) {
        node.handle_network_event(NetworkEvent::PeerConnected(*peer))
            .await;
    }
    assert!(requested(&net).is_empty(), "(a) not armed: no AM42 Timeout");

    // The timer's Timeout(10): (b) is armed, nothing is sent at once.
    node.engine.on_timeout().unwrap();
    while let Ok(output) = node.output_rx.try_recv() {
        node.handle_engine_output(output).await;
    }
    assert!(node.view_cert_deadline().is_some());
    node.fire_view_cert_ask();
    assert!(requested(&net).is_empty(), "not due before 1 s");

    // Pretend the first step is due: one request to each other member.
    let now = std::time::Instant::now();
    if let Some(cert) = node.view_cert.as_mut() {
        cert.asker.on_own_timeout(
            10,
            now - Duration::from_secs(1),
            now + Duration::from_secs(60),
        );
    }
    node.fire_view_cert_ask();
    assert_eq!(requested(&net), sorted(peers[1..].to_vec()));
    assert_eq!(node.view_cert_requests_sent(), 3);
    // The same step again (re-anchored, due at once) within the second:
    // the client limiter holds every member back.
    if let Some(cert) = node.view_cert.as_mut() {
        cert.asker.on_own_timeout(
            10,
            now - Duration::from_secs(1),
            now + Duration::from_secs(60),
        );
    }
    node.fire_view_cert_ask();
    assert!(requested(&net).is_empty(), "no member twice within 1.05 s");
    // Deferred, not dropped: the timer is due at the earliest allowed
    // instant, 1.05 s after the first requests, and then sends each once.
    let due = node
        .view_cert_deadline()
        .expect("deferred requests pending");
    let earliest = tokio::time::Instant::from_std(now + Duration::from_millis(1_050));
    assert!(due >= earliest, "never sooner than 1.05 s");
    assert!(due <= earliest + Duration::from_millis(200));
    tokio::time::sleep_until(due).await;
    node.fire_view_cert_ask();
    assert_eq!(
        requested(&net),
        sorted(peers[1..].to_vec()),
        "sent once each"
    );
    assert_eq!(node.view_cert_requests_sent(), 6);

    // Deferred again, then a view change cancels them with every ask.
    if let Some(cert) = node.view_cert.as_mut() {
        let now = std::time::Instant::now();
        cert.asker.on_own_timeout(
            10,
            now - Duration::from_secs(1),
            now + Duration::from_secs(60),
        );
    }
    node.fire_view_cert_ask();
    assert!(requested(&net).is_empty());
    assert!(node.view_cert_deadline().is_some());
    reply(&mut node, peers[1], 10, tc_body(&timeout_cert(10))).await;
    assert_eq!(node.engine.current_view(), 16);
    assert_eq!(node.view_cert_deadline(), None, "deferred asks cancelled");
}

/// SF1(b): a restart into view 10 below its journalled Timeout(12) (a stale
/// snapshot) signs nothing at the start entry, but still arms R3(a): the
/// connected members are asked for view 10.
#[tokio::test]
async fn r3a_restart_below_the_journalled_timeout_still_asks() {
    let peers: Vec<PeerId> = (0..N).map(|_| PeerId::random()).collect();
    let bindings: Vec<(u32, PeerId)> = (0..N).map(|i| (u32::from(i), peers[i as usize])).collect();
    let (mut node, net) = member(1, 10, vote_qc(7), bindings);
    node.engine.set_proposal_floor(1);
    node.engine.set_timeout_floor(12);
    node.am42.start_entry_pending = true;
    for peer in [peers[0], peers[2], peers[3]] {
        node.handle_network_event(NetworkEvent::PeerConnected(peer))
            .await;
    }
    assert!(requested(&net).is_empty());
    node.track_am42().await;
    assert_eq!(node.engine.current_view(), 10);
    let outputs = outputs(&mut node);
    assert!(
        !outputs.iter().any(|o| o.contains("Timeout")),
        "nothing signed below the journal: {outputs:?}"
    );
    let asked = net.take_view_cert_requests();
    assert!(asked.iter().all(|(_, view)| *view == 10));
    assert_eq!(
        sorted(asked.into_iter().map(|(p, _)| p).collect()),
        sorted(vec![peers[0], peers[2], peers[3]])
    );
}
