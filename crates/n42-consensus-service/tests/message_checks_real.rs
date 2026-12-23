//! The checks before a consensus message is passed on, through real gossipsub
//! and the real `SetVerifier`.
//!
//! A target node (Profile-1 participant with its members' peer ids) receives
//! H2 messages on the gov5 `hotstuff_consensus` topic from plain participant
//! swarms acting as members and strangers.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Address, B256};
use libp2p::futures::StreamExt;
use libp2p::swarm::SwarmEvent;
use libp2p::{Multiaddr, PeerId, Swarm, gossipsub, request_response};
use n42_chainspec::ValidatorInfo;
use n42_consensus::ValidatorSet;
use n42_consensus_service::message_verifier::{MemberSets, SetVerifier};
use n42_network::consensus_msg::{ConsensusMsgRequest, RESULT_TAKEN};
use n42_network::h2_v4::{
    H2V4ChainIdentity, H2V4Envelope, decode_envelope, encode_envelope, timeout_signing_message,
    vote_signing_message,
};
use n42_network::h2_wire::{
    H2HighTc, H2Message, H2QuorumCertificate, H2Timeout, H2Vote, decode_gov5_gossip_message,
    encode_gov5_gossip_message,
};
use n42_network::message_checks::{Checked, EngineMarks, MessageVerifier, QueueCaps};
use n42_network::transport::{N42Behaviour, N42BehaviourEvent, TransportConfig};
use n42_network::{NetworkEvent, NetworkService};
use n42_primitives::BlsSecretKey;
use n42_primitives::bls::AggregateSignature;
use tokio::sync::mpsc;

const IDENTITY: H2V4ChainIdentity = H2V4ChainIdentity {
    chain_id: 94,
    genesis_hash: B256::repeat_byte(0x11),
};

/// The engine's view in the target; its window reaches 50 views beyond.
const ENGINE_VIEW: u64 = 10;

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
        high_tc: H2HighTc::Absent,
    }))
    .unwrap()
}

/// The voter whose votes make [`Slow`] panic.
const PANICS: u32 = 6;

/// A view whose member set [`Slow`] does not know.
const NO_SET: u64 = 45;

/// The real verifier, slowed down so a flood outruns verification on any
/// box (the content check is unchanged).
struct Slow(SetVerifier, Duration);

impl MessageVerifier for Slow {
    fn sender(&self, envelope: &H2V4Envelope) -> Checked {
        std::thread::sleep(self.1);
        if let H2Message::Vote(vote) = &envelope.message {
            assert!(vote.voter != PANICS || vote.view != 13, "asked to panic");
        }
        if matches!(&envelope.message, H2Message::Timeout(t) if t.view == NO_SET) {
            return Checked::NotYet;
        }
        self.0.sender(envelope)
    }
    fn certificates(&self, envelope: &H2V4Envelope) -> Checked {
        self.0.certificates(envelope)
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
    handle.set_consensus_msg_base_eff(Duration::from_secs(24));
    handle.set_consensus_msg_keys(set.all_public_keys().into_iter().cloned().collect());
    let verifier = SetVerifier::new(MemberSets::fixed(set, 0));
    let marks = Arc::new(EngineMarks::default());
    marks.set(ENGINE_VIEW, 5);
    let (caps, delay) = caps.unwrap_or((QueueCaps::default(), Duration::ZERO));
    service
        .check_messages(
            Arc::new(Slow(verifier, delay)),
            marks,
            members.iter().copied(),
            caps,
        )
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
        let message = match event {
            NetworkEvent::Gov5H2Message { message, .. } => Some(*message),
            NetworkEvent::H2V4Message { envelope, .. } => Some(envelope.message),
            _ => None,
        };
        if let Some(message) = message {
            match message {
                H2Message::Vote(v) => out.push(('v', v.voter, v.view)),
                H2Message::Timeout(t) => out.push(('t', t.sender, t.view)),
                _ => {}
            }
        }
    }
    out
}

