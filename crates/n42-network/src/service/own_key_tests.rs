//! A message signed by this node's own key reaches it although the peer that brought it
//! first had used up its places. Over real gossip, between real swarms.

use super::*;
use crate::gossipsub::profile1::IDONTWANT_MESSAGE_THRESHOLD;
use crate::h2_wire::{
    H2HighTc, H2NewView, H2Proposal, H2QuorumCertificate, H2Timeout, H2TimeoutCertificate, H2Vote,
};
use crate::message_checks::{Checked, EngineMarks, MessageVerifier, QueueCaps};
use futures::StreamExt;
use libp2p::swarm::SwarmEvent;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

const IDENTITY: H2V4ChainIdentity = H2V4ChainIdentity {
    chain_id: 1143,
    genesis_hash: B256::repeat_byte(0x5A),
};
/// The view of the one message whose signature holds.
const TRUE_VIEW: u64 = 40;
/// False messages: more than a peer has places.
const FALSE: usize = 600;

type Swarm = libp2p::Swarm<crate::transport::N42Behaviour>;

fn swarm() -> Swarm {
    let mut config = crate::transport::TransportConfig::for_network_size(4);
    config.profile1_max_block_bytes = Some(64 << 20);
    let mut swarm = crate::transport::build_interop_participant_swarm(
        libp2p::identity::Keypair::generate_ed25519(),
        config,
        0,
        IDENTITY.genesis_hash,
    )
    .unwrap();
    swarm
        .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
        .unwrap();
    swarm
}

fn peer() -> Swarm {
    let mut swarm = swarm();
    let topic = h2_v4_topic();
    swarm.behaviour_mut().gossipsub.subscribe(&topic).unwrap();
    swarm
}

async fn address(swarm: &mut Swarm) -> libp2p::Multiaddr {
    loop {
        if let SwarmEvent::NewListenAddr { address, .. } = swarm.select_next_some().await {
            return address;
        }
    }
}

fn signature(tag: u64) -> n42_primitives::BlsSignature {
    let key = n42_primitives::BlsSecretKey::key_gen(&[7; 32]).unwrap();
    key.sign(&tag.to_le_bytes())
}

fn gossip(message: H2Message) -> Vec<u8> {
    crate::h2_v4::encode_gossip(&H2V4Envelope {
        identity: IDENTITY,
        changes_hash: B256::ZERO,
        message,
    })
    .unwrap()
}

/// A vote that names validator 0, the member under test.
fn own_vote_bytes(view: u64) -> Vec<u8> {
    gossip(H2Message::Vote(H2Vote {
        view,
        block_hash: B256::repeat_byte(1),
        voter: 0,
        signature: signature(view),
        high_tc: Default::default(),
    }))
}

/// Holds every check until the gate opens; then only the vote of [`TRUE_VIEW`] is true.
#[derive(Default)]
struct Gate {
    open: AtomicBool,
    true_checked: AtomicUsize,
    false_checked: AtomicUsize,
}

impl MessageVerifier for Gate {
    fn sender(&self, envelope: &H2V4Envelope) -> Checked {
        let is_true = crate::gossipsub::profile1::h2_message_view(&envelope.message) == TRUE_VIEW;
        match is_true {
            true => self.true_checked.fetch_add(1, SeqCst),
            false => self.false_checked.fetch_add(1, SeqCst),
        };
        while !self.open.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        match is_true {
            true => Checked::Good,
            false => Checked::BadSender,
        }
    }
    fn certificates(&self, _: &H2V4Envelope) -> Checked {
        Checked::Good
    }
}

/// The three other swarms.
struct Others {
    flooder: Swarm,
    /// Passes on what it hears.
    honest: Swarm,
    /// Connected to `honest` only; the true message starts here.
    origin: Swarm,
    honest_heard: usize,
}

impl Others {
    async fn turn(&mut self, time: Duration) {
        let end = tokio::time::Instant::now() + time;
        loop {
            tokio::select! {
                _ = self.flooder.select_next_some() => {}
                _ = self.origin.select_next_some() => {}
                event = self.honest.select_next_some() => {
                    if let SwarmEvent::Behaviour(crate::transport::N42BehaviourEvent::Gossipsub(
                        gossipsub::Event::Message { message_id, propagation_source, .. },
                    )) = event
                    {
                        self.honest_heard += 1;
                        self.honest.behaviour_mut().gossipsub.report_message_validation_result(
                            &message_id,
                            &propagation_source,
                            gossipsub::MessageAcceptance::Accept,
                        );
                    }
                }
                () = tokio::time::sleep_until(end) => return,
            }
        }
    }
}

