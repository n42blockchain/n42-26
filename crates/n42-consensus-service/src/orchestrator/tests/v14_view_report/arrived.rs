//! Before an abstaining member signs again it has handled every message that
//! had arrived, wherever it waited. The members here run the event loop, most
//! of them behind the real network service with its checks.

use super::*;
use crate::h2_finality::{verify_h2_v4_certificates, verify_h2_v4_sender};
use libp2p::futures::StreamExt;
use libp2p::swarm::SwarmEvent;
use libp2p::{Swarm, gossipsub};
use n42_consensus::{BlockDurability, N42ConsensusError};
use n42_network::consensus_msg::ConsensusMsgRequest;
use n42_network::h2_v4::{H2V4Envelope, encode_envelope};
use n42_network::h2_wire::{H2Message, H2QuorumCertificate, encode_gov5_gossip_message};
use n42_network::message_checks::{Checked, EngineMarks, MessageVerifier, QueueCaps};
use n42_network::transport::{N42Behaviour, N42BehaviourEvent, TransportConfig};
use n42_network::{NetworkService, consensus_to_h2_v4};
use n42_primitives::consensus::{CommitVote, Decide, Proposal};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The floor collected from the reports.
const COLLECTED: u64 = 5;
/// The view of the commit above it, whose block is here.
const COMMIT: u64 = 20;
const MS: fn(u64) -> Duration = Duration::from_millis;
/// For what must come: a busy machine takes long.
const LONG: Duration = Duration::from_secs(60);

type ConsensusResult<T> = Result<T, N42ConsensusError>;

/// Keeps what the engine writes; blocks are durable once `durable` is set.
#[derive(Debug, Default)]
struct Log {
    floors: Mutex<Vec<u64>>,
    signed: Mutex<Vec<u64>>,
    durable: AtomicBool,
    /// So many floors are not written.
    fail_floors: Mutex<u32>,
    /// The next look at a block lasts until the other end is dropped.
    busy: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl Log {
    /// Keeps the member busy from its next look at a block until the returned
    /// end is dropped.
    fn hold(&self) -> std::sync::mpsc::Sender<()> {
        let (open, busy) = std::sync::mpsc::channel();
        *self.busy.lock().unwrap() = Some(busy);
        open
    }
    fn is_held(&self) -> bool {
        self.busy.lock().unwrap().is_none()
    }
    fn sign(&self, view: u64) -> ConsensusResult<()> {
        self.signed.lock().unwrap().push(view);
        Ok(())
    }
}

impl VoteLogWriter for Log {
    fn record_vote(&self, view: u64) -> ConsensusResult<()> {
        self.sign(view)
    }
    fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
        self.sign(view)
    }
    fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
        self.sign(view)
    }
    fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
        let mut fail = self.fail_floors.lock().unwrap();
        if *fail > 0 {
            *fail -= 1;
            return Err(N42ConsensusError::VoteLogFsync("full".to_string()));
        }
        self.floors.lock().unwrap().push(view);
        Ok(())
    }
    fn ensure_block_durable(&self, _view: u64, missing: B256) -> ConsensusResult<BlockDurability> {
        let busy = self.busy.lock().unwrap().take();
        if let Some(busy) = busy {
            // The service's task may be next on this thread: another takes over.
            let _ = tokio::task::block_in_place(|| busy.recv());
        }
        Ok(match self.block_is_durable(missing) {
            true => BlockDurability::Durable,
            false => BlockDurability::Unavailable { missing },
        })
    }
    fn block_is_durable(&self, _block_hash: B256) -> bool {
        self.durable.load(Ordering::Relaxed)
    }
}

/// Member 0, abstaining with the floor collected.
fn collected_member() -> (Node, Arc<Log>) {
    let log = Arc::new(Log::default());
    log.durable.store(true, Ordering::Relaxed);
    let (output_tx, output_rx) = mpsc::channel(4096);
    let mut engine = ConsensusEngine::with_epoch_manager_and_vote_log(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        output_tx,
        log.clone(),
    );
    engine.allow_floor_from_reports();
    engine.abstain_without_vote_floor();
    let mut node = node(engine, output_rx);
    node.orch = node.orch.with_view_cert();
    node.orch.engine.allow_floor_from_reports();
    let floor = node.orch.engine.adopt_view_report_floor(COLLECTED).unwrap();
    assert_eq!(floor, Some(COLLECTED));
    (node, log)
}

/// The first floor written within `time`.
async fn floor_within(log: &Log, time: Duration) -> Option<u64> {
    let end = tokio::time::Instant::now() + time;
    loop {
        if let Some(floor) = log.floors.lock().unwrap().first() {
            return Some(*floor);
        }
        if tokio::time::Instant::now() >= end {
            return None;
        }
        tokio::time::sleep(MS(10)).await;
    }
}

fn block_of(view: u64) -> B256 {
    vote_qc(view).block_hash
}

fn decide_of(view: u64) -> ConsensusMessage {
    ConsensusMessage::Decide(Decide {
        view,
        block_hash: block_of(view),
        commit_qc: commit_qc_for(view, block_of(view)),
        validator_changes_hash: B256::ZERO,
    })
}

fn timeout_of(sender: u8, view: u64, high_qc: QuorumCertificate) -> ConsensusMessage {
    let message = h2_v4_timeout_signing_message(identity(), view);
    ConsensusMessage::Timeout(TimeoutMessage {
        view,
        high_qc,
        sender: u32::from(sender),
        signature: test_key(sender).sign_h2_v4(&message),
    })
}

fn wire(message: &ConsensusMessage) -> H2Message {
    consensus_to_h2_v4(identity(), message).unwrap().message
}

/// The real checks under a leader schedule; those of some messages take the time
/// that is given. What a check starts with is noted.
struct Held<F>(LeaderSchedule, F, Arc<Mutex<Vec<H2Message>>>);

impl<F: Fn(&H2Message) -> u64 + Send + Sync + 'static> MessageVerifier for Held<F> {
    fn sender(&self, envelope: &H2V4Envelope) -> Checked {
        let message = &envelope.message;
        self.2.lock().unwrap().push(message.clone());
        std::thread::sleep(MS((self.1)(message)));
        match verify_h2_v4_sender(envelope, &validator_set(), self.0) {
            Ok(()) => Checked::Good,
            Err(_) => Checked::BadSender,
        }
    }
    fn certificates(&self, envelope: &H2V4Envelope) -> Checked {
        match verify_h2_v4_certificates(envelope, &validator_set(), self.0, 0) {
            Ok(()) => Checked::Good,
            Err(_) => Checked::BadCertificate,
        }
    }
}

type Peer = Swarm<N42Behaviour>;

fn swarm(index: u32) -> Peer {
    let mut config = TransportConfig::for_network_size(4);
    config.profile1_max_block_bytes = Some(64 << 20);
    n42_network::transport::build_interop_participant_swarm(
        Keypair::generate_ed25519(),
        config,
        index,
        identity().genesis_hash,
    )
    .unwrap()
}

/// What one service counts: its gossip messages, and the events for which its
/// backlog had no room.
#[derive(Debug, Default)]
struct Counts {
    received: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
}

impl metrics::Recorder for Counts {
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        match key.name() {
            "n42_gossipsub_messages_received" => metrics::Counter::from_arc(self.received.clone()),
            "n42_network_event_drops_total" | "n42_network_lane_blocks_dropped_total" => {
                metrics::Counter::from_arc(self.dropped.clone())
            }
            _ => metrics::Counter::noop(),
        }
    }
    fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        metrics::Gauge::noop()
    }
    fn register_histogram(
        &self,
        _: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}