/// A real QC signed by validators 0..5 (7-validator bitmap).
fn high_qc(keys: &[BlsSecretKey], view: u64) -> H2QuorumCertificate {
    let block_hash = B256::repeat_byte(view as u8);
    let message = vote_signing_message(IDENTITY, view, block_hash);
    let signatures: Vec<_> = keys[..5].iter().map(|k| k.sign_h2_v4(&message)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    H2QuorumCertificate {
        view,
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
    timeout_with(keys, sender, view, high_qc(keys, 39))
}

fn timeout_with(
    keys: &[BlsSecretKey],
    sender: u32,
    view: u64,
    high_qc: H2QuorumCertificate,
) -> Vec<u8> {
    encode_gov5_gossip_message(&H2Message::Timeout(H2Timeout {
        view,
        high_qc,
        sender,
        signature: keys[sender as usize].sign_h2_v4(&timeout_signing_message(IDENTITY, view)),
        high_tc: H2HighTc::Absent,
    }))
    .unwrap()
}

const fn caps(member: usize, stranger: usize, strangers: usize) -> QueueCaps {
    QueueCaps {
        member,
        stranger,
        strangers,
    }
}

/// The charged checks by (peer, reason), from one snapshot.
fn charged() -> HashMap<(String, String), u64> {
    let mut found = HashMap::new();
    for (key, _, _, value) in snapshotter().snapshot().into_vec() {
        if key.key().name() == "n42_message_checks_charged_total"
            && let metrics_util::debugging::DebugValue::Counter(n) = value
            && n > 0
        {
            let label = |name| {
                let mut labels = key.key().labels();
                labels
                    .find(|l| l.key() == name)
                    .map(|l| l.value().to_string())
                    .expect("both labels")
            };
            *found.entry((label("peer"), label("reason"))).or_default() += n;
        }
    }
    found
}

fn counter(totals: &HashMap<String, u64>, name: &str) -> u64 {
    totals.get(name).copied().unwrap_or(0)
}

/// A stranger relays an honest vote first and a member
/// relays the same bytes second (a duplicate for gossipsub): delivered. A
/// stranger then floods forgeries until it is cut and only AFTER that
/// relays an honest vote, which the member also relays: delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_honest_vote_relayed_first_by_a_stranger_is_still_delivered() {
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
        "a stranger flooding forgeries is cut"
    );
    publish(&mut member, vec![honest], Duration::from_millis(500)).await;
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![('v', 4, 12)]
    );
    let charged = charged();
    assert!(!charged.is_empty());
    assert!(charged.keys().all(|(peer, _)| peer == "unlisted"));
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
    let relay = member.local_peer_id().to_string();
    assert_eq!(
        charged(),
        HashMap::from([((relay, "bad_sender".to_string()), 200)]),
        "each failed check is counted under the member that delivered it"
    );
    target.task.abort();
}

/// The shared stranger pool is full (cap 8) from three sybils that keep
/// flooding; then a fresh stranger relays an honest vote first and a
/// member relays it second. The vote is delivered (the pool never evicts).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_stranger_pool_loses_no_honest_vote() {
    let _serial = SERIAL.lock().await;
    let _ = counter_totals();
    let (keys, set) = validators();
    let mut member = swarm(1);
    let mut outsider = swarm(0);
    let mut sybils: Vec<Swarm<N42Behaviour>> = (0..3).map(|_| swarm(0)).collect();
    let mut target = start_target(
        &[*member.local_peer_id()],
        set,
        Some((caps(1024, 64, 8), Duration::from_millis(20))),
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
        "checks pool: paused {}",
        counter(&totals, "n42_message_checks_member_paused_total")
    );
    target.task.abort();
}

