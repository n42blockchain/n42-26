//! AM50 (`AM50-FINAL-unverifiable-lock-restore.md`, sha256
//! a5fa0323db1efdea87fd799b790a24cd6ed31f412794aa85ad6b494b12a7f816),
//! PR #170 second review LOW-C: a lock kept unverified at restore is never
//! treated as verified by the orchestrator's catch-up paths. It is no range
//! catch-up anchor and seeds no H2-v4 ancestry fetch when a peer connects.
//! A control node holding the same lock unmarked does both.

use super::*;
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_primitives::consensus::{h2_v4_commit_signing_message, h2_v4_vote_signing_message};

const N: u8 = 4;
/// Epochs of 20 views, nothing staged: the set of view 21 is unknown.
const EPOCH_LENGTH: u64 = 20;
const LOCK_VIEW: u64 = 21;

fn identity() -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: 1143,
        genesis_hash: B256::repeat_byte(0x50),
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

fn lock_qc() -> QuorumCertificate {
    let hash = B256::repeat_byte(0x21);
    let message = h2_v4_vote_signing_message(identity(), LOCK_VIEW, hash);
    let signatures: Vec<_> = (1..N).map(|i| test_key(i).sign_h2_v4(&message)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    QuorumCertificate {
        view: LOCK_VIEW,
        block_hash: hash,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..N).map(|i| i != 0).collect(),
    }
}

struct Member {
    orch: ConsensusService,
    commands: mpsc::Receiver<NetworkCommand>,
    priority: mpsc::Receiver<NetworkCommand>,
}

/// A member restored in view 19 with locked_qc.bin QC(21) (the next,
/// unstaged epoch). `restart`: AM48 1.5b runs, so QC(21) is kept and marked
/// unverified at restore (AM50 case 1); otherwise the control holds it
/// unmarked.
fn member(restart: bool) -> Member {
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state(
        0,
        test_key(0),
        EpochManager::with_epoch_length(validator_set(), EPOCH_LENGTH),
        60_000,
        120_000,
        output_tx,
        19,
        lock_qc(),
        QuorumCertificate::genesis(),
        0,
        0,
    );
    engine.set_vote_floor(100);
    let (cmd_tx, commands) = mpsc::channel(256);
    let (priority_tx, priority) = mpsc::channel(256);
    let (_net_tx, net_rx) = mpsc::channel(64);
    let mut orch = ConsensusService::new(
        engine,
        Arc::new(NetworkHandle::new(cmd_tx, priority_tx)),
        net_rx,
        output_rx,
    )
    .with_h2_v4_participant(identity());
    orch.range_catchup = crate::range_catchup::RangeCatchup::new(
        crate::range_catchup::RangeCatchupConfig::default(),
        crate::range_catchup::AnchorMode::Enforce,
    );
    if restart {
        let restart = orch.restore_restart_view().unwrap();
        assert_eq!(
            (restart.view, restart.unverified_lock),
            (LOCK_VIEW + 1, Some(LOCK_VIEW))
        );
    }
    Member {
        orch,
        commands,
        priority,
    }
}

fn block_fetches(member: &mut Member) -> Vec<B256> {
    std::iter::from_fn(|| {
        member
            .priority
            .try_recv()
            .ok()
            .or_else(|| member.commands.try_recv().ok())
    })
    .filter_map(|command| match command {
        NetworkCommand::RequestGov5BlockByHash { block_hash, .. } => Some(block_hash),
        _ => None,
    })
    .collect()
}

fn gossip_block(number: u64) -> n42_network::Gov5GossipBlock {
    n42_network::Gov5GossipBlock {
        block_hash: B256::repeat_byte(0x77),
        header: alloy_consensus::Header {
            number,
            parent_hash: B256::repeat_byte(0x76),
            ..Default::default()
        },
        transactions: Vec::new(),
        rewards: Vec::new(),
        mobile_registry_root: None,
    }
}

/// range_sync.rs: the range client's first round notes the engine's lock
/// as a loose anchor only when it is not marked.
#[test]
fn a_marked_lock_is_no_range_anchor() {
    for restart in [false, true] {
        let mut member = member(restart);
        let lock = member.orch.engine.locked_qc().clone();
        assert_eq!(member.orch.engine.unverified_at_restore(&lock), restart);
        member.orch.head_block_number = 10;
        assert!(member.orch.consider_range_catchup(&gossip_block(500)));
        assert_eq!(
            member.orch.range_catchup.holds_anchor(&lock.block_hash),
            !restart,
            "restart {restart}"
        );
        assert!(
            member
                .orch
                .range_catchup
                .holds_anchor(&B256::repeat_byte(0x77)),
            "the bound block is still an anchor"
        );
    }
}