/// A member behind the network service, both running.
struct Running {
    peer: PeerId,
    addr: libp2p::Multiaddr,
    log: Arc<Log>,
    counts: Arc<Counts>,
    /// The messages whose checks have started.
    checked: Arc<Mutex<Vec<H2Message>>>,
    marks: Arc<EngineMarks>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Running {
    /// Drives the sender until the service has `count` gossip messages. Those of
    /// one peer come in the order in which it sent them.
    async fn received(&self, sender: &mut Peer, count: u64) {
        let received = || self.counts.received.load(Ordering::Relaxed) >= count;
        until(sender, "received", received).await;
    }

    /// Drives the sender until the check of its message has started.
    async fn checks(&self, sender: &mut Peer, message: &ConsensusMessage) {
        let message = wire(message);
        let started = || self.checked.lock().unwrap().contains(&message);
        until(sender, "checked", started).await;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|task| task.abort());
    }
}

/// `node` with the blocks of `views`, behind a service whose checks take as
/// long as `held` says (none: a service without checks).
async fn run_behind<F: Fn(&H2Message) -> u64 + Send + Sync + 'static>(
    (mut node, log): (Node, Arc<Log>),
    views: &[u64],
    held: Option<F>,
) -> Running {
    for view in views {
        let imported = ConsensusEvent::BlockImportedWithParent {
            block_hash: block_of(*view),
            parent_hash: identity().genesis_hash,
        };
        node.orch.engine.process_event(imported).unwrap();
    }
    let schedule = node.orch.engine.leader_schedule();
    let (mut service, handle, consensus_rx, data_rx) = NetworkService::new_profile1_participant(
        swarm(0),
        HashMap::new(),
        false,
        identity().chain_id,
        identity().genesis_hash,
        64 << 20,
    )
    .unwrap();
    service
        .trust_signed_messages_without_peer_bindings()
        .unwrap();
    service.set_consensus_msg_member(true);
    handle.set_consensus_msg_base_eff(Duration::from_secs(24));
    let keys = (0..N).map(|i| test_key(i).public_key()).collect();
    handle.set_consensus_msg_keys(keys);
    let marks = Arc::new(EngineMarks::default());
    let checked = Arc::<Mutex<Vec<_>>>::default();
    if let Some(held) = held {
        let checks = Arc::new(Held(schedule, held, checked.clone()));
        // No list of members: every peer is slowed, none is cut.
        service
            .check_messages(checks, marks.clone(), [], QueueCaps::default())
            .unwrap();
    }
    service
        .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
        .unwrap();
    let addr = service.wait_for_listen_addr(Duration::from_secs(10)).await;
    let peer = service.local_peer_id();
    let Node {
        mut orch,
        _outputs_tx,
        ..
    } = node;
    orch.network = Arc::new(handle);
    orch.consensus_event_rx = Some(consensus_rx);
    orch.net_event_rx = data_rx;
    let orch = orch.with_engine_marks(marks.clone());
    let counts = Arc::new(Counts::default());
    let (recorder, mut service) = (counts.clone(), Box::pin(service.run()));
    let service = std::future::poll_fn(move |cx| {
        metrics::with_local_recorder(&*recorder, || service.as_mut().poll(cx))
    });
    Running {
        peer,
        addr: addr.expect("listener"),
        log,
        counts,
        checked,
        marks,
        tasks: vec![tokio::spawn(service), tokio::spawn(orch.run())],
    }
}

/// Another member's swarm, connected and subscribed.
async fn joined(target: &Running) -> Peer {
    let mut peer = swarm(1);
    let topic = n42_network::gossipsub::topics::gov5_h2_topic(identity().genesis_hash);
    peer.behaviour_mut().gossipsub.subscribe(&topic).unwrap();
    peer.dial(target.addr.clone()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(
                gossipsub::Event::Subscribed { topic: t, .. },
            )) = peer.select_next_some().await
                && t == topic.hash()
            {
                break;
            }
        }
    })
    .await
    .expect("target subscribed");
    peer
}

async fn drive(peer: &mut Peer, time: Duration) {
    let _ = tokio::time::timeout(time, async {
        loop {
            peer.select_next_some().await;
        }
    })
    .await;
}

/// Drives the peer until `fact` holds.
async fn until(peer: &mut Peer, what: &str, fact: impl Fn() -> bool) {
    let end = tokio::time::Instant::now() + 2 * LONG;
    while !fact() {
        assert!(tokio::time::Instant::now() < end, "never {what}");
        drive(peer, MS(5)).await;
    }
}

fn send(peer: &mut Peer, message: &H2Message) {
    let topic = n42_network::gossipsub::topics::gov5_h2_topic(identity().genesis_hash);
    let data = encode_gov5_gossip_message(message).unwrap();
    peer.behaviour_mut().gossipsub.publish(topic, data).unwrap();
}

/// Publishes the messages, then drives the swarm for `settle`.
async fn publish(peer: &mut Peer, messages: &[ConsensusMessage], settle: Duration) {
    for message in messages {
        send(peer, &wire(message));
    }
    drive(peer, settle).await;
}

/// `floor_within` while the peer's swarm is driven.
async fn floor_of(target: &Running, peer: &mut Peer, time: Duration) -> Option<u64> {
    tokio::select! {
        floor = floor_within(&target.log, time) => floor,
        () = async { loop { peer.select_next_some().await; } } => unreachable!(),
    }
}

/// A certificate far ahead waits for its signer's next turn when the commit
/// comes. The member writes no floor below the view that certificate enters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_in_the_far_lane_is_handled_before_the_end() {
    let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    publish(&mut peer, &[timeout_of(2, 100, vote_qc(3))], MS(200)).await;
    publish(&mut peer, &[timeout_of(2, 200, vote_qc(199))], MS(100)).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(200));
}

/// The same behind a peer that has used its budget of failed checks up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_behind_a_spent_budget_is_handled_before_the_end() {
    let held = |message: &H2Message| match message {
        H2Message::Decide(_) => 0,
        _ => 40,
    };
    let target = run_behind(collected_member(), &[COMMIT], Some(held)).await;
    let (mut spent, mut peer) = (joined(&target).await, joined(&target).await);
    let forged = |view: u64| match timeout_of(1, view, vote_qc(3)) {
        ConsensusMessage::Timeout(mut timeout) => {
            timeout.sender = 2;
            ConsensusMessage::Timeout(timeout)
        }
        other => other,
    };
    let mut messages: Vec<_> = (0..90).map(|n| forged(6 + n % 45)).collect();
    // Bytes of their own: gossip takes the same ones once.
    for (n, message) in messages.iter_mut().enumerate() {
        if let ConsensusMessage::Timeout(timeout) = message {
            timeout.high_qc.view = 1 + n as u64 % 5;
            timeout.high_qc.block_hash = B256::with_last_byte(n as u8);
        }
    }
    messages.push(timeout_of(2, 40, vote_qc(39)));
    publish(&mut spent, &messages, MS(1)).await;
    target.received(&mut spent, 91).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(40));
}

/// The same with its check still running on a worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_on_a_worker_is_handled_before_the_end() {
    let held = |message: &H2Message| match message {
        H2Message::Timeout(_) => 700,
        _ => 0,
    };
    let target = run_behind(collected_member(), &[COMMIT], Some(held)).await;
    let mut peer = joined(&target).await;
    let timeout = timeout_of(2, 40, vote_qc(39));
    publish(&mut peer, std::slice::from_ref(&timeout), MS(1)).await;
    target.checks(&mut peer, &timeout).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(40));
}