/// Restart under flood (the target knows no committed view) and a six-view
/// timeout run under flood. Member caps are 64 and verification is slowed
/// by 20 ms (real content check unchanged); three members flood messages
/// with false signatures. Six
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
        "checks member flood: paused {}, verified {}, delivered {} of {}",
        counter(&totals, "n42_message_checks_member_paused_total"),
        counter(&totals, "n42_message_checks_total"),
        got.iter().filter(|m| want.contains(m)).count(),
        want.len()
    );
    assert_eq!(got, want);
    assert!(
        counter(&totals, "n42_message_checks_member_paused_total") > 0,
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

/// A paused member's own votes arrive through another member: the pause
/// refuses them before gossip notes their ids.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_members_own_votes_arrive_through_another() {
    let _serial = SERIAL.lock().await;
    let _ = counter_totals();
    let (keys, set) = validators();
    let mut noisy = swarm(1);
    let mut other = swarm(2);
    let mut target = start_target(
        &[*noisy.local_peer_id(), *other.local_peer_id()],
        set,
        Some((caps(16, 16, 16), Duration::from_millis(100))),
    )
    .await;
    join(&mut noisy, &target).await;
    join(&mut other, &target).await;
    let forger = BlsSecretKey::key_gen(&[95; 32]).unwrap();
    let junk = (0..256u64)
        .map(|i| vote(&forger, 3, 11 + i % 40, i as u8))
        .collect();
    publish(&mut noisy, junk, Duration::from_millis(100)).await;
    // While it is paused: its own votes, first from itself, then from the
    // other member (the same bytes, the same message ids).
    let own: Vec<_> = (0..8).map(|n| vote(&keys[1], 1, 20 + n, 0x21)).collect();
    publish(&mut noisy, own.clone(), Duration::from_millis(100)).await;
    publish(&mut other, own, Duration::from_secs(4)).await;
    let mut got = delivered(&mut target.rx, Duration::from_secs(3)).await;
    got.sort_unstable();
    assert_eq!(got, (0..8).map(|n| ('v', 1, 20 + n)).collect::<Vec<_>>());
    let totals = counter_totals();
    assert!(
        counter(&totals, "n42_message_checks_member_paused_total") > 0,
        "the noisy member was paused"
    );
    // Of its 256 false ones only what came before the pause was taken in:
    // that is what bounds the memory.
    let checked = counter(&totals, "n42_message_checks_total");
    assert!(checked < 128, "{checked} checked");
    assert!(noisy.is_connected(&target.peer), "paused, not cut");
    target.task.abort();
}

/// A true vote comes first from a stranger that has used its budget up, while
/// members keep the checks busy with true ones: it is served in the middle of
/// theirs, not after the last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_true_vote_behind_a_spent_peer_does_not_wait_for_the_others_to_fall_silent() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let (mut member, mut stranger) = (swarm(1), swarm(2));
    let mut target = start_target(
        &[*member.local_peer_id()],
        set,
        Some((caps(1024, 1024, 1024), Duration::from_millis(50))),
    )
    .await;
    join(&mut member, &target).await;
    join(&mut stranger, &target).await;
    let busy: Vec<_> = (0..5u32)
        .flat_map(|voter| (11..61).map(move |view| (voter, view)))
        .map(|(voter, view)| vote(&keys[voter as usize], voter, view, 0x21))
        .collect();
    let of_members = busy.len();
    publish(&mut member, busy, Duration::from_millis(200)).await;
    let forger = BlsSecretKey::key_gen(&[96; 32]).unwrap();
    let mut messages: Vec<_> = (0..60u64)
        .map(|i| vote(&forger, 3, 11 + i % 40, 0x50 + (i / 40) as u8))
        .collect();
    let own = vote(&keys[5], 5, 12, 0x21);
    messages.push(own.clone());
    publish(&mut stranger, messages, Duration::from_millis(200)).await;
    // The same bytes from a member: gossip has noted the first copy.
    publish(&mut member, vec![own], Duration::from_secs(1)).await;
    let got = delivered(&mut target.rx, Duration::from_secs(2)).await;
    assert_eq!(got.len(), of_members + 1, "nothing is lost");
    let at = got.iter().position(|m| *m == ('v', 5, 12)).unwrap();
    assert!(at < of_members * 3 / 4, "served as number {at}");
    target.task.abort();
}

/// Forged messages of a view far ahead take no place of the member they name:
/// its true Timeout is handed up after them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forged_far_timeouts_take_no_place_of_the_true_one() {
    let _serial = SERIAL.lock().await;
    let _ = counter_totals();
    let (keys, set) = validators();
    let mut member = swarm(1);
    let mut target = start_target(&[*member.local_peer_id()], set, None).await;
    join(&mut member, &target).await;
    let forgers: Vec<_> = (0..7u8)
        .map(|_| BlsSecretKey::key_gen(&[94; 32]).unwrap())
        .collect();
    let mut forged: Vec<_> = (0..40).map(|n| timeout(&forgers, 4, 9_000 + n)).collect();
    forged.push(timeout(&keys, 4, 500));
    publish(&mut member, forged, Duration::from_secs(2)).await;
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![('t', 4, 500)]
    );
    target.task.abort();
}