/// mod.rs (PeerConnected): a marked lock seeds no ancestry fetch and binds
/// no block view; the unmarked control fetches it.
#[tokio::test]
async fn a_marked_lock_seeds_no_ancestry_fetch() {
    for restart in [false, true] {
        let mut member = member(restart);
        let lock = member.orch.engine.locked_qc().clone();
        member
            .orch
            .handle_network_event(NetworkEvent::PeerConnected(PeerId::random()))
            .await;
        assert!(
            member.orch.engine.unverified_at_restore(&lock) == restart,
            "the mark is still there: the guard is what is tested"
        );
        let fetches = block_fetches(&mut member);
        assert_eq!(
            fetches.contains(&lock.block_hash),
            !restart,
            "restart {restart}: {fetches:?}"
        );
        assert_eq!(
            member.orch.h2_v4_block_views.contains_key(&lock.block_hash),
            !restart
        );
    }
}

/// A commit-domain QC(21) over the zero changes hash (the next, unstaged
/// epoch): the engine's last committed QC above its view.
fn committed_qc() -> QuorumCertificate {
    let hash = B256::repeat_byte(0x31);
    let message = h2_v4_commit_signing_message(identity(), LOCK_VIEW, hash, B256::ZERO);
    let signatures: Vec<_> = (1..N).map(|i| test_key(i).sign_h2_v4(&message)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    QuorumCertificate {
        view: LOCK_VIEW,
        block_hash: hash,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..N).map(|i| i != 0).collect(),
    }
}

/// A member restored in view 19 with the genesis lock and a committed
/// QC(21) in the unstaged epoch 1 (engine only: the node's snapshot guard
/// keeps C <= L <= V). `restart`: AM48 1.5b marks C (AM50 7a, the view does
/// not move); otherwise the control holds C unmarked.
fn committed_member(restart: bool) -> Member {
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state(
        0,
        test_key(0),
        EpochManager::with_epoch_length(validator_set(), EPOCH_LENGTH),
        60_000,
        120_000,
        output_tx,
        19,
        QuorumCertificate::genesis(),
        committed_qc(),
        0,
        0,
    );
    engine.set_vote_floor(100);
    let (cmd_tx, commands) = mpsc::channel(256);
    let (priority_tx, priority) = mpsc::channel(256);
    let (_net_tx, net_rx) = mpsc::channel(64);
    let mut orch = ConsensusService::new(
        engine,
        Arc::new(NetworkHandle::new(cmd_tx, priority_tx)),
        net_rx,
        output_rx,
    )
    .with_h2_v4_participant(identity());
    orch.range_catchup = crate::range_catchup::RangeCatchup::new(
        crate::range_catchup::RangeCatchupConfig::default(),
        crate::range_catchup::AnchorMode::Enforce,
    );
    if restart {
        let restart = orch.restore_restart_view().unwrap();
        assert_eq!(
            (restart.view, restart.unverified_committed),
            (19, Some(LOCK_VIEW))
        );
    }
    Member {
        orch,
        commands,
        priority,
    }
}

/// #170 delta review item 5: the strict anchors of a Status-driven start
/// (range_sync.rs `consider_status_catchup`) and of every drive step
/// (`drive_range_catchup`) skip a committed QC marked unverified at
/// restore; the unmarked control notes it.
#[tokio::test]
async fn a_marked_committed_qc_is_no_strict_anchor() {
    for restart in [false, true] {
        let mut member = committed_member(restart);
        let committed = member.orch.engine.last_committed_qc().clone();
        assert_eq!(
            member.orch.engine.unverified_at_restore(&committed),
            restart
        );
        member.orch.head_block_number = 568;
        member.orch.note_range_peer_status(PeerId::random(), 662);
        assert!(member.orch.range_catchup.is_active(), "status start");
        assert_eq!(
            member
                .orch
                .range_catchup
                .holds_anchor(&committed.block_hash),
            !restart,
            "status start, restart {restart}"
        );
        member.orch.drive_range_catchup().await;
        assert_eq!(
            member
                .orch
                .range_catchup
                .holds_anchor(&committed.block_hash),
            !restart,
            "drive step, restart {restart}"
        );
        let _ = block_fetches(&mut member);
    }
}