/// One peer fills its places with false messages that name this node's key and then
/// brings a true one, first of all. An honest peer passes the same bytes on after that:
/// the node, whose engine abstains, is shown the view.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_true_own_message_comes_in_behind_a_peer_beyond_its_places() {
    let (mut service, _handle, mut consensus_rx, _data_rx) =
        NetworkService::new_profile1_participant(
            swarm(),
            HashMap::new(),
            false,
            IDENTITY.chain_id,
            IDENTITY.genesis_hash,
            64 << 20,
        )
        .unwrap();
    let node = address(&mut service.swarm).await;
    let mut others = Others {
        flooder: peer(),
        honest: peer(),
        origin: peer(),
        honest_heard: 0,
    };
    let honest = address(&mut others.honest).await;
    others.flooder.dial(node.clone()).unwrap();
    others.honest.dial(node).unwrap();
    others.origin.dial(honest).unwrap();

    let gate = Arc::new(Gate::default());
    let marks = Arc::new(EngineMarks::default());
    marks.set_abstaining(Some(0));
    let members = [&others.flooder, &others.honest].map(|swarm| *swarm.local_peer_id());
    service
        .check_messages(gate.clone(), marks, members, QueueCaps::default())
        .unwrap();
    let running = tokio::spawn(service.run());
    others.turn(Duration::from_secs(4)).await;

    let publish = |swarm: &mut Swarm, bytes: Vec<u8>| {
        let gossip = &mut swarm.behaviour_mut().gossipsub;
        gossip.publish(h2_v4_topic(), bytes).unwrap()
    };
    for view in 0..FALSE as u64 {
        publish(&mut others.flooder, own_vote_bytes(1_000 + view));
    }
    let first = publish(&mut others.flooder, own_vote_bytes(TRUE_VIEW));
    others.turn(Duration::from_secs(2)).await;
    assert_eq!(
        others.honest_heard, 0,
        "the flooder is no peer of the honest one"
    );
    let second = publish(&mut others.origin, own_vote_bytes(TRUE_VIEW));
    assert_eq!(first, second, "the same bytes");
    others.turn(Duration::from_secs(2)).await;
    assert_eq!(others.honest_heard, 1);

    gate.open.store(true, SeqCst);
    let shown = async {
        while let Some(event) = consensus_rx.recv().await {
            if let NetworkEvent::OwnSignedView { view, .. } = event {
                return Some(view);
            }
        }
        None
    };
    let shown = tokio::select! {
        shown = tokio::time::timeout(Duration::from_secs(20), shown) => shown,
        () = async { loop { others.turn(Duration::from_secs(1)).await } } => unreachable!(),
    };
    running.abort();
    assert_eq!(shown, Ok(Some(TRUE_VIEW)));
    assert_eq!(gate.true_checked.load(SeqCst), 1);
    // The flooder was refused before gossip noted what it sent, the true one included.
    let checked = gate.false_checked.load(SeqCst);
    assert!(checked < FALSE, "all {checked} came in");
}

/// Gossip tells the other peers not to send a message longer than
/// [`IDONTWANT_MESSAGE_THRESHOLD`] before it looks at who brought it. Nothing that a
/// validator signs is that long, in a set of 500 as well.
#[test]
fn no_signed_message_is_so_long_that_other_peers_are_told_to_keep_it() {
    let bytes = |tag: u64, len: usize| -> Vec<u8> {
        let blocks = (0u64..).flat_map(|n| {
            alloy_primitives::keccak256([tag.to_le_bytes(), n.to_le_bytes()].concat()).0
        });
        blocks.take(len).collect()
    };
    let hash = |tag| B256::from_slice(&bytes(tag, 32));
    // Two bytes of length, then a bit for each of 500.
    let signers = |tag| [vec![0xF4, 1], bytes(tag, 62), vec![0x0F]].concat();
    let view = u64::MAX - 0x1234_5678_9ABC;
    let qc = |tag| H2QuorumCertificate {
        view: view - tag,
        block_hash: hash(tag),
        aggregate_signature: bytes(tag + 10, 96),
        signers_bitmap: signers(tag + 20),
    };
    let tc = || H2TimeoutCertificate {
        view: view - 1,
        aggregate_signature: bytes(30, 96),
        signers_bitmap: signers(31),
        high_qc: qc(2),
    };
    let signature = signature(1);
    let messages = [
        H2Message::Proposal(H2Proposal {
            view,
            block_hash: hash(40),
            justify_qc: qc(1),
            proposer: 499,
            signature: signature.clone(),
            prepare_qc: Some(qc(3)),
            tx_root_hash: hash(41),
        }),
        H2Message::Vote(H2Vote {
            view,
            block_hash: hash(42),
            voter: 499,
            signature: signature.clone(),
            high_tc: H2HighTc::Certificate(tc()),
        }),
        H2Message::Timeout(H2Timeout {
            view,
            high_qc: qc(4),
            sender: 499,
            signature: signature.clone(),
            high_tc: H2HighTc::Certificate(tc()),
        }),
        H2Message::NewView(H2NewView {
            view,
            timeout_certificate: tc(),
            leader: 499,
            signature,
        }),
    ];
    for message in messages {
        let kind = message.kind().as_str();
        // The rest of a gossip frame: the topic and the field headers.
        let frame = h2_v4_topic().hash().as_str().len() + 16;
        let long = gossip(message.clone()).len() + frame;
        let gov5 = encode_gov5_gossip_message(&message).unwrap().len() + 128;
        assert!(
            long.max(gov5) <= IDONTWANT_MESSAGE_THRESHOLD,
            "{kind}: {long}, {gov5}"
        );
    }
}