/// A Timeout's signature does not cover its high QC: the true signature with a
/// false certificate, sent first, takes nothing from the member's own message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_false_certificate_takes_no_place_of_a_far_timeout() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let mut relay = swarm(1);
    let mut member = swarm(2);
    let ids = [*relay.local_peer_id(), *member.local_peer_id()];
    let mut target = start_target(&ids, set, None).await;
    join(&mut relay, &target).await;
    join(&mut member, &target).await;
    let changed = (0..20u8)
        .map(|n| {
            let mut high = high_qc(&keys, 39);
            high.block_hash = B256::repeat_byte(n);
            timeout_with(&keys, 4, 500, high)
        })
        .collect();
    publish(&mut relay, changed, Duration::from_millis(300)).await;
    let own = vec![timeout(&keys, 4, 500)];
    publish(&mut member, own, Duration::from_secs(1)).await;
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![('t', 4, 500)]
    );
    target.task.abort();
}

/// Only the H2-v4 envelope has a changes hash and no vote's signature covers
/// it: a true vote with one set is refused and does not count as the vote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changes_hash_put_into_the_envelope_hides_no_vote() {
    let _serial = SERIAL.lock().await;
    let _ = charged();
    let (keys, set) = validators();
    let mut relay = swarm(1);
    let mut target = start_target(&[*relay.local_peer_id()], set, None).await;
    join(&mut relay, &target).await;
    let envelope = |changes_hash| {
        let block_hash = B256::repeat_byte(0x31);
        n42_network::h2_v4::encode_gossip(&H2V4Envelope {
            identity: IDENTITY,
            changes_hash,
            message: H2Message::Vote(H2Vote {
                view: 12,
                block_hash,
                voter: 3,
                signature: keys[3].sign_h2_v4(&vote_signing_message(IDENTITY, 12, block_hash)),
                high_tc: H2HighTc::Absent,
            }),
        })
        .unwrap()
    };
    let topic = n42_network::gossipsub::topics::h2_v4_topic();
    for (hash, want) in [(1, vec![]), (0, vec![('v', 3, 12)])] {
        let data = envelope(B256::with_last_byte(hash));
        relay
            .behaviour_mut()
            .gossipsub
            .publish(topic.clone(), data)
            .expect("the target listens on the H2-v4 topic");
        drive(&mut relay, Duration::from_millis(500)).await;
        assert_eq!(
            delivered(&mut target.rx, Duration::from_secs(1)).await,
            want
        );
    }
    let relay = relay.local_peer_id().to_string();
    assert_eq!(
        charged(),
        HashMap::from([((relay, "changes_hash".to_string()), 1)])
    );
    target.task.abort();
}

/// A check that panics gives its place back: after more panics than there are
/// workers the next vote is still checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_panic_in_a_check_costs_that_message_only() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let mut member = swarm(1);
    let mut target = start_target(&[*member.local_peer_id()], set, None).await;
    join(&mut member, &target).await;
    let mut votes: Vec<_> = (0..8).map(|n| vote(&keys[6], PANICS, 13, n)).collect();
    votes.push(vote(&keys[5], 5, 12, 0x51));
    publish(&mut member, votes, Duration::from_secs(1)).await;
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![('v', 5, 12)]
    );
    target.task.abort();
}

/// A member that connects again while it is paused is connected anew when the
/// pause ends: gossipsub had told it nothing of our topics.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_reconnects_during_its_pause_learns_our_topics() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let mut noisy = swarm(1);
    let mut target = start_target(
        &[*noisy.local_peer_id()],
        set,
        Some((caps(16, 16, 16), Duration::from_millis(1000))),
    )
    .await;
    join(&mut noisy, &target).await;
    let forger = BlsSecretKey::key_gen(&[93; 32]).unwrap();
    let junk = (0..40u64)
        .map(|i| vote(&forger, 3, 11 + i % 40, i as u8))
        .collect();
    publish(&mut noisy, junk, Duration::from_millis(300)).await;
    counter_totals();
    let _ = noisy.disconnect_peer_id(target.peer);
    drive(&mut noisy, Duration::from_millis(100)).await;
    // Dialled again whenever the connection is gone, as the service does.
    for _ in 0..40 {
        if !noisy.is_connected(&target.peer) {
            let _ = noisy.dial(target.addr.clone());
        }
        drive(&mut noisy, Duration::from_millis(500)).await;
    }
    // Without it the test would pass whenever the pause ended first.
    let anew = counter(&counter_totals(), "n42_message_checks_connected_anew_total");
    assert_eq!(anew, 1, "it connected during its pause");
    let topic = n42_network::gossipsub::topics::gov5_h2_topic(IDENTITY.genesis_hash);
    let data = vote(&keys[5], 5, 30, 0x55);
    let sent = noisy.behaviour_mut().gossipsub.publish(topic, data);
    assert!(sent.is_ok(), "{sent:?}");
    drive(&mut noisy, Duration::from_secs(1)).await;
    assert_eq!(
        delivered(&mut target.rx, Duration::from_secs(2)).await,
        vec![('v', 5, 30)]
    );
    target.task.abort();
}