/// The same for a Timeout that came by request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timeout_by_request_is_handled_before_the_end() {
    let held = |message: &H2Message| match message {
        H2Message::Timeout(_) => 700,
        _ => 0,
    };
    let (mut node, log) = collected_member();
    let gate = super::super::am42_consensus_msg::gate();
    node.orch = node.orch.with_profile1_gate(gate);
    let target = run_behind((node, log), &[COMMIT], Some(held)).await;
    let mut peer = joined(&target).await;
    request(&mut peer, &target, &timeout_of(2, 40, vote_qc(39))).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(40));
}

/// The same without message checks: its signature check waits for a thread.
#[test]
fn a_timeout_by_request_is_handled_without_message_checks_too() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (mut node, log) = collected_member();
        let gate = super::super::am42_consensus_msg::gate();
        node.orch = node.orch.with_profile1_gate(gate);
        let none: Option<fn(&H2Message) -> u64> = None;
        let target = run_behind((node, log), &[COMMIT], none).await;
        let mut peer = joined(&target).await;
        let (open, busy) = std::sync::mpsc::channel::<()>();
        let busy = tokio::task::spawn_blocking(move || busy.recv());
        request(&mut peer, &target, &timeout_of(2, 40, vote_qc(39))).await;
        publish(&mut peer, &[decide_of(COMMIT)], MS(750)).await;
        drop(open);
        let floor = floor_of(&target, &mut peer, LONG).await;
        assert_eq!(floor, Some(40));
        assert!(busy.await.unwrap().is_err());
    });
}

/// Sends a message by `/rpc/consensus_msg/1`, twice. The service takes one of
/// a view and signer and refuses the next at once: with that answer it has both.
async fn request(peer: &mut Peer, target: &Running, message: &ConsensusMessage) {
    use libp2p::request_response::{Event, Message};
    let envelope = H2V4Envelope {
        identity: identity(),
        changes_hash: B256::ZERO,
        message: wire(message),
    };
    let request = ConsensusMsgRequest(encode_envelope(&envelope).unwrap());
    for _ in 0..2 {
        let requests = &mut peer.behaviour_mut().consensus_msg;
        requests.send_request(&target.peer, request.clone());
    }
    let refused = async {
        loop {
            if let SwarmEvent::Behaviour(N42BehaviourEvent::ConsensusMsg(Event::Message {
                message: Message::Response { response, .. },
                ..
            })) = peer.select_next_some().await
            {
                break response;
            }
        }
    };
    let answer = tokio::time::timeout(LONG, refused).await.unwrap();
    assert_eq!(answer, n42_network::consensus_msg::RESULT_RATE_LIMITED);
}

/// A member whose channels the test fills. The commit is here; the import of
/// its block ends while `consensus` and `data` wait in the channels.
async fn import_ends_beside(consensus: Vec<NetworkEvent>, data: Vec<NetworkEvent>) -> Arc<Log> {
    import_ends_with(collected_member(), consensus, data, |_| (Vec::new(), true)).await
}

/// `answer` says for a ticket what comes before it is answered and whether all
/// was checked.
async fn import_ends_with(
    (mut node, log): (Node, Arc<Log>),
    consensus: Vec<NetworkEvent>,
    data: Vec<NetworkEvent>,
    answer: impl FnMut(u64) -> (Vec<NetworkEvent>, bool),
) -> Arc<Log> {
    decide(&mut node, COMMIT, block_of(COMMIT));
    let Node {
        mut orch,
        commands,
        priority,
        ..
    } = node;
    let (consensus_tx, consensus_rx) = mpsc::channel(2048);
    let (data_tx, data_rx) = mpsc::channel(2048);
    orch.consensus_event_rx = Some(consensus_rx);
    orch.net_event_rx = data_rx;
    for event in consensus {
        consensus_tx.try_send(event).unwrap();
    }
    for event in data {
        data_tx.try_send(event).unwrap();
    }
    let done = (
        block_of(COMMIT),
        0,
        B256::repeat_byte(1),
        COMMIT,
        false,
        None,
    );
    orch.eager_import_done_tx.try_send(done).unwrap();
    let running = tokio::spawn(orch.run());
    let network = serve(commands, priority, consensus_tx, data_tx, answer);
    tokio::select! {
        () = network => {}
        _ = floor_within(&log, LONG) => {}
    }
    running.abort();
    log
}

/// The network's side of [`import_ends_with`]. Like the service, it takes
/// commands while an event waits for room.
async fn serve(
    mut commands: mpsc::Receiver<NetworkCommand>,
    mut priority: mpsc::Receiver<NetworkCommand>,
    consensus: mpsc::Sender<NetworkEvent>,
    data: mpsc::Sender<NetworkEvent>,
    mut answer: impl FnMut(u64) -> (Vec<NetworkEvent>, bool),
) {
    let (events, mut waiting) = mpsc::unbounded_channel();
    let sending = async {
        while let Some((event, is_data)) = waiting.recv().await {
            let lane = if is_data { &data } else { &consensus };
            lane.send(event).await.unwrap();
        }
    };
    let taking = async {
        loop {
            let command = tokio::select! {
                Some(command) = commands.recv() => command,
                Some(command) = priority.recv() => command,
                else => break,
            };
            let NetworkCommand::MarkArrivals { ticket } = command else {
                continue;
            };
            let (before, all_checked) = answer(ticket);
            for event in before {
                events.send((event, false)).unwrap();
            }
            for data in [false, true] {
                let mark = NetworkEvent::ArrivalsHandedUp {
                    ticket,
                    data,
                    all_checked,
                    own_checked: true,
                };
                events.send((mark, data)).unwrap();
            }
        }
    };
    tokio::select! {
        () = sending => {}
        () = taking => {}
    }
}

fn event(message: ConsensusMessage) -> NetworkEvent {
    NetworkEvent::ConsensusMessage {
        source: PeerId::random(),
        message: Box::new(message),
    }
}

/// More than one batch waits in the consensus channel when the import ends;
/// the certificate is in the last message.
#[tokio::test]
async fn messages_in_the_channel_are_handled_before_the_end() {
    let mut waiting: Vec<_> = (0..600u32)
        .map(|n| event(timeout_of(1 + (n % 3) as u8, 2, vote_qc(1))))
        .collect();
    waiting.push(event(timeout_of(2, 40, vote_qc(39))));
    let log = import_ends_beside(waiting, Vec::new()).await;
    assert_eq!(*log.floors.lock().unwrap(), [40]);
}

/// More far messages of one peer than it may send at once while the member
/// does not abstain: none is dropped.
#[tokio::test]
async fn no_far_message_is_dropped_before_the_end() {
    let source = PeerId::random();
    let waiting = (0..9u64).map(|n| {
        let high = if n == 8 { 39 } else { 1 };
        NetworkEvent::ConsensusMessage {
            source,
            message: Box::new(timeout_of(2, 100 + n, vote_qc(high))),
        }
    });
    let log = import_ends_beside(waiting.collect(), Vec::new()).await;
    assert_eq!(*log.floors.lock().unwrap(), [40]);
}

