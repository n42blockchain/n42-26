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
use n42_network::gossip_verify::QueueCaps;
use n42_network::h2_v4::{H2V4ChainIdentity, timeout_signing_message, vote_signing_message};
use n42_network::h2_wire::{
    H2Message, H2QuorumCertificate, H2Timeout, H2Vote, encode_gov5_gossip_message,
};
use n42_network::transport::{N42Behaviour, N42BehaviourEvent, TransportConfig};
use n42_network::{NetworkEvent, NetworkService};
use n42_primitives::BlsSecretKey;
use n42_primitives::bls::AggregateSignature;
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

/// The recorder is process-global: tests run one at a time so each reads
/// its own counters.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
}

struct Target {
    peer: PeerId,
    addr: Multiaddr,
    rx: mpsc::Receiver<NetworkEvent>,
    task: tokio::task::JoinHandle<()>,
    /// Dropping the handle closes the command channel and stops the service.
    _handle: n42_network::NetworkHandle,
}

async fn start_target(
    members: &[PeerId],
    set: ValidatorSet,
    caps: Option<(QueueCaps, Duration)>,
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
        Some((caps, delay)) => {
            service.set_gossip_verifier_with_caps(Arc::new(Slow(verifier, delay)), caps)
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
        _handle: handle,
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

/// H2 messages handed to the node: (kind, signer, view).
async fn delivered(rx: &mut mpsc::Receiver<NetworkEvent>, wait: Duration) -> Vec<(char, u32, u64)> {
    let mut out = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(wait, rx.recv()).await {
        if let NetworkEvent::Gov5H2Message { message, .. } = event {
            match *message {
                H2Message::Vote(v) => out.push(('v', v.voter, v.view)),
                H2Message::Timeout(t) => out.push(('t', t.sender, t.view)),
                _ => {}
            }
        }
    }
    out
}

/// A real QC for view 39 signed by validators 0..5 (7-validator bitmap).
fn high_qc(keys: &[BlsSecretKey]) -> H2QuorumCertificate {
    let block_hash = B256::repeat_byte(0x39);
    let message = vote_signing_message(IDENTITY, 39, block_hash);
    let signatures: Vec<_> = keys[..5].iter().map(|k| k.sign_h2_v4(&message)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    H2QuorumCertificate {
        view: 39,
        block_hash,
        aggregate_signature: AggregateSignature::aggregate(&refs)
            .unwrap()
            .to_bytes()
            .to_vec(),
        // count = 7 (little endian), then signers 0..5.
        signers_bitmap: vec![7, 0, 0b0001_1111],
    }
}

fn timeout(keys: &[BlsSecretKey], sender: u32, view: u64) -> Vec<u8> {
    encode_gov5_gossip_message(&H2Message::Timeout(H2Timeout {
        view,
        high_qc: high_qc(keys),
        sender,
        signature: keys[sender as usize].sign_h2_v4(&timeout_signing_message(IDENTITY, view)),
        high_tc: None,
    }))
    .unwrap()
}

fn caps(member_hop: usize, non_member_hop: usize, non_member_total: usize) -> QueueCaps {
    QueueCaps {
        member_hop,
        non_member_hop,
        non_member_total,
    }
}

fn counter(totals: &HashMap<String, u64>, name: &str) -> u64 {
    totals.get(name).copied().unwrap_or(0)
}

/// H1 regression: a non-member relays an honest vote first and a member
/// relays the same bytes second (a duplicate for gossipsub): delivered. A
/// non-member then floods forgeries until it is cut and only AFTER that
/// relays an honest vote, which the member also relays: delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_honest_vote_relayed_first_by_a_non_member_is_still_delivered() {
    let _serial = SERIAL.lock().await;
    let _ = counter_totals();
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
        vec![('v', 3, 10)]
    );

    let forger = BlsSecretKey::key_gen(&[99; 32]).unwrap();
    let honest = vote(&keys[4], 4, 12, 0x44);
    let mut messages: Vec<Vec<u8>> = (0..200u64)
        .map(|i| vote(&forger, 3, 11 + i, 0x40))
        .collect();
    messages.push(honest.clone());
    publish(&mut flooder, messages, Duration::from_secs(2)).await;
    assert!(
        !flooder.is_connected(&target.peer),
        "a non-member flooding forgeries is cut"
    );
    publish(&mut member, vec![honest], Duration::from_millis(500)).await;
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![('v', 4, 12)]
    );
    target.task.abort();
}

/// A member relaying forgeries stays connected and unpenalised; its valid
/// vote is delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_relaying_forgeries_stays_connected() {
    let _serial = SERIAL.lock().await;
    let _ = counter_totals();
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
        vec![('v', 5, 30)]
    );
    target.task.abort();
}