/// In a line a - b - c, c hears of a's messages through b alone. b passes on
/// what holds, three copies of a Timeout, each with a higher certificate, and
/// nothing with a false one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_a_line_true_timeouts_reach_the_end_and_false_ones_do_not() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let (mut a, mut c) = (swarm(1), swarm(2));
    let ids = [*a.local_peer_id(), *c.local_peer_id()];
    let mut b = start_target(&ids, set, None).await;
    join(&mut a, &b).await;
    join(&mut c, &b).await;
    // c's subscription and mesh.
    drive(&mut c, Duration::from_secs(3)).await;

    let mut messages = Vec::new();
    for high in 20..=24 {
        let mut false_one = high_qc(&keys, high);
        false_one.block_hash = B256::repeat_byte(0xee);
        messages.push(timeout_with(&keys, 4, 40, false_one));
        messages.push(timeout_with(&keys, 4, 40, high_qc(&keys, high)));
    }
    let heard = tokio::spawn(async move {
        let mut heard = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(
                    gossipsub::Event::Message { message, .. },
                )) = c.select_next_some().await
                    && let Ok(H2Message::Timeout(t)) =
                        n42_network::h2_wire::decode_gov5_gossip_message(&message.data)
                {
                    heard.push((t.high_qc.view, t.high_qc.block_hash));
                }
            }
        })
        .await;
        heard
    });
    for data in messages {
        publish(&mut a, vec![data], Duration::from_millis(300)).await;
    }
    let heard = heard.await.unwrap();
    let want: Vec<_> = (20..=22u64)
        .map(|high| (high, B256::repeat_byte(high as u8)))
        .collect();
    assert_eq!(heard, want);
    assert_eq!(
        delivered(&mut b.rx, Duration::from_secs(2)).await,
        vec![('t', 4, 40); 5],
        "b itself uses all five"
    );
    b.task.abort();
}

/// In a line a - b - c, a true vote whose copy with a malformed HighTC came to
/// b first still reaches c: the altered copy, which others refuse whole, is
/// used by b and goes no further.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_altered_copy_keeps_no_true_vote_from_the_next() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let (mut a, mut c) = (swarm(1), swarm(2));
    let ids = [*a.local_peer_id(), *c.local_peer_id()];
    let mut b = start_target(&ids, set, None).await;
    join(&mut a, &b).await;
    join(&mut c, &b).await;
    drive(&mut c, Duration::from_secs(3)).await;
    let genuine = vote(&keys[4], 4, 40, 1);
    let mut altered = decode_gov5_gossip_message(&genuine).unwrap();
    if let H2Message::Vote(v) = &mut altered {
        v.high_tc = H2HighTc::Malformed(vec![9]);
    }
    let altered = encode_gov5_gossip_message(&altered).unwrap();
    let heard = tokio::spawn(async move {
        let mut heard = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(
                    gossipsub::Event::Message { message, .. },
                )) = c.select_next_some().await
                {
                    heard.push(message.data);
                }
            }
        })
        .await;
        heard
    });
    for data in [altered.clone(), altered, genuine.clone()] {
        publish(&mut a, vec![data], Duration::from_millis(500)).await;
    }
    assert_eq!(heard.await.unwrap(), vec![genuine]);
    assert_eq!(
        delivered(&mut b.rx, Duration::from_secs(1)).await,
        vec![('v', 4, 40)],
        "b itself uses it once"
    );
    b.task.abort();
}