/// A consensus channel that never runs empty does not keep the replies back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_consensus_channel_does_not_keep_the_replies_back() {
    let (mut node, log) = collected_member();
    decide(&mut node, COMMIT, block_of(COMMIT));
    let Node {
        mut orch,
        commands,
        priority,
        ..
    } = node;
    let (consensus_tx, consensus_rx) = mpsc::channel(300);
    let (data_tx, data_rx) = mpsc::channel(2048);
    orch.consensus_event_rx = Some(consensus_rx);
    orch.net_event_rx = data_rx;
    let message = timeout_of(2, 30, vote_qc(3));
    let filler = consensus_tx.clone();
    for _ in 0..300 {
        filler.try_send(event(message.clone())).unwrap();
    }
    let done = (
        block_of(COMMIT),
        0,
        B256::repeat_byte(1),
        COMMIT,
        false,
        None,
    );
    orch.eager_import_done_tx.try_send(done).unwrap();
    let filling = async {
        while filler.send(event(message.clone())).await.is_ok() {}
        std::future::pending::<()>().await
    };
    let running = tokio::spawn(orch.run());
    let nothing = |_| (Vec::new(), true);
    let network = serve(commands, priority, consensus_tx, data_tx, nothing);
    let floor = tokio::select! {
        () = filling => None,
        () = network => None,
        floor = floor_within(&log, LONG) => floor,
    };
    running.abort();
    assert_eq!(floor, Some(COMMIT + 1));
}

/// The same for a certificate on the channel of replies.
#[tokio::test]
async fn a_certificate_among_the_replies_is_handled_before_the_end() {
    use n42_network::view_cert::{ViewCertBody, ViewCertResponse};
    let qc: H2QuorumCertificate =
        n42_network::h2_bridge::quorum_certificate_to_h2(&vote_qc(39)).unwrap();
    let body = ViewCertBody {
        kind: ReportCertKind::VoteQc as u8,
        changes_hash: B256::ZERO,
        cert: n42_network::h2_wire::encode_h2_qc(&qc).unwrap(),
    };
    let reply = NetworkEvent::ViewCertResponse {
        peer: PeerId::random(),
        view: 1,
        outcome: Ok(ViewCertResponse::Cert(body)),
    };
    let log = import_ends_beside(Vec::new(), vec![reply]).await;
    assert_eq!(*log.floors.lock().unwrap(), [40]);
}

/// A failed end is tried again behind a new mark: what came in between is
/// covered.
#[tokio::test]
async fn after_a_failed_end_a_new_mark_is_set() {
    let member = collected_member();
    *member.1.fail_floors.lock().unwrap() = 1;
    let tickets = Arc::new(Mutex::new(Vec::new()));
    let seen = tickets.clone();
    let log = import_ends_with(member, Vec::new(), Vec::new(), move |ticket| {
        let mut seen = seen.lock().unwrap();
        seen.push(ticket);
        match seen.len() {
            1 => (Vec::new(), true),
            _ => (vec![event(timeout_of(2, 50, vote_qc(49)))], true),
        }
    })
    .await;
    assert_eq!(*log.floors.lock().unwrap(), [50]);
    assert_eq!(*tickets.lock().unwrap(), [1, 2]);
}

/// A sender that never stops does not put the end off, with near messages or
/// with far ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sender_that_never_stops_does_not_delay_the_end() {
    let target = run_behind(
        collected_member(),
        &[COMMIT],
        Some(|m: &H2Message| match m {
            H2Message::Decide(_) => 0,
            _ => 60,
        }),
    )
    .await;
    let (mut sender, mut peer) = (joined(&target).await, joined(&target).await);
    let sending = async {
        for n in 0u64.. {
            // A new view each time: near, far.
            let near = timeout_of(1 + (n % 3) as u8, 22 + n % 48, vote_qc(1 + n % 4));
            send_if_new(&mut sender, &wire(&near));
            let far = timeout_of(1 + (n % 3) as u8, 1_000 + n, vote_qc(3));
            send_if_new(&mut sender, &wire(&far));
            drive(&mut sender, MS(8)).await;
        }
    };
    let ending = async {
        drive(&mut peer, MS(1_000)).await;
        publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
        floor_of(&target, &mut peer, LONG).await
    };
    tokio::select! {
        () = sending => unreachable!(),
        floor = ending => assert_eq!(floor, Some(COMMIT + 1)),
    }
}

/// [`send`]; the same bytes a second time are no message.
fn send_if_new(peer: &mut Peer, message: &H2Message) {
    let topic = n42_network::gossipsub::topics::gov5_h2_topic(identity().genesis_hash);
    let data = encode_gov5_gossip_message(message).unwrap();
    let _ = peer.behaviour_mut().gossipsub.publish(topic, data);
}

/// A service without message checks answers as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_message_checks_the_abstention_ends() {
    let none: Option<fn(&H2Message) -> u64> = None;
    let target = run_behind(collected_member(), &[COMMIT], none).await;
    let mut peer = joined(&target).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(COMMIT + 1));
}

/// The network without a service: what the channels hold is handled first.
#[tokio::test]
async fn without_a_service_the_abstention_ends_behind_the_channels() {
    let (mut node, log) = collected_member();
    decide(&mut node, COMMIT, block_of(COMMIT));
    let Node {
        mut orch,
        commands,
        priority,
        ..
    } = node;
    drop((commands, priority));
    let (consensus_tx, consensus_rx) = mpsc::channel(16);
    let (_data_tx, data_rx) = mpsc::channel(16);
    orch.consensus_event_rx = Some(consensus_rx);
    orch.net_event_rx = data_rx;
    let waiting = event(timeout_of(2, 40, vote_qc(39)));
    consensus_tx.try_send(waiting).unwrap();
    let done = (
        block_of(COMMIT),
        0,
        B256::repeat_byte(1),
        COMMIT,
        false,
        None,
    );
    orch.eager_import_done_tx.try_send(done).unwrap();
    let running = tokio::spawn(orch.run());
    assert_eq!(floor_within(&log, LONG).await, Some(40));
    running.abort();
}

/// A block that becomes durable without any event ends the abstention.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_that_becomes_durable_ends_the_abstention_by_the_timer() {
    let (node, log) = collected_member();
    log.durable.store(false, Ordering::Relaxed);
    let target = run_behind((node, log), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    assert_eq!(floor_of(&target, &mut peer, MS(1_200)).await, None);
    target.log.durable.store(true, Ordering::Relaxed);
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(COMMIT + 1));
}

/// The peers answer view reports as the members beside them, until `end`.
/// Returns what `end` gave and how often a peer was asked.
async fn answering<T>(peers: &mut [(Peer, Node)], end: impl Future<Output = T>) -> (T, usize) {
    let asked = std::cell::Cell::new(0);
    let value = answering_until(peers, &asked, end).await;
    (value, asked.get())
}

/// [`answering`], which counts in `asked`.
async fn answering_until<T>(
    peers: &mut [(Peer, Node)],
    asked: &std::cell::Cell<usize>,
    end: impl Future<Output = T>,
) -> T {
    use libp2p::request_response::{Event, Message};
    let mut end = std::pin::pin!(end);
    loop {
        let events = peers.iter_mut().map(|(peer, _)| peer.select_next_some());
        let (event, at, _) = tokio::select! {
            value = &mut end => return value,
            event = libp2p::futures::future::select_all(events) => event,
        };
        if let SwarmEvent::Behaviour(N42BehaviourEvent::ViewReport(Event::Message {
            peer: from,
            message: Message::Request {
                request, channel, ..
            },
            ..
        })) = event
        {
            asked.set(asked.get() + 1);
            let (peer, member) = &mut peers[at];
            let body = answer(member, from, request.0).await.unwrap();
            let reply = n42_network::view_report::ViewReportResponse(body);
            let reports = &mut peer.behaviour_mut().view_report;
            assert!(reports.send_response(channel, reply).is_ok());
        }
    }
}