/// The shared non-member pool is full (cap 8) from three sybils that keep
/// flooding; then a fresh non-member relays an honest vote first and a
/// member relays it second. The vote is delivered (the pool never evicts).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_non_member_pool_loses_no_honest_vote() {
    let _serial = SERIAL.lock().await;
    let _ = counter_totals();
    let (keys, set) = validators();
    let mut member = swarm(1);
    let mut outsider = swarm(0);
    let mut sybils: Vec<Swarm<N42Behaviour>> = (0..3).map(|_| swarm(0)).collect();
    let mut target = start_target(
        &[*member.local_peer_id()],
        set,
        Some((caps(1024, 10_000, 8), Duration::from_millis(20))),
    )
    .await;
    for peer in sybils.iter_mut().chain([&mut member, &mut outsider]) {
        join(peer, &target).await;
    }
    let forger = BlsSecretKey::key_gen(&[96; 32]).unwrap();
    let floods = sybils.iter_mut().enumerate().map(|(s, sybil)| {
        let junk: Vec<Vec<u8>> = (0..300u64)
            .map(|i| vote(&forger, 1, 100 + i, 0x80 + s as u8))
            .collect();
        publish(sybil, junk, Duration::from_secs(1))
    });
    let _ = libp2p::futures::future::join_all(floods).await;
    let honest = vote(&keys[2], 2, 50, 0x22);
    publish(
        &mut outsider,
        vec![honest.clone()],
        Duration::from_millis(300),
    )
    .await;
    publish(&mut member, vec![honest], Duration::from_secs(4)).await;
    let got = delivered(&mut target.rx, Duration::from_secs(4)).await;
    assert!(got.contains(&('v', 2, 50)), "{got:?}");
    let totals = counter_totals();
    eprintln!(
        "GVR pool: paused {}",
        counter(&totals, "n42_gossip_verify_paused_total")
    );
    target.task.abort();
}

/// Restart under flood (the target knows no committed view) and a six-view
/// timeout run under flood. Member caps are 64 and verification is slowed
/// by 20 ms (real content check unchanged); three member hops (older
/// releases relaying without verifying, never cut) flood forgeries. Six
/// other members relay every validator's vote for view 40 and Timeouts for
/// views 41..=46. Every one is verified and delivered; the flooding members
/// are paused, not disconnected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn under_a_member_flood_every_honest_vote_and_timeout_is_delivered() {
    let _serial = SERIAL.lock().await;
    let _ = counter_totals();
    let (keys, set) = validators();
    let mut members: Vec<Swarm<N42Behaviour>> = (0..6).map(swarm).collect();
    let mut flooders: Vec<Swarm<N42Behaviour>> = (0..3).map(|_| swarm(0)).collect();
    let member_ids: Vec<PeerId> = members
        .iter()
        .chain(flooders.iter())
        .map(|m| *m.local_peer_id())
        .collect();
    let mut target = start_target(
        &member_ids,
        set,
        Some((caps(64, 64, 256), Duration::from_millis(20))),
    )
    .await;
    for peer in members.iter_mut().chain(flooders.iter_mut()) {
        join(peer, &target).await;
    }
    let _ = counter_totals();
    let forger = BlsSecretKey::key_gen(&[97; 32]).unwrap();
    let floods = flooders.iter_mut().enumerate().map(|(s, flooder)| {
        let junk: Vec<Vec<u8>> = (0..1500u64)
            .map(|i| {
                let view = if i.is_multiple_of(2) {
                    40 + i % 7
                } else {
                    5_000 + i
                };
                vote(&forger, (i % 7) as u32, view, 0x60 + s as u8)
            })
            .collect();
        publish(flooder, junk, Duration::from_secs(6))
    });
    let reals = members.iter_mut().enumerate().map(|(m, member)| {
        let mut messages = Vec::new();
        let mine: Vec<usize> = if m == 0 { vec![0, 6] } else { vec![m] };
        for v in &mine {
            messages.push(vote(&keys[*v], *v as u32, 40, 0x77));
        }
        for view in 41..=46 {
            for v in &mine {
                messages.push(timeout(&keys, *v as u32, view));
            }
        }
        async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            publish(member, messages, Duration::from_secs(6)).await;
        }
    });
    let _ = tokio::join!(
        libp2p::futures::future::join_all(floods),
        libp2p::futures::future::join_all(reals)
    );
    let mut got = delivered(&mut target.rx, Duration::from_secs(5)).await;
    got.sort_unstable();
    got.dedup();
    let mut want: Vec<(char, u32, u64)> = (0..7).map(|v| ('v', v, 40)).collect();
    for view in 41..=46 {
        want.extend((0..7).map(|v| ('t', v, view)));
    }
    want.sort_unstable();
    let totals = counter_totals();
    eprintln!(
        "GVR member flood: paused {}, verified {}, delivered {} of {}",
        counter(&totals, "n42_gossip_verify_paused_total"),
        counter(&totals, "n42_gossip_verify_total"),
        got.iter().filter(|m| want.contains(m)).count(),
        want.len()
    );
    assert_eq!(got, want);
    assert!(
        counter(&totals, "n42_gossip_verify_paused_total") > 0,
        "a member hop reached its cap"
    );
    for flooder in &flooders {
        assert!(
            flooder.is_connected(&target.peer),
            "a member is paused, never cut"
        );
    }
    target.task.abort();
}