/// The signers of the Timeouts that `peer` is asked to take within `time`,
/// each with whether its bytes are those of `timeout(keys, signer, 40)`.
async fn asked(
    peer: &mut Swarm<N42Behaviour>,
    keys: &[BlsSecretKey],
    time: Duration,
) -> BTreeMap<u32, bool> {
    let mut signers = BTreeMap::new();
    let _ = tokio::time::timeout(time, async {
        loop {
            if let SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusMsg(
                request_response::Event::Message {
                    message:
                        request_response::Message::Request {
                            request, channel, ..
                        },
                    ..
                },
            )) = peer.select_next_some().await
            {
                let envelope = decode_envelope(&request.0, IDENTITY).unwrap();
                let H2Message::Timeout(t) = &envelope.message else {
                    panic!("a Timeout only");
                };
                let same = encode_gov5_gossip_message(&envelope.message).unwrap()
                    == timeout(keys, t.sender, 40);
                assert!(signers.insert(t.sender, same).is_none(), "once each");
                let _ = peer
                    .behaviour_mut()
                    .consensus_msg
                    .send_response(channel, RESULT_TAKEN);
            }
        }
    })
    .await;
    signers
}

/// Timeouts are said again while their view lasts: c, which came too late for
/// the first copies, gets the second ones through b, though nothing else is
/// said meanwhile (gossipsub then publishes no bytes a second time). They come
/// without what nobody signed, take no room from b's own Timeout, and do not
/// go back to a. Of signer 1 a changed copy came first, with another true
/// certificate: its own repeat still gets through. Of signers 2 and 3 a lower
/// copy is repeated, by c itself and by a: b says the higher one it knows, to
/// the peer that sent the lower one too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_timeouts_go_through_the_line_in_a_silent_net() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let (mut a, mut c) = (swarm(1), swarm(2));
    let ids = [*a.local_peer_id(), *c.local_peer_id()];
    let b = start_target(&ids, set, None).await;
    join(&mut a, &b).await;
    let first = (0..6)
        .map(|signer| match signer {
            1 => timeout_with(&keys, 1, 40, high_qc(&keys, 38)),
            _ => timeout(&keys, signer, 40),
        })
        .collect();
    publish(&mut a, first, Duration::from_secs(1)).await;
    join(&mut c, &b).await;
    let envelope = |signer: u32| H2V4Envelope {
        identity: IDENTITY,
        changes_hash: B256::ZERO,
        message: decode_gov5_gossip_message(&timeout(&keys, signer, 40)).unwrap(),
    };
    let quiet = Duration::from_secs(31);
    let (early, _) = tokio::join!(asked(&mut c, &keys, quiet), drive(&mut a, quiet));
    assert!(early.is_empty(), "{early:?}");
    for signer in 0..6 {
        let mut again = envelope(signer);
        if let H2Message::Timeout(t) = &mut again.message
            && signer == 0
        {
            t.high_tc = H2HighTc::Malformed(vec![9]);
        }
        if signer == 2 || signer == 3 {
            let low = timeout_with(&keys, signer, 40, high_qc(&keys, 38));
            again.message = decode_gov5_gossip_message(&low).unwrap();
        }
        let request = ConsensusMsgRequest(encode_envelope(&again).unwrap());
        let from = if signer == 2 { &mut c } else { &mut a };
        from.behaviour_mut()
            .consensus_msg
            .send_request(&b.peer, request);
    }
    let time = Duration::from_secs(4);
    let own = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        b.handle.send_consensus_msg(envelope(6)).unwrap();
    };
    let (to_c, to_a, ()) =
        tokio::join!(asked(&mut c, &keys, time), asked(&mut a, &keys, time), own);
    assert_eq!(to_c, (0..=6).map(|signer| (signer, true)).collect());
    assert_eq!(to_a, BTreeMap::from([(2, true), (3, true), (6, true)]));
    b.task.abort();
}