/// A message whose check breaks off is lost, and with it what it showed: the
/// floor is collected anew, and the end needs a commit above the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_lost_unchecked_starts_a_new_round() {
    let held = |message: &H2Message| match message {
        H2Message::Timeout(_) => panic!("the check breaks off"),
        _ => 0,
    };
    let target = run_behind(collected_member(), &[COMMIT, 45], Some(held)).await;
    let mut peers = Vec::new();
    for index in 1..N {
        let member = responder(index, 40, vote_qc(38));
        peers.push((joined(&target).await, member));
    }
    let sender = &mut peers[0].0;
    publish(sender, &[timeout_of(2, 40, vote_qc(39))], MS(1)).await;
    publish(sender, &[decide_of(COMMIT)], MS(1)).await;
    let (floor, asked) = answering(&mut peers, floor_within(&target.log, MS(1_000))).await;
    assert_eq!(
        (floor, asked),
        (None, 0),
        "the next round comes after a pause"
    );
    let asked = std::cell::Cell::new(0);
    let round = async {
        while asked.get() < 3 {
            tokio::time::sleep(MS(10)).await;
        }
        floor_within(&target.log, MS(1_000)).await
    };
    let round = tokio::time::timeout(LONG, answering_until(&mut peers, &asked, round));
    let floor = round.await.expect("a new round");
    assert_eq!(
        (floor, asked.get()),
        (None, 3),
        "one round, and no end by the old commit"
    );
    publish(&mut peers[0].0, &[decide_of(45)], MS(1)).await;
    let (floor, _) = answering(&mut peers, floor_within(&target.log, LONG)).await;
    assert_eq!(floor, Some(46));
}

/// The loss of a message drops the floor of the reports, not the views shown.
/// The first round after it comes after a pause. A restart then starts as any
/// other that abstains, also beside a snapshot.
#[tokio::test]
async fn a_floor_given_up_leaves_nothing_that_stops_a_restart() {
    use crate::persistence::{journal_beside_snapshot, refuse_older_vote_log};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let mut member = abstaining_node(&path);
    let mut others = [
        responder(1, 1, QuorumCertificate::genesis()),
        responder(2, 10, vote_qc(9)),
        responder(3, 1, QuorumCertificate::genesis()),
    ];
    let peers: Vec<PeerId> = others.iter().map(|other| other.peer).collect();
    connect(&mut member, &peers).await;
    member.orch.init_view_report_requester();
    member.orch.engine.wait_for_arrived_messages();
    full_round(&mut member, &mut others).await;
    assert_eq!(collected(&member), Some(11));
    member.orch.note_shown_view(30);
    commit(&mut member, 12);
    member.orch.drive_abstention_end();
    for data in [false, true] {
        member.orch.note_arrivals_handed_up(1, data, data, true);
    }
    member.orch.drive_abstention_end();
    assert_eq!(collected(&member), None);
    let pause = member.orch.view_report_round_deadline().unwrap() - tokio::time::Instant::now();
    assert!(pause > MS(1_500), "{pause:?}");

    let snapshot = crate::persistence::ConsensusSnapshot {
        version: 5,
        current_view: member.orch.engine.current_view(),
        locked_qc: member.orch.engine.locked_qc().clone(),
        last_committed_qc: member.orch.engine.last_committed_qc().clone(),
        consecutive_timeouts: 0,
        timeout_count_view: 0,
        scheduled_epoch_transition: None,
        authorized_verifiers: Vec::new(),
        committed_block_count: 1,
        last_voted_view: 0,
        last_commit_voted_view: 0,
        current_epoch_validators: None,
        execution_validated_head_view: 0,
        execution_validated_head_hash: B256::ZERO,
    };
    drain(&mut member.commands);
    full_round(&mut member, &mut others).await;
    assert_eq!(collected(&member), Some(30), "the views shown stay covered");
    assert!(
        !member.orch.engine.recheck_abstention_end(),
        "12 is not above 30"
    );
    drop(member);

    refuse_older_vote_log(&path, None).unwrap();
    let journal = classify_journal(&path).unwrap();
    let journal = journal_beside_snapshot(journal, Some(&snapshot));
    assert!(!journal.rules_out_abstention());
    assert_eq!(plan_vote_floor(journal, None, true), VoteFloorPlan::Abstain);
    let mut member = abstaining_node(&path);
    connect(&mut member, &peers).await;
    member.orch.init_view_report_requester();
    full_round(&mut member, &mut others).await;
    let floor = collected(&member).unwrap();
    commit(&mut member, floor + 1);
    assert!(!member.orch.engine.is_abstaining());
    assert_eq!(load_vote_log(&path).unwrap().vote_floor, floor + 2);
    let journal = classify_journal(&path).unwrap();
    assert!(journal.rules_out_abstention());
}

/// The floor of the second round is not below the one given up, also when the
/// member that reported the highest view does not answer again.
#[tokio::test]
async fn a_new_floor_is_not_below_the_one_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let mut member = abstaining_node(&dir.path().join("vote_log.bin"));
    let low = |index| responder(index, 1, QuorumCertificate::genesis());
    let mut others = [low(1), responder(2, 10, vote_qc(9)), low(3)];
    let peers: Vec<PeerId> = others.iter().map(|other| other.peer).collect();
    connect(&mut member, &peers).await;
    member.orch.init_view_report_requester();
    full_round(&mut member, &mut others).await;
    assert_eq!(collected(&member), Some(11));
    member.orch.engine.give_up_collected_floor();
    assert_eq!(collected(&member), None);

    others[1] = low(2);
    let peer = others[1].peer;
    connect(&mut member, &[peer]).await;
    member.orch.init_view_report_requester();
    full_round(&mut member, &mut others).await;
    assert_eq!(collected(&member), Some(11));
    commit(&mut member, 11);
    assert!(member.orch.engine.is_abstaining());
    commit(&mut member, 12);
    assert!(!member.orch.engine.is_abstaining());
}

/// One peer's blocks have taken all its room in the lane to the engine while the
/// member is busy, and more of them are dropped. A message still has its place,
/// also when that peer is the first to bring it: it is covered, and no new round
/// starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_backlog_keeps_the_place_of_another_peer() {
    let (mut node, log) = collected_member();
    let gate = super::super::am42_consensus_msg::gate();
    node.orch = node.orch.with_profile1_gate(gate);
    let target = run_behind((node, log), &[COMMIT], Some(|_: &_| 0)).await;
    let (mut first, mut peer) = (joined(&target).await, joined(&target).await);
    let topic = n42_network::gossipsub::topics::gov5_block_topic(identity().genesis_hash);
    first.behaviour_mut().gossipsub.subscribe(&topic).unwrap();
    drive(&mut first, MS(300)).await;
    let brings = std::cell::Cell::new(false);
    let timeout = timeout_of(2, 40, vote_qc(39));
    let filling = async {
        let mut sent = 0;
        loop {
            if brings.take() {
                send(&mut first, &wire(&timeout));
            }
            // Not far ahead of the service: gossip drops what waits for long.
            let received = target.counts.received.load(Ordering::Relaxed);
            for _ in 0..if sent < received + 200 { 20 } else { 1 } {
                let block = wire_block(sent, None).1;
                let data = n42_network::snappy_pool::raw_compress(&block).unwrap();
                let gossip = &mut first.behaviour_mut().gossipsub;
                if gossip.publish(topic.clone(), data).is_ok() {
                    sent += 1;
                }
            }
            drive(&mut first, MS(4)).await;
        }
    };
    let ending = async {
        let open = target.log.hold();
        publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
        until(&mut peer, "busy", || target.log.is_held()).await;
        let full = || target.counts.dropped.load(Ordering::Relaxed) > 0;
        until(&mut peer, "full", full).await;
        // The same bytes come from the first peer first, so gossip gives the
        // member no copy of this peer.
        brings.set(true);
        target.checks(&mut peer, &timeout).await;
        send_if_new(&mut peer, &wire(&timeout));
        let other = timeout_of(3, 35, vote_qc(34));
        publish(&mut peer, std::slice::from_ref(&other), MS(1)).await;
        target.checks(&mut peer, &other).await;
        drop(open);
        floor_of(&target, &mut peer, LONG).await
    };
    tokio::select! {
        () = filling => unreachable!(),
        floor = ending => assert_eq!(floor, Some(40)),
    }
}