/// Checks that break off a number of times, at the sender's signature or the certificates.
#[derive(Default)]
struct Breaks {
    sender: AtomicUsize,
    certificates: AtomicUsize,
}

fn breaks_off(left: &AtomicUsize) {
    let breaks = left.fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1));
    assert!(breaks.is_err(), "the check breaks off");
}

impl MessageVerifier for Breaks {
    fn sender(&self, _: &H2V4Envelope) -> Checked {
        breaks_off(&self.sender);
        Checked::Good
    }
    fn certificates(&self, _: &H2V4Envelope) -> Checked {
        breaks_off(&self.certificates);
        Checked::Good
    }
}

/// A service of validator 0, whose engine abstains, with a consensus channel of `room`.
fn waiting_service(
    verifier: Arc<dyn MessageVerifier>,
    room: usize,
) -> (NetworkService, mpsc::Receiver<NetworkEvent>) {
    let mut service = NetworkService::new_profile1_participant(
        swarm(),
        HashMap::new(),
        false,
        IDENTITY.chain_id,
        IDENTITY.genesis_hash,
        64 << 20,
    )
    .unwrap()
    .0;
    let (tx, rx) = mpsc::channel(room);
    service.consensus_event_tx = tx;
    let marks = Arc::new(EngineMarks::default());
    marks.set_abstaining(Some(0));
    service
        .check_messages(verifier, marks, [], QueueCaps::default())
        .unwrap();
    (service, rx)
}

fn vote_of(voter: u32) -> H2Message {
    H2Message::Vote(H2Vote {
        view: TRUE_VIEW,
        block_hash: B256::repeat_byte(1),
        voter,
        signature: signature(TRUE_VIEW),
        high_tc: Default::default(),
    })
}

async fn check_one(service: &mut NetworkService, message: H2Message) {
    assert!(
        service
            .queue_direct_check(PeerId::random(), message)
            .is_none()
    );
    let (work, found) = checks::finished(&mut service.message_checks).await;
    service.finish_check(work, found);
}

/// Whether the own view was shown, and `(all_checked, own_checked)` of the ticket.
fn heard(rx: &mut mpsc::Receiver<NetworkEvent>) -> (bool, Option<(bool, bool)>) {
    let (mut shown, mut done) = (false, None);
    while let Ok(event) = rx.try_recv() {
        match event {
            NetworkEvent::OwnSignedView { view, new_view } => {
                assert_eq!(view.max(new_view), TRUE_VIEW);
                assert_eq!(done, None, "the view comes before the answer");
                shown = true;
            }
            NetworkEvent::ArrivalsHandedUp {
                all_checked,
                own_checked,
                ..
            } => done = Some((all_checked, own_checked)),
            _ => {}
        }
    }
    (shown, done)
}

/// A check that breaks off proves nothing false. The own signature counts whatever becomes
/// of the certificates; it is tried twice, and when both break off the engine is told.
#[tokio::test]
async fn a_check_that_breaks_off_hides_no_own_signature() {
    for (voter, sender, certificates, expected) in [
        (0, 0, 0, (true, Some((true, true)))),
        (0, 0, 1, (true, Some((false, true)))),
        (0, 1, 0, (true, Some((true, true)))),
        (0, 2, 0, (false, Some((false, false)))),
        (1, 1, 0, (false, Some((false, true)))),
    ] {
        let verifier = Breaks {
            sender: sender.into(),
            certificates: certificates.into(),
        };
        let (mut service, mut rx) = waiting_service(Arc::new(verifier), 64);
        check_one(&mut service, vote_of(voter)).await;
        service.arrivals.mark(1);
        service.answer_tickets();
        assert_eq!(heard(&mut rx), expected, "{voter} {sender} {certificates}");
    }
}