/// The answer to a Timeout by request follows its check: 0 for a true one and
/// for one that is known, 1 for a false signature, and 2 where the check could
/// not be made; only a checked one goes up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_is_answered_by_what_its_check_found() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let mut a = swarm(1);
    let mut b = start_target(&[*a.local_peer_id()], set, None).await;
    join(&mut a, &b).await;
    let signed =
        |signer: u32, view: u64| decode_gov5_gossip_message(&timeout(&keys, signer, view)).unwrap();
    let mut forged = signed(2, 40);
    if let (H2Message::Timeout(t), H2Message::Timeout(other)) = (&mut forged, signed(3, 40)) {
        t.signature = other.signature;
    }
    for (message, answer) in [
        (signed(1, 40), 0),
        (forged, 1),
        (signed(5, 40), 0),
        (signed(4, NO_SET), 2),
    ] {
        let envelope = H2V4Envelope {
            identity: IDENTITY,
            changes_hash: B256::ZERO,
            message,
        };
        let request = ConsensusMsgRequest(encode_envelope(&envelope).unwrap());
        a.behaviour_mut()
            .consensus_msg
            .send_request(&b.peer, request);
        let got = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusMsg(
                    request_response::Event::Message {
                        message: request_response::Message::Response { response, .. },
                        ..
                    },
                )) = a.select_next_some().await
                {
                    break response;
                }
            }
        })
        .await
        .expect("answered");
        assert_eq!(got, answer, "{:?}", envelope.message);
    }
    let mut up = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(1), b.rx.recv()).await {
        if let NetworkEvent::ConsensusMsgTimeout { envelope, .. } = event
            && let H2Message::Timeout(t) = &envelope.message
        {
            up.push((t.sender, t.view));
        }
    }
    assert_eq!(up, [(1, 40), (5, 40)]);
    b.task.abort();
}

