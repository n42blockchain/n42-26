//! `N42_BODY_AHEAD=1`: a body before its proposal is bytes in memory.

use super::*;
use n42_network::PeerId;

const TRAILER: &[u8] = b"N42BHA02";

const PARENT: B256 = B256::repeat_byte(0x01);

fn block(view: u64, byte: u8) -> (B256, BlockDataBroadcast) {
    let hash = B256::repeat_byte(byte);
    let payload = test_execution_data(PARENT, hash);
    let block = BlockDataBroadcast {
        block_hash: hash,
        view,
        payload_json: serde_json::to_vec(&payload).unwrap(),
        timestamp: 1,
        execution_output: None,
        leader_ready_unix_ms: 0,
        native_header_rlp: None,
    };
    (hash, block)
}

fn ahead(view: u64, byte: u8) -> (B256, Vec<u8>) {
    let (hash, block) = block(view, byte);
    (hash, [&bincode::serialize(&block).unwrap(), TRAILER].concat())
}

/// A voter that takes bodies ahead, the peer of every view's leader, another
/// peer, and the current view.
fn voter() -> (ConsensusService, Arc<MockExecutionLayer>, PeerId, PeerId, u64) {
    let (engine, output_rx) = make_test_engine();
    let view = engine.current_view();
    let leader = engine.leader_index_of_view(view + 1);
    let (lead, other) = (PeerId::random(), PeerId::random());
    let network = MockConsensusNetwork::with_peers(vec![(leader, lead), (9, other)]);
    let (_net_event_tx, net_event_rx) = mpsc::channel(8);
    let mock =
        Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    orch.el = Some(mock.clone());
    assert!(!orch.body_ahead, "off by default");
    orch.body_ahead = true;
    (orch, mock, lead, other, view)
}

async fn arrive(orch: &mut ConsensusService, source: PeerId, data: Vec<u8>) {
    orch.handle_network_event(NetworkEvent::BlockAnnouncement { source, data }).await;
}