/// A member that signs is shown its own key only above what it may have signed itself.
#[tokio::test]
async fn a_member_that_signs_is_shown_its_key_above_its_base() {
    for (base, shown) in [(TRUE_VIEW, false), (TRUE_VIEW - 1, true)] {
        let (mut service, mut rx) = waiting_service(Arc::new(Breaks::default()), 64);
        let marks = service.message_checks.as_ref().unwrap().marks();
        marks.set_abstaining(None);
        marks.set_own(Some(0), base, base);
        check_one(&mut service, vote_of(0)).await;
        check_one(&mut service, vote_of(1)).await;
        assert_eq!(heard(&mut rx).0, shown, "{base}");
    }
}

/// Another block than the engine signed for is shown, once, whatever its view is; the own
/// one is not, nor a false one.
#[tokio::test]
async fn another_block_for_a_view_signed_in_is_shown() {
    let blocks = Arc::new(n42_consensus::OwnBlocks::default());
    for (own, sender, shown) in [(1, 0, 0), (2, 0, 1), (2, 2, 0)] {
        let verifier = Breaks {
            sender: sender.into(),
            certificates: 0.into(),
        };
        let (mut service, mut rx) = waiting_service(Arc::new(verifier), 64);
        let marks = service.message_checks.as_ref().unwrap().marks();
        marks.set_abstaining(None);
        marks.set_own(Some(0), TRUE_VIEW + 100, TRUE_VIEW + 100);
        let blocks = match own {
            1 => blocks.clone(),
            _ => Arc::new(n42_consensus::OwnBlocks::default()),
        };
        blocks.note(
            TRUE_VIEW,
            n42_consensus::OwnKind::Vote,
            B256::repeat_byte(own),
        );
        marks.set_own_blocks(blocks);
        if own == 2 {
            // Its view is long left: of no other use, and checked all the same.
            marks.set(TRUE_VIEW + 10_000, TRUE_VIEW + 9_999);
        }
        let first = check_one(&mut service, vote_of(0));
        let first = tokio::time::timeout(Duration::from_secs(5), first).await;
        assert!(first.is_ok(), "{own}, {sender}: not checked");
        if sender == 0 {
            // A copy may be known already, and is not checked then.
            let again = check_one(&mut service, vote_of(0));
            let _ = tokio::time::timeout(Duration::from_millis(200), again).await;
        }
        let found = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|event| matches!(event, NetworkEvent::OwnOtherBlock(_)))
            .count();
        assert_eq!(found, shown, "{own}, {sender}");
    }
}

/// The view of a NewView is held against a base of its own, and hides no lower one of
/// another kind.
#[tokio::test]
async fn a_new_view_has_a_base_of_its_own() {
    let new_view = |view: u64| {
        H2Message::NewView(H2NewView {
            view,
            timeout_certificate: H2TimeoutCertificate {
                view: view - 1,
                aggregate_signature: vec![1; 96],
                signers_bitmap: vec![4, 0, 7],
                high_qc: H2QuorumCertificate {
                    view: 1,
                    block_hash: B256::repeat_byte(1),
                    aggregate_signature: vec![1; 96],
                    signers_bitmap: vec![4, 0, 7],
                },
            },
            leader: 0,
            signature: signature(view),
        })
    };
    let vote = |view: u64| {
        H2Message::Vote(H2Vote {
            view,
            block_hash: B256::repeat_byte(1),
            voter: 0,
            signature: signature(view),
            high_tc: Default::default(),
        })
    };
    for (base, shown) in [(TRUE_VIEW, false), (TRUE_VIEW - 1, true)] {
        let (mut service, mut rx) = waiting_service(Arc::new(Breaks::default()), 64);
        let marks = service.message_checks.as_ref().unwrap().marks();
        marks.set_abstaining(None);
        marks.set_own(Some(0), TRUE_VIEW - 9, base);
        check_one(&mut service, new_view(TRUE_VIEW)).await;
        assert_eq!(heard(&mut rx).0, shown, "{base}");
        check_one(&mut service, vote(TRUE_VIEW - 5)).await;
        let vote = std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, NetworkEvent::OwnSignedView { view, .. } if view == TRUE_VIEW - 5));
        assert!(vote);
    }
}