/// A vote that nobody heard goes out once somebody listens.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vote_nobody_heard_keeps_unsent_until_somebody_listens() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let mut a = swarm(1);
    let b = start_target(&[*a.local_peer_id()], set, None).await;
    let own = vote(&keys[6], 6, ENGINE_VIEW, 0x51);
    b.handle
        .broadcast_h2_v4(H2V4Envelope {
            identity: IDENTITY,
            changes_hash: B256::ZERO,
            message: decode_gov5_gossip_message(&own).unwrap(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    join(&mut a, &b).await;
    let heard = async {
        loop {
            if let SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(gossipsub::Event::Message {
                message,
                ..
            })) = a.select_next_some().await
                && message.data == own
            {
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(12), heard)
        .await
        .expect("offered again");
    b.task.abort();
}

/// One member signs true Timeouts of very many views ahead. The honest member
/// that relays them stays connected, few are handed up,
/// and a vote behind them is not held up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn true_timeouts_of_many_views_ahead_cost_their_signer_only() {
    let _serial = SERIAL.lock().await;
    let (keys, set) = validators();
    let mut relay = swarm(1);
    let mut target = start_target(&[*relay.local_peer_id()], set, None).await;
    join(&mut relay, &target).await;
    let ahead: Vec<_> = (0..900).map(|n| timeout(&keys, 4, 1_000 + n)).collect();
    let _ = counter_totals();
    // Fewer at a time than a member's queue holds: a full one pauses the relay.
    for some in ahead.chunks(100) {
        publish(&mut relay, some.to_vec(), Duration::from_millis(200)).await;
    }
    let behind = vec![vote(&keys[5], 5, 12, 0x51), timeout(&keys, 2, 1_010)];
    publish(&mut relay, behind, Duration::from_secs(3)).await;
    assert!(relay.is_connected(&target.peer));
    let got = delivered(&mut target.rx, Duration::from_secs(2)).await;
    assert!(got.contains(&('v', 5, 12)), "{got:?}");
    assert!(got.contains(&('t', 2, 1_010)), "{got:?}");
    let far = got
        .iter()
        .filter(|(kind, signer, _)| (*kind, *signer) == ('t', 4));
    let far: Vec<_> = far.map(|(_, _, view)| *view).collect();
    assert!((1..=12).contains(&far.len()), "{far:?}");
    assert!(far.contains(&1_899), "the highest is among them: {far:?}");
    target.task.abort();
}

/// A stranger against a running test fleet, by hand: `DEVNET_ADDR` (a member's
/// multiaddr), `DEVNET_CHAIN`, `DEVNET_GENESIS` (hash), `DEVNET_SECS`. Without
/// `DEVNET_KEY` it sends votes and Timeouts with false signatures, with it
/// (a file with the hex key of validator 6) that member's true Timeouts with
/// changed certificates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a running test fleet"]
async fn send_false_messages_to_a_running_fleet() {
    let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
    let genesis: B256 = env("DEVNET_GENESIS").parse().unwrap();
    let identity = H2V4ChainIdentity {
        chain_id: env("DEVNET_CHAIN").parse().unwrap(),
        genesis_hash: genesis,
    };
    let key = std::env::var("DEVNET_KEY").ok().map(|path| {
        let hex = std::fs::read_to_string(path).unwrap();
        let bytes: B256 = hex.trim().parse().unwrap();
        BlsSecretKey::from_bytes(&bytes.0).unwrap()
    });
    let mut peer = n42_network::transport::build_interop_participant_swarm(
        libp2p::identity::Keypair::generate_ed25519(),
        transport(),
        1,
        genesis,
    )
    .unwrap();
    let topic = n42_network::gossipsub::topics::gov5_h2_topic(genesis);
    peer.behaviour_mut().gossipsub.subscribe(&topic).unwrap();
    peer.dial(env("DEVNET_ADDR").parse::<Multiaddr>().unwrap())
        .unwrap();
    let end =
        tokio::time::Instant::now() + Duration::from_secs(env("DEVNET_SECS").parse().unwrap());
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |value| value.parse().unwrap())
    };
    let pause = Duration::from_millis(number("DEVNET_PAUSE_MS", 5));
    let burst = number("DEVNET_BURST", 20);
    let any_key = BlsSecretKey::key_gen(&[9; 32]).unwrap();
    let false_signature = any_key.sign_h2_v4(b"nothing");
    let false_qc = high_qc(&std::array::from_fn::<_, 5, _>(|_| any_key.clone()), 1);
    let (mut view, mut sent, mut refused, mut heard) = (0u64, 0u64, 0u64, 0u64);
    let mut known_qc = None;
    let mut own: Option<(u64, H2Timeout)> = None;
    while tokio::time::Instant::now() < end {
        let _ = tokio::time::timeout(pause, async {
            loop {
                if let SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(
                    gossipsub::Event::Message { message, .. },
                )) = peer.select_next_some().await
                    && let Ok(message) = decode_gov5_gossip_message(&message.data)
                {
                    heard += 1;
                    view = view.max(n42_network::gossipsub::profile1::h2_message_view(&message));
                    if let H2Message::Proposal(proposal) = message {
                        known_qc = Some(proposal.justify_qc);
                    }
                }
            }
        })
        .await;
        if view == 0 {
            continue;
        }
        for _ in 0..burst {
            sent += 1;
            let message = match &key {
                None if sent.is_multiple_of(2) => H2Message::Vote(H2Vote {
                    view: view + (sent / 2) % 2,
                    block_hash: B256::from(alloy_primitives::U256::from(sent)),
                    voter: (sent % 7) as u32,
                    signature: false_signature.clone(),
                    high_tc: H2HighTc::Absent,
                }),
                None => H2Message::Timeout(H2Timeout {
                    view: view + (sent / 2) % 2,
                    high_qc: false_qc.clone(),
                    sender: (sent % 7) as u32,
                    signature: false_signature.clone(),
                    high_tc: H2HighTc::Malformed(sent.to_le_bytes().to_vec()),
                }),
                Some(key) => {
                    let Some(qc) = known_qc.clone() else { continue };
                    if own.as_ref().is_none_or(|(of, _)| *of != view) {
                        let signature = key.sign_h2_v4(&timeout_signing_message(identity, view));
                        let timeout = H2Timeout {
                            view,
                            high_qc: qc,
                            sender: 6,
                            signature,
                            high_tc: H2HighTc::Absent,
                        };
                        own = Some((view, timeout));
                    }
                    let mut timeout = own.as_ref().unwrap().1.clone();
                    timeout.high_tc = H2HighTc::Malformed(sent.to_le_bytes().to_vec());
                    H2Message::Timeout(timeout)
                }
            };
            let data = encode_gov5_gossip_message(&message).unwrap();
            if peer
                .behaviour_mut()
                .gossipsub
                .publish(topic.clone(), data)
                .is_err()
            {
                refused += 1;
            }
        }
    }
    println!("heard {heard}, last view {view}, published {sent}, not taken by gossipsub {refused}");
    assert!(heard > 0 && refused < sent);
}