/// Neither the peer that brings a far message nor another takes its place with
/// more of the same signer, whose views are higher and certificates are not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_far_message_keeps_its_place_beside_higher_views() {
    let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
    let (mut peer, mut other) = (joined(&target).await, joined(&target).await);
    let far = |from: u64| -> Vec<_> {
        let far = (from..from + 9).map(|view| timeout_of(2, view, vote_qc(3)));
        far.collect()
    };
    publish(&mut peer, &[timeout_of(2, 80, vote_qc(3))], MS(100)).await;
    publish(&mut peer, &[timeout_of(2, 90, vote_qc(89))], MS(1)).await;
    publish(&mut peer, &far(100), MS(100)).await;
    target.received(&mut peer, 11).await;
    publish(&mut other, &far(200), MS(100)).await;
    target.received(&mut other, 20).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(90));
}

/// A Timeout's signature does not cover its certificate. Copies with others,
/// true or false, that another peer brings first take nothing from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn other_copies_of_a_message_take_nothing_from_it() {
    for view in [40, 400] {
        let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
        let (mut first, mut peer) = (joined(&target).await, joined(&target).await);
        let mut copies: Vec<_> = (1..9).map(|n| timeout_of(2, view, vote_qc(n))).collect();
        for n in 1..9 {
            let mut false_qc = vote_qc(3);
            false_qc.view = view - n;
            copies.push(timeout_of(2, view, false_qc));
        }
        publish(&mut first, &copies, MS(300)).await;
        target.received(&mut first, 16).await;
        publish(&mut peer, &[timeout_of(2, view, vote_qc(30))], MS(1)).await;
        publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
        let floor = floor_of(&target, &mut peer, LONG).await;
        assert_eq!(floor, Some(31), "view {view}");
    }
}

/// A leader that proposes three blocks in one view: the certificate beside the
/// third is covered as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_certificate_of_a_third_proposal_is_covered() {
    let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    for (block, high) in [(1, 3), (2, 4), (3, 39)] {
        let proposal = proposal_of(50, B256::repeat_byte(block), vote_qc(high));
        publish(&mut peer, &[proposal], MS(100)).await;
    }
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(40));
}

/// A NewView of member 1, which leads `view`, on the TC of `timed_out`.
fn new_view_of(view: u64, timed_out: u64) -> ConsensusMessage {
    let message = n42_consensus::protocol::quorum::ConsensusSigningProfile::H2V4(identity())
        .new_view_message(view);
    ConsensusMessage::NewView(n42_primitives::consensus::NewView {
        view,
        timeout_cert: quorum_tc(timed_out, [1, 2, 3], vote_qc(3)),
        leader: 1,
        signature: test_key(1).sign_h2_v4(&message),
    })
}

/// At tenure 8 a TC leads to the next leader's first view. That view is covered
/// though a QC of the same view as the TC, which leads to the next view only,
/// came before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_view_after_a_tc_is_covered_at_every_tenure() {
    let (mut node, log) = collected_member();
    node.orch.engine.set_leader_schedule(tenure8());
    let target = run_behind((node, log), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    // The engine stands at a low view while the other two are checked.
    let open = target.log.hold();
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    until(&mut peer, "busy", || target.log.is_held()).await;
    for message in [timeout_of(2, 98, vote_qc(97)), new_view_of(104, 97)] {
        publish(&mut peer, std::slice::from_ref(&message), MS(200)).await;
        target.checks(&mut peer, &message).await;
    }
    drive(&mut peer, MS(200)).await;
    drop(open);
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(104));
}

/// The TC of a NewView far ahead is covered, though its high QC is lower than
/// one that came before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_certificate_of_a_far_new_view_is_covered() {
    let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    publish(&mut peer, &[timeout_of(2, 40, vote_qc(15))], MS(100)).await;
    publish(&mut peer, &[new_view_of(401, 400)], MS(100)).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(401));
}

/// A proposal of member 2, which leads `view`.
fn proposal_of(view: u64, block_hash: B256, justify_qc: QuorumCertificate) -> ConsensusMessage {
    let message = n42_consensus::protocol::quorum::ConsensusSigningProfile::H2V4(identity())
        .proposal_message(view, block_hash, &None);
    ConsensusMessage::Proposal(Proposal {
        view,
        block_hash,
        justify_qc,
        proposer: 2,
        signature: test_key(2).sign_h2_v4(&message),
        prepare_qc: None,
        tx_root_hash: None,
        validator_changes: None,
    })
}

/// The first block of the Profile-1 vectors with a mark of its own and `qc` in
/// its header: its header and its gov5 form.
fn wire_block(mark: u64, qc: Option<&QuorumCertificate>) -> (Vec<u8>, Vec<u8>) {
    static FIRST: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let first = FIRST.get_or_init(|| super::super::profile1::v1().0.block1);
    let mut header = n42_chainspec::profile1::Profile1Header::decode(first).unwrap();
    header.header.mix_hash = B256::from(U256::from(mark));
    if let Some(qc) = qc {
        let qc = n42_network::h2_bridge::quorum_certificate_to_h2(qc).unwrap();
        let qc = n42_network::h2_wire::encode_h2_qc(&qc).unwrap();
        let view = 1u64.to_le_bytes();
        header.header.extra_data = [b"N42H".as_slice(), &view, &qc, &[0; 96]].concat().into();
    }
    let raw = header.encode();
    let block = super::super::profile1::gov5_wire_block(&raw, header.header.beneficiary);
    (raw, block)
}

/// While the member abstains, a better far message of a signer does not take
/// the place of one with a higher certificate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_far_message_is_not_let_go_for_a_higher_one() {
    let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    let far = [(90, 3), (100, 99), (200, 2)];
    for (view, high) in far {
        publish(&mut peer, &[timeout_of(2, view, vote_qc(high))], MS(100)).await;
    }
    drive(&mut peer, MS(1_200)).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(100));
}

/// What another member claims without a certificate shows nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_timeout_of_a_huge_view_changes_nothing() {
    let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    let huge = timeout_of(2, 1_000_000_000, vote_qc(3));
    publish(&mut peer, &[huge, timeout_of(3, 60, vote_qc(2))], MS(150)).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(COMMIT + 1));
}

