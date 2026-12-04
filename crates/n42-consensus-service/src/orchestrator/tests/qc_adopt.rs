//! Cross-client rule "adopting a verified QC advances the view" through the
//! orchestrator: the CP1 anchor Commit QC at start, a `commit_qc/1` anchor
//! during catch-up, and a peer's Status head that starts range catch-up by
//! itself.

use super::*;
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_primitives::consensus::{h2_v4_commit_signing_message, h2_v4_vote_signing_message};

const N: u8 = 4;

fn identity() -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x43),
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

fn signed_qc(view: u64, message: &[u8]) -> QuorumCertificate {
    let signatures: Vec<_> = (1..N).map(|i| test_key(i).sign_h2_v4(message)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    QuorumCertificate {
        view,
        block_hash: B256::repeat_byte(view as u8),
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..N).map(|i| i != 0).collect(),
    }
}

/// A Commit-domain H2-v4 QC over the zero changes hash (what CP1's
/// `commit-qc.bin` and a `commit_qc/1` answer carry).
fn commit_qc(view: u64) -> QuorumCertificate {
    let hash = B256::repeat_byte(view as u8);
    signed_qc(
        view,
        &h2_v4_commit_signing_message(identity(), view, hash, B256::ZERO),
    )
}

/// A Vote-domain H2-v4 QC (not a CP1 anchor).
fn vote_qc(view: u64) -> QuorumCertificate {
    let hash = B256::repeat_byte(view as u8);
    signed_qc(view, &h2_v4_vote_signing_message(identity(), view, hash))
}

/// A fresh member (view 1, genesis lock) with the H2-v4 profile and a
/// network whose commands the test reads.
fn fresh_member() -> (ConsensusService, mpsc::Receiver<NetworkCommand>) {
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_epoch_manager(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
    );
    engine.set_vote_floor(100);
    let (cmd_tx, commands) = mpsc::channel(256);
    let (priority_tx, _priority_rx) = mpsc::channel(64);
    let (_net_tx, net_rx) = mpsc::channel(64);
    let orch = ConsensusService::new(
        engine,
        Arc::new(NetworkHandle::new(cmd_tx, priority_tx)),
        net_rx,
        output_rx,
    )
    .with_h2_v4_participant(identity());
    (orch, commands)
}

fn range_requests(commands: &mut mpsc::Receiver<NetworkCommand>) -> Vec<(PeerId, u64, u64)> {
    std::iter::from_fn(|| commands.try_recv().ok())
        .filter_map(|command| match command {
            NetworkCommand::RequestGov5Range { peer, start, count } => Some((peer, start, count)),
            _ => None,
        })
        .collect()
}

/// (a) A start with neither journal nor snapshot adopts the CP1 anchor
/// Commit QC: lock on it, view `qc.view + 1`, floor and last committed QC
/// untouched.
#[test]
fn cp1_anchor_qc_seeds_the_view_and_lock_at_start() {
    let (orch, _commands) = fresh_member();
    let mut orch = orch.with_cp1_anchor_qc(commit_qc(40));
    assert_eq!(orch.engine.current_view(), 1);
    orch.adopt_cp1_anchor_qc();
    assert_eq!(orch.engine.current_view(), 41);
    assert_eq!(orch.engine.locked_qc().view, 40);
    assert_eq!(orch.engine.last_committed_qc().view, 0, "no commit from it");
    assert_eq!(orch.engine.vote_floor(), 100, "the floor stays");
    assert!(orch.cp1_anchor_qc.is_none(), "adopted once");
}

/// (a) Fail closed: a Vote-domain QC, a forged one, or a node without the
/// H2-v4 profile starts exactly as before (view 1, genesis lock).
#[test]
fn a_bad_cp1_anchor_qc_starts_as_today() {
    let mut forged = commit_qc(40);
    forged.block_hash = B256::repeat_byte(0x99);
    for qc in [vote_qc(40), forged] {
        let (orch, _commands) = fresh_member();
        let mut orch = orch.with_cp1_anchor_qc(qc);
        orch.adopt_cp1_anchor_qc();
        assert_eq!(orch.engine.current_view(), 1);
        assert_eq!(orch.engine.locked_qc().view, 0);
    }

    let (output_tx, output_rx) = mpsc::channel(64);
    let engine = ConsensusEngine::with_epoch_manager(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
    );
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_tx, net_rx) = mpsc::channel(8);
    let mut native = ConsensusService::new(engine, Arc::new(network), net_rx, output_rx)
        .with_cp1_anchor_qc(commit_qc(40));
    native.adopt_cp1_anchor_qc();
    assert_eq!(native.engine.current_view(), 1, "no H2-v4 profile: no seed");
}

/// (b) A verified `commit_qc/1` anchor above the view moves the view to
/// `qc.view + 1` through the QC jump; a lower one never moves it back.
#[test]
fn a_fetched_commit_qc_advances_the_view() {
    let (mut orch, _commands) = fresh_member();
    let wire = n42_network::h2_bridge::quorum_certificate_to_h2(&commit_qc(40)).unwrap();
    orch.adopt_fetched_commit_qc(&wire);
    assert_eq!(orch.engine.current_view(), 41);
    assert_eq!(orch.engine.locked_qc().view, 40);

    let lower = n42_network::h2_bridge::quorum_certificate_to_h2(&commit_qc(30)).unwrap();
    orch.adopt_fetched_commit_qc(&lower);
    assert_eq!(orch.engine.current_view(), 41);
    assert_eq!(orch.engine.locked_qc().view, 40);

    let mut forged = commit_qc(60);
    forged.block_hash = B256::repeat_byte(0x98);
    orch.adopt_fetched_commit_qc(
        &n42_network::h2_bridge::quorum_certificate_to_h2(&forged).unwrap(),
    );
    assert_eq!(
        orch.engine.current_view(),
        41,
        "a forged QC changes nothing"
    );
}

/// A peer's Status head above the execution head by a real gap starts the
/// range client (enforce mode) without any gossiped block, and its first
/// requests go out; a small gap or observe mode does not start it.
#[tokio::test]
async fn a_higher_status_head_starts_range_catchup() {
    let (mut orch, mut commands) = fresh_member();
    orch.range_catchup = crate::range_catchup::RangeCatchup::new(
        crate::range_catchup::RangeCatchupConfig::default(),
        crate::range_catchup::AnchorMode::Enforce,
    );
    orch.head_block_number = 568;
    let peer = PeerId::random();

    orch.note_range_peer_status(peer, 580);
    assert!(!orch.range_catchup.is_active(), "a gap below the threshold");

    orch.note_range_peer_status(peer, 662);
    assert!(orch.range_catchup.is_active());
    assert!(orch.range_catchup.is_status_driven());
    orch.drive_range_catchup().await;
    let requests = range_requests(&mut commands);
    assert!(!requests.is_empty(), "range requests go out");
    assert!(
        requests
            .iter()
            .all(|(to, start, count)| *to == peer && *start > 568 && start + count <= 663),
        "{requests:?}"
    );
    assert_eq!(orch.head_block_number, 568, "nothing executes unanchored");

    let (mut observe, _commands) = fresh_member();
    observe.range_catchup = crate::range_catchup::RangeCatchup::new(
        crate::range_catchup::RangeCatchupConfig::default(),
        crate::range_catchup::AnchorMode::Observe,
    );
    observe.note_range_peer_status(peer, 10_000);
    assert!(
        !observe.range_catchup.is_active(),
        "observe mode: a Status hint alone starts nothing"
    );
}