/// With no room anywhere the own view waits, and so does the answer to every question asked
/// since. It is shown as soon as there is room.
#[tokio::test]
async fn an_own_view_without_room_holds_the_answer_back() {
    let (mut service, mut rx) = waiting_service(Arc::new(Breaks::default()), 1);
    let filler = || NetworkEvent::OwnSignedView {
        view: TRUE_VIEW,
        new_view: 0,
    };
    while service.try_emit(filler(), true) == Backlogged::Kept {}
    check_one(&mut service, vote_of(0)).await;
    for ticket in [1, 2] {
        service.arrivals.mark(ticket);
        service.keep_checks_going();
        service.answer_tickets();
    }
    assert_eq!(heard(&mut rx), (true, None), "the fillers alone");
    service.pending_reliable_events.clear();
    service.keep_checks_going();
    service.answer_tickets();
    assert!(matches!(
        rx.try_recv(),
        Ok(NetworkEvent::OwnSignedView { .. })
    ));
    let answers = service.pending_reliable_events.iter().filter(|event| {
        matches!(
            event,
            NetworkEvent::ArrivalsHandedUp {
                own_checked: true,
                ..
            }
        )
    });
    assert_eq!(answers.count(), 2);
}

/// What names the own key goes before the rest that waits, of any peer; refused unread, it
/// is counted for the log.
#[tokio::test]
async fn messages_that_name_the_own_key_come_first_and_are_counted_when_refused() {
    let gate = Arc::new(Gate::default());
    let (mut service, _rx) = waiting_service(gate.clone(), 4096);
    let (busy, other) = (PeerId::random(), PeerId::random());
    let cap = QueueCaps::default().member;
    for _ in 0..cap + checks::WORKERS {
        service.queue_direct_check(busy, vote_of(1));
    }
    // More than the next turns of the workers take.
    for _ in 0..2 * checks::WORKERS {
        assert!(service.queue_direct_check(other, vote_of(1)).is_none());
    }
    assert!(service.queue_direct_check(other, vote_of(0)).is_none());
    let checks = service.message_checks.as_ref().unwrap();
    assert_eq!(checks.waiting_own(), 1);
    for _ in 0..3 {
        service.queue_direct_check(busy, vote_of(0));
    }
    let refused = |service: &NetworkService| {
        let checks = service.message_checks.as_ref().unwrap();
        checks.own_refused_count(&busy)
    };
    // The pause was logged at once, these wait for their minute.
    assert_eq!(refused(&service), Some(3));
    gate.open.store(true, SeqCst);
    for _ in 0..checks::WORKERS {
        let (work, found) = checks::finished(&mut service.message_checks).await;
        service.finish_check(work, found);
    }
    service.keep_checks_going();
    // Those that ran before the gate opened are done; the own one was started next.
    let started_first = service.message_checks.as_ref().unwrap().waiting_own();
    assert_eq!(started_first, 0);
}

/// A message with a void certificate is not checked, handed up, passed on or charged,
/// whichever way it comes; one without is queued.
#[tokio::test]
async fn a_message_with_a_void_certificate_is_dropped_without_a_charge() {
    let range = n42_consensus::void_views::TEST_RANGE;
    n42_consensus::void_views::set(range).unwrap();
    let verifier = Arc::new(Breaks::default());
    let peer = PeerId::random();
    for (cert, void) in [
        (range.after, false),
        (range.after + 1, true),
        (range.through, true),
    ] {
        for (road, message) in crate::message_checks::tests::roads(range.through + 8, cert) {
            let (mut service, mut events) = waiting_service(verifier.clone(), 16);
            let waiting = |service: &NetworkService| {
                let checks = service.message_checks.as_ref().unwrap();
                checks.running + checks.waiting()
            };
            assert!(service.queue_direct_check(peer, message.clone()).is_none());
            assert_eq!(waiting(&service) == 0, void, "{road} of {cert}, direct");

            let (mut service, _events) = waiting_service(verifier.clone(), 16);
            let id = gossipsub::MessageId::new(b"id");
            let event = NetworkEvent::Gov5H2Message {
                source: peer,
                message: Box::new(message),
            };
            assert!(
                service
                    .queue_gossip_check(peer, &id, false, event)
                    .is_none()
            );
            assert_eq!(waiting(&service) == 0, void, "{road} of {cert}, gossip");
            if void {
                assert!(
                    events.try_recv().is_err(),
                    "{road} of {cert}: nothing is handed up"
                );
            }
        }
    }
}
