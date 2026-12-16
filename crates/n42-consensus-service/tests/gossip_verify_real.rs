//! Verify-before-forward through real gossipsub and the real
//! `SetSnapshotVerifier` (issue 15 item 4; second review item 6).
//!
//! A target node (Profile-1 participant, unbound, member set configured)
//! receives H2 votes on the gov5 `hotstuff_consensus` topic from plain
//! participant swarms acting as members, non-members and sybils.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Address, B256};
use libp2p::futures::StreamExt;
use libp2p::swarm::SwarmEvent;
use libp2p::{Multiaddr, PeerId, Swarm, gossipsub};
use n42_chainspec::ValidatorInfo;
use n42_consensus::ValidatorSet;
use n42_consensus_service::gossip_verifier::{SetSnapshot, SetSnapshotVerifier};
use n42_network::h2_v4::{H2V4ChainIdentity, vote_signing_message};
use n42_network::h2_wire::{H2Message, H2Vote, encode_gov5_gossip_message};
use n42_network::transport::{N42Behaviour, N42BehaviourEvent, TransportConfig};
use n42_network::{NetworkEvent, NetworkService};
use n42_primitives::BlsSecretKey;
use tokio::sync::mpsc;

const IDENTITY: H2V4ChainIdentity = H2V4ChainIdentity {
    chain_id: 94,
    genesis_hash: B256::repeat_byte(0x11),
};

/// Global debugging recorder (the service records on its own threads).
fn snapshotter() -> &'static metrics_util::debugging::Snapshotter {
    static SNAP: std::sync::OnceLock<metrics_util::debugging::Snapshotter> =
        std::sync::OnceLock::new();
    SNAP.get_or_init(|| {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::set_global_recorder(recorder).expect("first recorder");
        snapshotter
    })
}

/// Counter totals over all label sets, from ONE snapshot (taking a
/// snapshot resets the recorder's counters).
fn counter_totals() -> HashMap<String, u64> {
    let mut totals = HashMap::new();
    for (key, _, _, value) in snapshotter().snapshot().into_vec() {
        if std::env::var("GVR_DEBUG").is_ok() {
            eprintln!("GVR metric {:?} {value:?}", key.key());
        }
        if let metrics_util::debugging::DebugValue::Counter(n) = value {
            *totals.entry(key.key().name().to_string()).or_default() += n;
        }
    }
    totals
}

fn transport() -> TransportConfig {
    let mut config = TransportConfig::for_network_size(4);
    config.profile1_max_block_bytes = Some(64 << 20);
    config
}

fn swarm(index: u32) -> Swarm<N42Behaviour> {
    n42_network::transport::build_interop_participant_swarm(
        libp2p::identity::Keypair::generate_ed25519(),
        transport(),
        index,
        IDENTITY.genesis_hash,
    )
    .unwrap()
}