/// The messages that member 0 may have signed in `view` before, signed by
/// `key`; and whether each may stand for a lost lock.
fn own_messages(view: u64, key: u8) -> Vec<(ConsensusMessage, bool)> {
    use n42_primitives::consensus::{Vote, h2_v4_commit_signing_message};
    let (block_hash, key) = (B256::repeat_byte(0x77), test_key(key));
    let vote = h2_v4_vote_signing_message(identity(), view, block_hash);
    let commit = h2_v4_commit_signing_message(identity(), view, block_hash, B256::ZERO);
    let timeout = h2_v4_timeout_signing_message(identity(), view);
    let proposal = n42_consensus::protocol::quorum::ConsensusSigningProfile::H2V4(identity())
        .proposal_message(view, block_hash, &None);
    vec![
        (
            ConsensusMessage::Timeout(TimeoutMessage {
                view,
                // It does not verify: the view counts all the same.
                high_qc: QuorumCertificate {
                    view: 4,
                    ..vote_qc(3)
                },
                sender: 0,
                signature: key.sign_h2_v4(&timeout),
            }),
            false,
        ),
        (
            ConsensusMessage::Vote(Vote {
                view,
                block_hash,
                voter: 0,
                signature: key.sign_h2_v4(&vote),
            }),
            true,
        ),
        (
            ConsensusMessage::CommitVote(CommitVote {
                view,
                block_hash,
                voter: 0,
                signature: key.sign_h2_v4(&commit),
            }),
            true,
        ),
        (
            ConsensusMessage::Proposal(Proposal {
                view,
                block_hash,
                justify_qc: vote_qc(3),
                proposer: 0,
                signature: key.sign_h2_v4(&proposal),
                prepare_qc: None,
                tx_root_hash: None,
                validator_changes: None,
            }),
            true,
        ),
    ]
}

/// A view that this member leads, near and beyond the window.
const OWN_VIEWS: [u64; 2] = [32, 200];

/// A message of this member's own key raises the floor over its view. One that
/// may stand for a lock holds the end up until a commit above it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_of_the_own_key_is_covered() {
    for view in OWN_VIEWS {
        for (message, holds) in own_messages(view, 0) {
            let kind = wire(&message).kind();
            let views = [COMMIT, view + 1];
            let target = run_behind(collected_member(), &views, Some(|_: &_| 0)).await;
            let mut peer = joined(&target).await;
            publish(&mut peer, &[message], MS(200)).await;
            publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
            if !holds {
                let floor = floor_of(&target, &mut peer, LONG).await;
                assert_eq!(floor, Some(view), "{kind:?}");
                continue;
            }
            let floor = floor_of(&target, &mut peer, MS(900)).await;
            assert_eq!(floor, None, "{kind:?} in {view}");
            publish(&mut peer, &[decide_of(view + 1)], MS(1)).await;
            let floor = floor_of(&target, &mut peer, LONG).await;
            assert_eq!(floor, Some(view + 2), "{kind:?}");
        }
    }
}

/// An own vote of a view long left, of no use to a member that signs, still
/// holds the end up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_own_vote_of_a_view_long_left_is_covered() {
    let (node, log) = collected_member();
    log.durable.store(false, Ordering::Relaxed);
    let target = run_behind((node, log), &[COMMIT, 401], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(200)).await;
    publish(&mut peer, &[timeout_of(2, 400, vote_qc(399))], MS(1)).await;
    until(&mut peer, "in view 400", || target.marks.view() >= 400).await;
    let (own, _) = own_messages(OWN_VIEWS[0], 0).swap_remove(2);
    publish(&mut peer, &[own], MS(1)).await;
    target.received(&mut peer, 3).await;
    target.log.durable.store(true, Ordering::Relaxed);
    assert_eq!(floor_of(&target, &mut peer, MS(1_500)).await, None);
    publish(&mut peer, &[decide_of(401)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(402));
}

/// The same messages with another key's signature show nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_with_a_false_own_signature_shows_nothing() {
    let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    for view in OWN_VIEWS {
        for (message, _) in own_messages(view, 2) {
            publish(&mut peer, &[message], MS(20)).await;
        }
    }
    drive(&mut peer, MS(150)).await;
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(COMMIT + 1));
}

/// Own Timeouts that come back again and again while the chain is slow: the
/// next commit above the collected floor ends the abstention.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_timeouts_that_come_back_do_not_put_off_the_end() {
    let target = run_behind(collected_member(), &[COMMIT], Some(|_: &_| 0)).await;
    let mut peer = joined(&target).await;
    for round in 0..3 {
        let own: Vec<_> = (6..30)
            .map(|view| timeout_of(0, view, vote_qc(1 + round)))
            .collect();
        publish(&mut peer, &own, MS(150)).await;
    }
    publish(&mut peer, &[decide_of(COMMIT)], MS(1)).await;
    let floor = floor_of(&target, &mut peer, LONG).await;
    assert_eq!(floor, Some(29));
}

/// A member whose end is due, asked on `commands` with the first ticket.
fn asking_member() -> (Node, Arc<Log>) {
    let (mut node, log) = collected_member();
    node.orch.engine.wait_for_arrived_messages();
    commit(&mut node, COMMIT);
    assert!(node.orch.engine.abstention_end_due());
    node.orch.drive_abstention_end();
    let asked = node.priority.try_recv();
    assert!(matches!(
        asked,
        Ok(NetworkCommand::MarkArrivals { ticket: 1 })
    ));
    (node, log)
}

/// Both marks are needed, those of the open ticket, and range replies that
/// were being decoded when the second one came.
#[tokio::test]
async fn the_end_waits_for_both_marks_and_the_running_decodes() {
    let (mut node, log) = asking_member();
    let decoding = node.orch.range_decoded.running.clone();
    for (ticket, data) in [(7, false), (7, true), (1, true), (1, false)] {
        node.orch.drive_abstention_end();
        assert!(node.orch.engine.is_abstaining());
        node.orch.note_arrivals_handed_up(ticket, data, true, true);
    }
    node.orch.drive_abstention_end();
    assert!(node.orch.engine.is_abstaining(), "a reply is being decoded");
    // One that starts later is not waited for.
    let _later = node.orch.range_decoded.running.clone();
    drop(decoding);
    node.orch.drive_abstention_end();
    assert!(!node.orch.engine.is_abstaining());
    assert_eq!(*log.floors.lock().unwrap(), [COMMIT + 1]);
}

/// An answer that does not come is asked for again, with the same number.
#[tokio::test]
async fn a_mark_that_is_lost_is_asked_for_again() {
    let (mut node, _log) = asking_member();
    let after = |seconds| tokio::time::Instant::now() + Duration::from_secs(seconds);
    node.orch.drive_abstention_end_at(after(4));
    assert!(node.priority.try_recv().is_err());
    node.orch.drive_abstention_end_at(after(6));
    let asked = node.priority.try_recv();
    assert!(matches!(
        asked,
        Ok(NetworkCommand::MarkArrivals { ticket: 1 })
    ));
}

/// The member of [`asking_member`] once both marks came: its floor.
fn end(mut node: Node) -> u64 {
    for data in [false, true] {
        node.orch.note_arrivals_handed_up(1, data, true, true);
    }
    node.orch.drive_abstention_end();
    assert!(!node.orch.engine.is_abstaining());
    node.orch.engine.vote_floor()
}