/// Long enough for an import that was started to reach the execution layer.
async fn imports(mock: &MockExecutionLayer, wanted: usize) -> Vec<B256> {
    for _ in 0..if wanted == 0 { 10 } else { 400 } {
        if wanted > 0 && mock.new_payload_hashes().len() >= wanted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    mock.new_payload_hashes()
}

#[tokio::test(flavor = "current_thread")]
async fn a_body_ahead_is_held_only_from_its_leader_and_within_bounds() {
    let (mut orch, mock, lead, other, view) = voter();
    let (hash, body) = ahead(view + 1, 0x21);
    arrive(&mut orch, other, body.clone()).await;
    arrive(&mut orch, PeerId::random(), body.clone()).await;
    arrive(&mut orch, lead, ahead(view + 2, 0x22).1).await;
    arrive(&mut orch, lead, TRAILER.to_vec()).await;
    let mut oversized = body[..body.len() - 8].to_vec();
    oversized.resize(64 << 20, 0);
    oversized.extend_from_slice(TRAILER);
    arrive(&mut orch, lead, oversized).await;
    assert!(orch.bodies_ahead.is_empty());

    arrive(&mut orch, lead, body.clone()).await;
    arrive(&mut orch, lead, body).await;
    assert_eq!(orch.bodies_ahead.len(), 1, "one hash is held once");
    arrive(&mut orch, lead, ahead(view + 1, 0x23).1).await;
    arrive(&mut orch, lead, ahead(view + 1, 0x24).1).await;
    assert_eq!(orch.bodies_ahead.len(), 2, "two at most");

    assert!(orch.pending_block_data.is_empty(), "neither cached nor served");
    assert!(imports(&mock, 0).await.is_empty());
    assert!(orch.take_body_ahead(hash).is_some());
}

/// A leader that sends two bodies for one view: the proposal picks one.
#[tokio::test(flavor = "current_thread")]
async fn the_proposal_picks_one_of_two_bodies() {
    let (mut orch, mock, lead, _, view) = voter();
    let (first, body) = ahead(view, 0x31);
    arrive(&mut orch, lead, body.clone()).await;
    let (second, other_body) = ahead(view, 0x32);
    arrive(&mut orch, lead, other_body).await;
    orch.handle_engine_output(EngineOutput::ExecuteBlock(second)).await;
    assert_eq!(imports(&mock, 1).await, [second]);
    assert!(orch.bodies_ahead.is_empty(), "the other one goes");
    assert!(!orch.pending_block_data.contains_key(&first));
    assert_eq!(
        orch.pending_block_data.get(&second).map(|data| data.ends_with(TRAILER)),
        Some(false),
        "kept as ordinary block data"
    );
}

/// A sealed block that is never proposed leaves nothing, and its successor
/// for the view after comes as usual.
#[tokio::test(flavor = "current_thread")]
async fn a_body_never_proposed_goes_with_its_view() {
    let (mut orch, mock, lead, _, view) = voter();
    arrive(&mut orch, lead, ahead(view + 1, 0x41).1).await;
    orch.handle_engine_output(EngineOutput::ViewChanged { new_view: view + 1 }).await;
    assert_eq!(orch.bodies_ahead.len(), 1, "its view has just begun");
    orch.handle_engine_output(EngineOutput::ViewChanged { new_view: view + 2 }).await;
    assert!(orch.bodies_ahead.is_empty());
    assert!(orch.pending_block_data.is_empty());
    assert!(imports(&mock, 0).await.is_empty());
}

/// The proposal first, the body after it: handled at once.
#[tokio::test(flavor = "current_thread")]
async fn a_body_behind_its_proposal_is_not_held() {
    let (mut orch, mock, lead, _, view) = voter();
    let (hash, body) = ahead(view, 0x51);
    orch.handle_engine_output(EngineOutput::ExecuteBlock(hash)).await;
    // The end of the parent's commit clears these between the two.
    orch.pending_executions.clear();
    arrive(&mut orch, lead, body).await;
    assert!(orch.bodies_ahead.is_empty());
    assert_eq!(imports(&mock, 1).await, [hash]);
}

/// A body refused before its proposal is asked for when the proposal comes,
/// also where the voter otherwise waits for the push, and its voter still
/// votes in that view. A body that is held is not asked for.
#[tokio::test(flavor = "current_thread")]
async fn a_voter_that_refused_the_body_still_votes_in_its_view() {
    let (hash, body) = ahead(2, 0x71);
    let mut orch = super::native_vote_extends_justify::follower_with_proposal(hash, PARENT);
    let mock =
        Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    orch.el = Some(mock);
    orch.head_block_hash = PARENT;
    orch.body_ahead = true;
    assert!(orch.wants_proposed_block(hash, false));
    assert!(!orch.wants_proposed_block(hash, true), "its push may still come");
    arrive(&mut orch, PeerId::random(), body.clone()).await;
    assert!(orch.bodies_ahead.is_empty());
    assert!(orch.wants_proposed_block(hash, true));
    assert_eq!(super::native_vote_extends_justify::votes(&mut orch), 0);

    orch.handle_block_data(body[..body.len() - TRAILER.len()].to_vec()).await;
    assert!(!orch.wants_proposed_block(hash, true), "it is here");
    let done = tokio::time::timeout(Duration::from_secs(5), orch.eager_import_done_rx.recv())
        .await
        .expect("imported")
        .expect("open");
    let (done_hash, timestamp, parent, number, wire, staking) = done;
    orch.handle_eager_import_done(done_hash, timestamp, parent, number, wire, staking).await;
    assert_eq!(orch.engine.current_view(), 2);
    assert_eq!(super::native_vote_extends_justify::votes(&mut orch), 1);

    let (mut orch, _, lead, _, view) = voter();
    let (hash, body) = ahead(view + 1, 0x72);
    arrive(&mut orch, lead, body).await;
    assert!(!orch.wants_proposed_block(hash, false), "held");
}

/// What the leader sends is the ordinary block data and the trailer; the copy
/// it keeps has no trailer.
#[tokio::test(flavor = "current_thread")]
async fn a_leader_sends_the_whole_block_to_every_peer() {
    let peers = vec![(1, PeerId::random()), (2, PeerId::random())];
    let network = Arc::new(MockConsensusNetwork::with_peers(peers.clone()));
    let (hash, mut block) = block(7, 0x61);
    let payload = std::mem::take(&mut block.payload_json);
    let sent = super::super::body_ahead::send(network.clone(), Arc::new(payload.clone()), block)
        .await
        .expect("sent");
    assert_eq!(sent.peers.len(), 2);
    assert!(peers.iter().all(|(_, peer)| sent.peers.contains(peer)));
    let wire = network.last_block_direct.lock().unwrap().clone();
    assert_eq!(wire, [sent.envelope.as_slice(), TRAILER].concat());
    let read: BlockDataBroadcast = bincode::deserialize(&sent.envelope).unwrap();
    assert_eq!((read.block_hash, read.view), (hash, 7));
    assert_eq!(decompress_payload(&read.payload_json).unwrap(), payload);
}