fn validators() -> (Vec<BlsSecretKey>, ValidatorSet) {
    let keys: Vec<BlsSecretKey> = (1..=7u8)
        .map(|seed| BlsSecretKey::key_gen(&[seed; 32]).unwrap())
        .collect();
    let infos: Vec<ValidatorInfo> = keys
        .iter()
        .enumerate()
        .map(|(i, key)| ValidatorInfo {
            address: Address::with_last_byte(i as u8 + 1),
            bls_public_key: key.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    (keys, ValidatorSet::new(&infos, 2))
}

fn vote(key: &BlsSecretKey, voter: u32, view: u64, hash: u8) -> Vec<u8> {
    let block_hash = B256::repeat_byte(hash);
    encode_gov5_gossip_message(&H2Message::Vote(H2Vote {
        view,
        block_hash,
        voter,
        signature: key.sign_h2_v4(&vote_signing_message(IDENTITY, view, block_hash)),
        high_tc: None,
    }))
    .unwrap()
}

/// The real verifier, slowed down so a flood outruns verification on any
/// box (the content check is unchanged).
struct Slow(SetSnapshotVerifier, Duration);

impl n42_network::gossip_verify::GossipVerifier for Slow {
    fn verify(
        &self,
        envelope: &n42_network::h2_v4::H2V4Envelope,
    ) -> n42_network::gossip_verify::Checked {
        std::thread::sleep(self.1);
        self.0.verify(envelope)
    }
    fn epoch_of(&self, view: u64) -> u64 {
        self.0.epoch_of(view)
    }
    fn generation(&self) -> u64 {
        self.0.generation()
    }
    fn signer_count(&self, view: u64) -> Option<u32> {
        self.0.signer_count(view)
    }
}

struct Target {
    peer: PeerId,
    addr: Multiaddr,
    rx: mpsc::Receiver<NetworkEvent>,
    task: tokio::task::JoinHandle<()>,
    /// Dropping the handle closes the command channel and stops the service.
    handle: n42_network::NetworkHandle,
}

async fn start_target(
    members: &[PeerId],
    set: ValidatorSet,
    caps: Option<(usize, usize, Duration)>,
) -> Target {
    let (mut service, handle, rx, _data) = NetworkService::new_profile1_participant(
        swarm(6),
        HashMap::new(),
        false,
        IDENTITY.chain_id,
        IDENTITY.genesis_hash,
        64 << 20,
    )
    .unwrap();
    service
        .trust_signed_messages_without_peer_bindings()
        .unwrap();
    service
        .set_consensus_members(members.iter().copied())
        .unwrap();
    let verifier = SetSnapshotVerifier::new(SetSnapshot::fixed(set, 0));
    match caps {
        Some((hop, global, delay)) => {
            service.set_gossip_verifier_with_caps(Arc::new(Slow(verifier, delay)), hop, global)
        }
        None => service.set_gossip_verifier(Arc::new(verifier)),
    }
    .unwrap();
    service
        .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
        .unwrap();
    let addr = service
        .wait_for_listen_addr(Duration::from_secs(10))
        .await
        .expect("listener");
    let peer = service.local_peer_id();
    let task = tokio::spawn(service.run());
    Target {
        peer,
        addr,
        rx,
        task,
        handle,
    }
}

/// Connects `peer` to the target and waits until the target is subscribed to
/// the gov5 H2 topic from `peer`'s point of view.
async fn join(peer: &mut Swarm<N42Behaviour>, target: &Target) {
    let topic = n42_network::gossipsub::topics::gov5_h2_topic(IDENTITY.genesis_hash);
    peer.behaviour_mut().gossipsub.subscribe(&topic).unwrap();
    peer.dial(target.addr.clone()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = peer.select_next_some().await;
            if std::env::var("GVR_DEBUG").is_ok() {
                eprintln!("JOIN {event:?}");
            }
            if let SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(
                gossipsub::Event::Subscribed { peer_id, topic: t },
            )) = event
                && peer_id == target.peer
                && t == topic.hash()
            {
                break;
            }
        }
    })
    .await
    .expect("target subscribed");
}

/// Publishes each message and keeps driving the swarm for `settle`.
async fn publish(peer: &mut Swarm<N42Behaviour>, messages: Vec<Vec<u8>>, settle: Duration) {
    let topic = n42_network::gossipsub::topics::gov5_h2_topic(IDENTITY.genesis_hash);
    for (i, data) in messages.into_iter().enumerate() {
        let _ = peer.behaviour_mut().gossipsub.publish(topic.clone(), data);
        // Bursts of 100, then let the swarm flush.
        if i % 100 == 99 {
            drive(peer, Duration::from_millis(5)).await;
        }
    }
    drive(peer, settle).await;
}

async fn drive(peer: &mut Swarm<N42Behaviour>, time: Duration) {
    let _ = tokio::time::timeout(time, async {
        loop {
            peer.select_next_some().await;
        }
    })
    .await;
}

/// Votes handed to the node: (voter, view).
async fn delivered(rx: &mut mpsc::Receiver<NetworkEvent>, wait: Duration) -> Vec<(u32, u64)> {
    let mut out = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(wait, rx.recv()).await {
        if let NetworkEvent::Gov5H2Message { message, .. } = event
            && let H2Message::Vote(v) = *message
        {
            out.push((v.voter, v.view));
        }
    }
    out
}

/// H1 regression: a non-member relays an honest vote first, a member relays
/// the same bytes second (a duplicate for gossipsub); the vote is delivered.
/// Then a non-member that floods forgeries first: it is cut below
/// gossipsub, and the member's copy of the next honest vote is delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_honest_vote_relayed_first_by_a_non_member_is_still_delivered() {
    let (keys, set) = validators();
    let mut member = swarm(1);
    let mut outsider = swarm(0);
    let mut flooder = swarm(2);
    let mut target = start_target(&[*member.local_peer_id()], set, None).await;
    join(&mut outsider, &target).await;
    join(&mut member, &target).await;
    join(&mut flooder, &target).await;

    let honest = vote(&keys[3], 3, 10, 0x33);
    publish(
        &mut outsider,
        vec![honest.clone()],
        Duration::from_millis(500),
    )
    .await;
    publish(&mut member, vec![honest], Duration::from_millis(500)).await;
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![(3, 10)]
    );

    let forger = BlsSecretKey::key_gen(&[99; 32]).unwrap();
    let junk: Vec<Vec<u8>> = (0..200u64)
        .map(|i| vote(&forger, 3, 11 + i, 0x40))
        .collect();
    publish(&mut flooder, junk, Duration::from_secs(2)).await;
    assert!(
        !flooder.is_connected(&target.peer),
        "a non-member flooding forgeries is cut"
    );
    let honest = vote(&keys[4], 4, 12, 0x44);
    publish(&mut member, vec![honest], Duration::from_millis(500)).await;
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![(4, 12)]
    );
    target.task.abort();
}