/// The certificate of every checked view report is covered: of one after its
/// round, and of one in a round that does not complete, a TC and a JC as well.
#[tokio::test]
async fn certificates_of_view_reports_are_covered() {
    let with_tc = || {
        let mut other = responder(2, 1, QuorumCertificate::genesis());
        let tc = quorum_tc(40, [1, 2, 3], vote_qc(8));
        other.orch.engine.process_view_cert_tc(tc).unwrap();
        other
    };
    let with_jc = || {
        let mut other = responder(2, 1, QuorumCertificate::genesis());
        let jc = EntryCertificate::Jc(join_cert(&[(3, 44), (1, 43)]));
        other.orch.engine.restore_view_entry(Some(jc), true);
        other
    };
    let others = [
        ("QC", responder(2, 41, vote_qc(40)), 41),
        ("TC", with_tc(), 41),
        ("JC", with_jc(), 43),
    ];
    for (name, mut other, floor) in others {
        let (mut node, _log) = asking_member();
        let nonce = B256::repeat_byte(9);
        let body = answer(&mut other, node.peer, nonce).await.unwrap();
        deliver(&mut node, other.peer, nonce, body).await;
        assert_eq!(end(node), floor, "{name} after its round");

        let mut node = collected_member().0;
        node.orch.engine.give_up_collected_floor();
        connect(&mut node, &[other.peer]).await;
        node.orch.init_view_report_requester();
        node.orch.start_view_report_round();
        let nonce = requests(&mut node)[0].1;
        let body = answer(&mut other, node.peer, nonce).await.unwrap();
        deliver(&mut node, other.peer, nonce, body).await;
        node.orch.start_view_report_round();
        node.orch.engine.allow_floor_from_reports();
        let kept = node.orch.engine.adopt_view_report_floor(COLLECTED).unwrap();
        assert_eq!(kept, Some(floor), "{name} of a round that did not complete");
    }
}

/// The CommitQC of a view report that comes after its round is a known commit at once,
/// also the one that a TC carries as its high QC.
#[tokio::test]
async fn the_commit_of_a_report_after_its_round_is_known() {
    use crate::committed_head_resolver::{HashBoundLinks, MarkerResolver};
    use n42_consensus::committed_head::{CommittedHeadResolver, Marker};
    let found = commit_qc_for(30, block_of(30));
    let mut with_tc = responder(2, 1, QuorumCertificate::genesis());
    let tc = quorum_tc(40, [1, 2, 3], found.clone());
    with_tc.orch.engine.process_view_cert_tc(tc).unwrap();
    let with_qc = responder(2, 31, found.clone());
    for (name, mut other) in [("QC", with_qc), ("TC", with_tc)] {
        let (mut node, _log) = asking_member();
        let marker = Marker::Genesis {
            hash: identity().genesis_hash,
        };
        let links = HashBoundLinks::new(|_: &B256| None);
        let resolver = Arc::new(MarkerResolver::new(marker, links));
        node.orch
            .engine
            .set_committed_head_resolver(resolver.clone());
        assert_ne!(resolver.known_commit().as_ref(), Some(&found), "{name}");
        let nonce = B256::repeat_byte(9);
        let body = answer(&mut other, node.peer, nonce).await.unwrap();
        deliver(&mut node, other.peer, nonce, body).await;
        assert_eq!(resolver.known_commit().as_ref(), Some(&found), "{name}");
    }
}

/// The certificate in the header of a block is covered on every road by which a
/// live block comes; a false one shows nothing.
#[tokio::test]
async fn certificates_in_headers_are_covered() {
    let keys: Vec<_> = (0..N).map(|i| test_key(i).public_key()).collect();
    let true_qc = vote_qc(50);
    let mut false_qc = true_qc.clone();
    false_qc.view = 60;
    for (road, qc, floor) in [
        ("body", &true_qc, 51),
        ("body", &false_qc, COMMIT + 1),
        ("asked", &true_qc, 51),
        ("body beside a native copy", &true_qc, 51),
        ("native", &true_qc, 51),
        ("native", &false_qc, COMMIT + 1),
    ] {
        let mut node = asking_member().0;
        let gate = super::super::am42_consensus_msg::gate_of(&keys);
        node.orch = node.orch.with_profile1_gate(gate);
        let (header, block) = wire_block(1, Some(qc));
        let hash = alloy_primitives::keccak256(&header);
        let source = node.peer;
        if road == "body beside a native copy" {
            let kept = [hash];
            let orch = &mut node.orch;
            assert!(orch.cache_pending_block_data_with_metadata(hash, vec![1], &kept, 1, 1));
        }
        let event = match road {
            "native" => NetworkEvent::BlockAnnouncement {
                source,
                data: bincode::serialize(&BlockDataBroadcast {
                    block_hash: hash,
                    view: 1,
                    payload_json: Vec::new(),
                    timestamp: 1,
                    execution_output: None,
                    leader_ready_unix_ms: 0,
                    native_header_rlp: Some(header),
                })
                .unwrap()
                .into(),
            },
            "asked" => NetworkEvent::Gov5BlockFetched {
                source,
                requested_hash: hash,
                rlp: block.into(),
            },
            _ => NetworkEvent::Gov5Block {
                source,
                rlp: block.into(),
            },
        };
        node.orch.handle_network_event(event).await;
        assert_eq!(end(node), floor, "{road}");
    }
}

/// The certificates of blocks that come by range or by sync are covered.
#[tokio::test]
async fn certificates_of_fetched_blocks_are_covered() {
    use crate::range_catchup::{AnchorMode, ExtraQc, RangeBlock, RangeCatchup, RangeReply};
    let mut node = asking_member().0;
    node.orch.range_catchup = RangeCatchup::new(Default::default(), AnchorMode::Enforce);
    let peers = [PeerId::random(), PeerId::random()];
    for peer in peers {
        node.orch.note_range_peer_status(peer, 50);
    }
    assert!(node.orch.range_catchup.is_active());
    node.orch.drive_range_catchup().await;
    let first = RangeBlock {
        number: 1,
        hash: block_of(39),
        parent: node.orch.head_block_hash,
        view: 39,
        qc: ExtraQc::Absent,
        rlp: Vec::new(),
    };
    let qc = n42_network::h2_bridge::quorum_certificate_to_h2(&vote_qc(39)).unwrap();
    let second = RangeBlock {
        number: 2,
        hash: B256::repeat_byte(0x99),
        parent: first.hash,
        view: 40,
        qc: ExtraQc::Present(qc),
        rlp: Vec::new(),
    };
    // One of the two was asked for the first blocks.
    for peer in peers {
        let reply = RangeReply::Blocks(vec![Ok(first.clone()), Ok(second.clone())]);
        node.orch.on_range_reply_decoded(peer, 1, reply).await;
    }
    assert_eq!(end(node), 40, "by range");

    let peer = peers[0];
    for (request, floor) in [("open", 51), ("over", 51), ("too large", COMMIT + 1)] {
        let mut node = asking_member().0;
        if request != "over" {
            node.orch.sync_request_range = Some((30, 60));
            node.orch.sync_requested_peers.insert(peer);
        }
        let block = n42_network::SyncBlock {
            view: 50,
            block_hash: block_of(50),
            commit_qc: commit_qc_for(50, block_of(50)),
            payload: vec![1, 2, 3],
            validator_changes: None,
        };
        let mut false_one = block.clone();
        false_one.commit_qc.view = 55;
        let mut blocks = vec![block, false_one];
        if request == "too large" {
            blocks = vec![blocks[0].clone(); 129];
        }
        let response = n42_network::BlockSyncResponse {
            blocks,
            peer_committed_view: 50,
            execution_lineage: Vec::new(),
        };
        node.orch.handle_sync_response(peer, response).await;
        assert_eq!(end(node), floor, "by sync, request {request}");
    }
}