/// A member relaying forgeries (an older release that does not verify) stays
/// connected and unpenalised; its valid vote is delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_relaying_forgeries_stays_connected() {
    let (keys, set) = validators();
    let mut member = swarm(1);
    let mut target = start_target(&[*member.local_peer_id()], set, None).await;
    join(&mut member, &target).await;
    let forger = BlsSecretKey::key_gen(&[98; 32]).unwrap();
    let mut messages: Vec<Vec<u8>> = (0..200u64)
        .map(|i| vote(&forger, 2, 20 + i, 0x50))
        .collect();
    messages.push(vote(&keys[5], 5, 30, 0x55));
    publish(&mut member, messages, Duration::from_secs(3)).await;
    assert!(
        member.is_connected(&target.peer),
        "a member is counted, never cut"
    );
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![(5, 30)]
    );
    target.task.abort();
}

/// Cap flood: the global queue is small (32) and each verification takes 20 ms
/// more than the real check (so the flood outruns it). Three MEMBER hops (older
/// releases relaying without verifying: never cut) flood forgeries that copy
/// real validator indices in the live view and invent far views; six other
/// members relay the seven real votes of view 40. The flood reaches the cap
/// (entries are evicted) and all seven real votes are delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cap_flood_through_gossipsub_keeps_every_real_vote() {
    let _ = snapshotter();
    let (keys, set) = validators();
    let mut members: Vec<Swarm<N42Behaviour>> = (0..6).map(swarm).collect();
    let mut flooders: Vec<Swarm<N42Behaviour>> = (0..3).map(|_| swarm(0)).collect();
    let member_ids: Vec<PeerId> = members
        .iter()
        .chain(flooders.iter())
        .map(|m| *m.local_peer_id())
        .collect();
    let mut target =
        start_target(&member_ids, set, Some((64, 32, Duration::from_millis(20)))).await;
    for peer in members.iter_mut().chain(flooders.iter_mut()) {
        join(peer, &target).await;
    }
    // The target's committed view is 39: views 39..=43 can be protected.
    let qc = n42_network::h2_wire::encode_h2_qc(&n42_network::h2_wire::H2QuorumCertificate {
        view: 39,
        block_hash: B256::repeat_byte(0x39),
        aggregate_signature: vec![0; 96],
        signers_bitmap: vec![7, 0, 0x7f],
    })
    .unwrap();
    target.handle.note_committed_qc(qc).unwrap();
    let _ = counter_totals();
    let forger = BlsSecretKey::key_gen(&[97; 32]).unwrap();
    let floods = flooders.iter_mut().enumerate().map(|(s, flooder)| {
        let junk: Vec<Vec<u8>> = (0..1500u64)
            .map(|i| {
                let view = if i.is_multiple_of(2) { 40 } else { 5_000 + i };
                vote(&forger, (i % 7) as u32, view, 0x60 + s as u8)
            })
            .collect();
        publish(flooder, junk, Duration::from_secs(4))
    });
    let reals = members.iter_mut().enumerate().map(|(m, member)| {
        let mut votes = vec![vote(&keys[m], m as u32, 40, 0x77)];
        if m == 0 {
            votes.push(vote(&keys[6], 6, 40, 0x77));
        }
        async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            publish(member, votes, Duration::from_secs(4)).await;
        }
    });
    let _ = tokio::join!(
        libp2p::futures::future::join_all(floods),
        libp2p::futures::future::join_all(reals)
    );
    let mut got: Vec<(u32, u64)> = delivered(&mut target.rx, Duration::from_secs(3))
        .await
        .into_iter()
        .filter(|(_, view)| *view == 40)
        .collect();
    got.sort_unstable();
    got.dedup();
    let totals = counter_totals();
    let get = |name: &str| totals.get(name).copied().unwrap_or(0);
    eprintln!(
        "GVR cap flood: evicted {}, verified {}, cut {}",
        get("n42_gossip_verify_evicted_total"),
        get("n42_gossip_verify_total"),
        get("n42_gossip_verify_peer_cut_total")
    );
    assert_eq!(got, (0..7).map(|v| (v, 40)).collect::<Vec<_>>());
    assert!(
        get("n42_gossip_verify_evicted_total") > 0,
        "the flood reached the global cap"
    );
    for flooder in &flooders {
        assert!(flooder.is_connected(&target.peer));
    }
    target.task.abort();
}
