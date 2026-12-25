//! Runs the checks of [`crate::message_checks`] in the network service: a
//! consensus message of gossip or of a direct stream waits in its deliverer's
//! queue, is checked on a worker thread, and only then gets its gossip verdict
//! and goes up to the engine.

use super::arrivals::Arrival;
use super::*;
use crate::message_checks::{
    Admit, After, Before, Budget, Checked, Counted, Engine, EngineMarks, Far, MessageVerifier,
    PeerQueues, QueueCaps, Road, claimed_signer, leads_to, void_view,
};

/// Checks that run at the same time, those of blocks included.
pub(super) const WORKERS: usize = 4;

type Check = Box<dyn FnOnce() + Send>;

/// The threads of the checks of messages and blocks. Nothing else runs on
/// them, so a check waits for other checks only.
pub(super) struct CheckThreads(std::sync::mpsc::Sender<Check>);

impl CheckThreads {
    /// As many threads as checks run at the same time.
    pub(super) fn new() -> Self {
        let (checks, next) = std::sync::mpsc::channel::<Check>();
        let next = Arc::new(std::sync::Mutex::new(next));
        for at in 0..WORKERS {
            let next = Arc::clone(&next);
            let work = move || {
                loop {
                    let check = next.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    // The service is gone.
                    let Ok(check) = check else { return };
                    // A panic must not end the thread.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check));
                }
            };
            let thread = std::thread::Builder::new().name(format!("n42-check-{at}"));
            thread.spawn(work).expect("a thread for the checks");
        }
        Self(checks)
    }

    pub(super) fn run(&self, check: impl FnOnce() + Send + 'static) {
        let _ = self.0.send(Box::new(check));
    }
}

/// Failed checks a peer may deliver at once, and per second after that.
const FAILED_BURST: u32 = 32;
const FAILED_PER_SECOND: f64 = 3.2;
/// How often the loop of the service turns at least.
pub(super) const WAKE_EVERY: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub(super) struct Item {
    envelope: H2V4Envelope,
    road: Road,
    /// The gossip message a verdict is owed for.
    owed: Option<gossipsub::MessageId>,
    /// Of a view already left: handed up, never passed on.
    stale: bool,
    /// The sender's signature was checked, the certificates were not.
    sender_checked: bool,
    /// Of a `/rpc/consensus_msg/1` request.
    request: Option<Request>,
    arrived: Instant,
    /// This node's own key signed it, as its check found.
    own: bool,
    /// It names this node's key while the engine abstains, and the check of the signature
    /// broke off: nobody knows whether this node signed it.
    own_unknown: bool,
    arrival: Arrival,
}

/// Messages that name this node's key and were refused unread, from one peer.
#[derive(Debug)]
struct OwnRefused {
    count: u64,
    since: Instant,
    /// Gossip of the peer is refused too, and nobody sees how much.
    gossip: bool,
    logged: Option<Instant>,
}

/// Peers with an [`OwnRefused`] of their own.
const OWN_REFUSED_PEERS: usize = 1024;

impl Item {
    /// The road as far as passing on goes: a message of a view already left
    /// goes no further, so nothing is noted as passed on.
    const fn way(&self) -> Road {
        if self.stale { Road::Direct } else { self.road }
    }
}

/// A Timeout that came by request.
#[derive(Debug)]
pub(super) struct Request {
    /// The key of its signer in the committee of its view.
    signer: [u8; 48],
    /// Where the answer goes, until it is given.
    channel: Option<libp2p::request_response::ResponseChannel<u8>>,
}

pub(super) type Work = (PeerId, bool, Item);

/// What a worker found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Found {
    /// The check broke off.
    Panicked,
    All(Checked),
    /// The view is beyond the engine's window, but the certificates may lead
    /// an engine that abstains further than all it was shown: checked too.
    Far(Checked),
    /// The sender's signature holds; the view is beyond the engine's window
    /// and the certificates were NOT checked.
    FarSender,
}

pub(super) struct MessageChecks {
    verifier: Arc<dyn MessageVerifier>,
    marks: Arc<EngineMarks>,
    /// Peer ids of the configured members. Empty: no list, and every peer is
    /// treated as a member (slowed, never cut).
    members: HashSet<PeerId>,
    queues: PeerQueues<Item>,
    counted: Counted,
    budget: Budget,
    far: Far<Work>,
    cut: HashSet<PeerId>,
    pub(super) running: usize,
    done_tx: mpsc::UnboundedSender<(Work, Found)>,
    done_rx: mpsc::UnboundedReceiver<(Work, Found)>,
    ticked: Instant,
    pause_logged: HashMap<PeerId, Instant>,
    /// When a failed check of a listed member was last logged.
    charge_logged: HashMap<PeerId, Instant>,
    /// Members that connected while they were paused.
    connected_paused: HashSet<PeerId>,
    /// The highest views of messages with this node's own signature that were shown to the
    /// engine; those of NewViews are the second here and below ([`own_views`]).
    own_shown: [u64; 2],
    /// The highest such views that found no room yet, with the first arrival that did not:
    /// no ticket from then on is answered before it is shown.
    own_unsent: Option<([u64; 2], Arrival)>,
    /// Another block than the engine signed for, by its own key: the first one, until it is
    /// shown. One is enough.
    own_other: Option<(n42_consensus::OwnSigned, Arrival)>,
    own_other_shown: bool,
    own_refused: HashMap<PeerId, OwnRefused>,
    /// The highest view that a checked certificate handed up leads to, while
    /// the engine abstains.
    cert_shown: u64,
}

/// The view of `message`, in the place of its class: a NewView, or any other kind.
fn own_views(message: &H2Message) -> [u64; 2] {
    let view = crate::gossipsub::profile1::h2_message_view(message);
    match message {
        H2Message::NewView(_) => [0, view],
        _ => [view, 0],
    }
}

fn higher(a: [u64; 2], b: [u64; 2]) -> [u64; 2] {
    [a[0].max(b[0]), a[1].max(b[1])]
}

fn any_above(views: [u64; 2], base: [u64; 2]) -> bool {
    views[0] > base[0] || views[1] > base[1]
}

/// The next finished check; never ends when there are none.
pub(super) async fn finished(checks: &mut Option<MessageChecks>) -> (Work, Found) {
    if let Some(checks) = checks
        && let Some(done) = checks.done_rx.recv().await
    {
        return done;
    }
    std::future::pending().await
}

impl NetworkService {
    /// Turns the checks on (Profile 1 with an H2-v4 identity only). `members`
    /// are the peer ids of the configured members.
    pub fn check_messages(
        &mut self,
        verifier: Arc<dyn MessageVerifier>,
        marks: Arc<EngineMarks>,
        members: impl IntoIterator<Item = PeerId>,
        caps: QueueCaps,
    ) -> eyre::Result<()> {
        if self.profile1.is_none() || self.h2_v4_identity.is_none() {
            return Err(eyre::eyre!(
                "message checks are for a Profile-1 node with an H2-v4 identity"
            ));
        }
        let me = *self.swarm.local_peer_id();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        self.message_checks = Some(MessageChecks {
            verifier,
            marks,
            members: members.into_iter().filter(|peer| *peer != me).collect(),
            queues: PeerQueues::new(caps),
            counted: Counted::default(),
            budget: Budget::new(FAILED_BURST, FAILED_PER_SECOND),
            far: Far::default(),
            cut: HashSet::new(),
            running: 0,
            done_tx,
            done_rx,
            ticked: Instant::now(),
            pause_logged: HashMap::new(),
            charge_logged: HashMap::new(),
            connected_paused: HashSet::new(),
            own_shown: [0; 2],
            own_unsent: None,
            own_other: None,
            own_other_shown: false,
            own_refused: HashMap::new(),
            cert_shown: 0,
        });
        self.keep_unsent = true;
        Ok(())
    }

    /// Takes a consensus message of gossip for the checks; gives any other
    /// event back.
    pub(super) fn queue_gossip_check(
        &mut self,
        peer: PeerId,
        id: &gossipsub::MessageId,
        stale: bool,
        event: NetworkEvent,
    ) -> Option<NetworkEvent> {
        let void = match &event {
            NetworkEvent::H2V4Message { envelope, .. } => void_view(&envelope.message),
            NetworkEvent::Gov5H2Message { message, .. } => void_view(message),
            _ => None,
        };
        if let Some(view) = void {
            n42_consensus::void_views::note_refused(view, &peer);
            let verdict = gossipsub::MessageAcceptance::Ignore;
            self.report_gossip(peer, id, "h2_void".to_owned(), verdict, None);
            return None;
        }
        let (Some(_), Some(identity)) = (&self.message_checks, self.h2_v4_identity) else {
            return Some(event);
        };
        let (envelope, road) = match event {
            NetworkEvent::H2V4Message { envelope, .. } => (*envelope, Road::H2V4Topic),
            NetworkEvent::Gov5H2Message { message, .. } => {
                (wrapped(identity, *message), Road::Gov5Topic)
            }
            other => return Some(other),
        };
        self.queue_check(peer, envelope, road, Some(id.clone()), stale, None);
        None
    }

    /// Takes a Timeout of a `/rpc/consensus_msg/1` request for the checks;
    /// gives the channel back when there is no room for it.
    pub(super) fn queue_request_check(
        &mut self,
        peer: PeerId,
        envelope: H2V4Envelope,
        signer: [u8; 48],
        channel: libp2p::request_response::ResponseChannel<u8>,
    ) -> Result<(), libp2p::request_response::ResponseChannel<u8>> {
        if let Some(view) = void_view(&envelope.message) {
            n42_consensus::void_views::note_refused(view, &peer);
            return Err(channel);
        }
        if !self.has_room(&peer) {
            self.note_own_refused(peer, Some(&envelope.message));
            return Err(channel);
        }
        let request = Request {
            signer,
            channel: Some(channel),
        };
        self.queue_check(peer, envelope, Road::Request, None, false, Some(request));
        Ok(())
    }

    /// Whether one more message of a direct stream fits. Nothing notes such a
    /// message as seen, so one more than fits is refused before the queue: the
    /// pause of a member acts on gossip alone.
    fn has_room(&self, peer: &PeerId) -> bool {
        self.message_checks.as_ref().is_some_and(|checks| {
            let caps = checks.queues.caps();
            let cap = if checks.is_member(peer) {
                caps.member
            } else {
                caps.stranger
            };
            !checks.cut.contains(peer) && checks.queues.waiting(peer) < cap
        })
    }

    /// Takes a consensus message of a direct stream for the checks; gives it
    /// back when there are none.
    pub(super) fn queue_direct_check(
        &mut self,
        peer: PeerId,
        message: H2Message,
    ) -> Option<H2Message> {
        if let Some(view) = void_view(&message) {
            n42_consensus::void_views::note_refused(view, &peer);
            return None;
        }
        let (Some(_), Some(identity)) = (&self.message_checks, self.h2_v4_identity) else {
            return Some(message);
        };
        if !self.has_room(&peer) {
            self.note_own_refused(peer, Some(&message));
            metrics::counter!("n42_message_checks_direct_refused_total").increment(1);
            return None;
        }
        self.queue_check(
            peer,
            wrapped(identity, message),
            Road::Direct,
            None,
            false,
            None,
        );
        None
    }

    fn queue_check(
        &mut self,
        peer: PeerId,
        envelope: H2V4Envelope,
        road: Road,
        owed: Option<gossipsub::MessageId>,
        stale: bool,
        request: Option<Request>,
    ) {
        let Some(checks) = self.message_checks.as_mut() else {
            return;
        };
        let member = checks.is_member(&peer);
        // They count towards the places of the peer, and a false one is charged to it.
        let urgent = checks.shows_own_view(&envelope.message);
        let item = Item {
            envelope,
            road,
            owed,
            stale,
            sender_checked: false,
            request,
            arrived: Instant::now(),
            own: false,
            own_unknown: false,
            arrival: self.arrivals.arrival(),
        };
        match checks.queues.push(peer, member, item, urgent) {
            Admit::Queued => {}
            Admit::Cut => self.cut_peer(peer, "queue"),
            Admit::Pause => self.pause_member(peer),
        }
        self.run_checks();
    }

    /// The last resort against a member whose queue is full: its messages are
    /// refused before gossip notes them, and reach this node through others. Not
    /// those above 1,024 bytes: gossip has told the others by then (IDONTWANT)
    /// that a copy is here.
    fn pause_member(&mut self, peer: PeerId) {
        metrics::counter!("n42_message_checks_member_paused_total").increment(1);
        let now = Instant::now();
        if let Some(checks) = self.message_checks.as_mut()
            && checks
                .pause_logged
                .get(&peer)
                .is_none_or(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            checks.pause_logged.insert(peer, now);
            tracing::error!(target: "n42::net::checks", %peer,
                "ALARM: a configured member sends more consensus messages than can be checked; its gossip is refused until half of them are done (at most one line a minute)");
        }
        self.note_own_refused(peer, None);
        self.swarm.behaviour_mut().gossipsub.blacklist_peer(&peer);
    }

    /// Notes for the log that a message that names this node's key was refused unread while
    /// the engine abstains, or (`None`) that all gossip of `peer` is refused. Nothing notes
    /// such a message as seen: another copy, or a repeat, still comes in.
    fn note_own_refused(&mut self, peer: PeerId, message: Option<&H2Message>) {
        let Some(checks) = self.message_checks.as_mut() else {
            return;
        };
        let Some(me) = checks.marks.abstaining() else {
            return;
        };
        if message.is_some_and(|message| claimed_signer(message) != Some(me))
            || (checks.own_refused.len() >= OWN_REFUSED_PEERS
                && !checks.own_refused.contains_key(&peer))
        {
            return;
        }
        let now = Instant::now();
        let of_peer = checks.own_refused.entry(peer).or_insert(OwnRefused {
            count: 0,
            since: now,
            gossip: false,
            logged: None,
        });
        match message {
            Some(_) => of_peer.count += 1,
            None => of_peer.gossip = true,
        }
        checks.log_own_refused(now);
    }

    /// Refuses a stranger for good. What it left in its queue is still served.
    fn cut_peer(&mut self, peer: PeerId, reason: &'static str) {
        let Some(checks) = self.message_checks.as_mut() else {
            return;
        };
        if checks.cut.len() >= 4096 {
            // The blacklist of gossipsub keeps them; this set only saves work.
            checks.cut.clear();
        }
        if !checks.cut.insert(peer) {
            return;
        }
        metrics::counter!("n42_message_checks_peer_cut_total", "reason" => reason).increment(1);
        tracing::warn!(target: "n42::net::checks", %peer, reason,
            "peer that is no configured member refused and disconnected");
        self.swarm.behaviour_mut().gossipsub.blacklist_peer(&peer);
        let _ = self.swarm.disconnect_peer_id(peer);
    }

    /// Starts checks up to [`WORKERS`]; answers at once what needs none.
    fn run_checks(&mut self) {
        loop {
            let now = Instant::now();
            let blocks = self.block_checks.as_ref().map_or(0, |b| b.running());
            let Some(checks) = self.message_checks.as_mut() else {
                return;
            };
            if checks.running + blocks >= WORKERS {
                break;
            }
            let budget = &checks.budget;
            if let Some(work) = checks.far.next(now) {
                checks.start(work, &self.check_threads);
                continue;
            }
            let Some((peer, member, item)) = checks.queues.pop(|peer| budget.spent(peer, now))
            else {
                break;
            };
            let resumed = checks.queues.resumed();
            let engine = checks.engine();
            // Only the H2-v4 envelope has this field, and no vote's signature
            // covers it: refused before anything is noted of the message.
            let message = &item.envelope.message;
            let shows = checks.shows_own_view(message) || checks.may_show_more(message);
            let before = (item.envelope.changes_hash == B256::ZERO).then(|| match shows {
                true => Before::Check,
                false => checks
                    .counted
                    .before(&item.envelope.message, item.way(), engine, now),
            });
            match before {
                None => self.refuse(
                    (peer, member, item),
                    Checked::BadCertificate,
                    "changes_hash",
                ),
                Some(Before::Known(after)) => {
                    let mut work = (peer, member, item);
                    self.answer_good(&mut work, after.pass_on);
                    if after.hand_up {
                        metrics::counter!("n42_message_checks_handed_up_again_total").increment(1);
                    }
                    self.use_good(work, after);
                }
                Some(Before::Check) => checks.start((peer, member, item), &self.check_threads),
            }
            for peer in resumed {
                self.swarm
                    .behaviour_mut()
                    .gossipsub
                    .remove_blacklisted_peer(&peer);
                // gossipsub told nothing of our topics to a peer that connected
                // while it was refused, and does not do it later.
                if let Some(checks) = self.message_checks.as_mut()
                    && checks.connected_paused.remove(&peer)
                {
                    metrics::counter!("n42_message_checks_connected_anew_total").increment(1);
                    let _ = self.swarm.disconnect_peer_id(peer);
                }
            }
        }
        if let Some(checks) = &self.message_checks {
            metrics::gauge!("n42_message_checks_waiting").set(checks.queues.len() as f64);
            metrics::gauge!("n42_message_checks_paused").set(checks.queues.paused() as f64);
        }
    }

    /// A peer connected.
    pub(super) fn note_connected(&mut self, peer: PeerId) {
        if let Some(checks) = self.message_checks.as_mut()
            && checks.queues.is_paused(&peer)
        {
            checks.connected_paused.insert(peer);
        }
    }

    /// What must not wait for the swarm to fall silent: finished checks and
    /// the work of the clock. Called in every turn of the service's loop.
    pub(super) fn keep_checks_going(&mut self) {
        while let Some((work, found)) = self
            .message_checks
            .as_mut()
            .and_then(|checks| checks.done_rx.try_recv().ok())
        {
            self.finish_check(work, found);
        }
        let now = Instant::now();
        if let Some(checks) = self.message_checks.as_mut()
            && now.duration_since(checks.ticked) >= WAKE_EVERY
        {
            checks.ticked = now;
            checks.counted.prune(checks.marks.view());
            checks.log_own_refused(now);
        }
        self.show_unsent_own_views();
        // Blocks first: they leave workers to the messages, not the other way.
        self.keep_blocks_going();
        self.run_checks();
    }

    pub(super) fn finish_check(&mut self, mut work: Work, found: Found) {
        use gossipsub::MessageAcceptance::Ignore;
        let now = Instant::now();
        let Some(checks) = self.message_checks.as_mut() else {
            return;
        };
        checks.running -= 1;
        self.show_own_view(&work.2);
        let checked = match found {
            Found::All(checked) => checked,
            Found::Panicked => {
                match work.2.own_unknown {
                    true => work.2.arrival.own_not_checked(),
                    false => work.2.arrival.not_checked(),
                }
                Checked::BadCertificate
            }
            Found::Far(checked) => {
                self.answer(&mut work, Ignore);
                work.2.owed = None;
                work.2.sender_checked = true;
                checked
            }
            Found::FarSender => return self.keep_far(work),
        };
        let Some(checks) = self.message_checks.as_mut() else {
            return;
        };
        metrics::counter!("n42_message_checks_total", "result" => checked.label()).increment(1);
        let message = &work.2.envelope.message;
        if work.2.sender_checked
            && let Some(signer) = claimed_signer(message)
        {
            let view = crate::gossipsub::profile1::h2_message_view(message);
            checks
                .far
                .finished(signer, view, checked == Checked::Good, now);
        }
        match checked {
            Checked::Good if work.2.sender_checked => self.hand_up(work, true),
            Checked::Good => {
                let more = checks.may_show_more(message);
                let mut after = checks
                    .counted
                    .after(message, work.2.way(), checks.engine(), now);
                after.hand_up |= more;
                self.answer_good(&mut work, after.pass_on);
                self.use_good(work, after);
            }
            Checked::BadSender | Checked::BadCertificate => {
                self.refuse(work, checked, checked.label())
            }
            Checked::NotYet => {
                // The set of the view is not known (never on a fixed
                // membership): the engine buffers it or lets it go, and
                // nothing is passed on. A Timeout of a request would go up as
                // one whose signature was checked: not accepted now.
                if let Some(request) = work.2.request.as_mut() {
                    if let Some(channel) = request.channel.take() {
                        let code = self.consensus_msg_receiver.busy();
                        self.answer_consensus_msg(work.0, channel, code, "checked");
                    }
                    work.2.arrival.not_checked();
                    return;
                }
                self.answer(&mut work, Ignore);
                self.hand_up(work, false);
            }
        }
    }

    /// A message that failed: charged to the peer that delivered it.
    fn refuse(&mut self, mut work: Work, checked: Checked, reason: &'static str) {
        let Some(checks) = self.message_checks.as_mut() else {
            return;
        };
        let (peer, member) = (work.0, work.1);
        let signer = claimed_signer(&work.2.envelope.message);
        let now = Instant::now();
        checks.budget.fail(peer, now);
        let spent = checks.budget.spent(&peer, now);
        checks.note_charge(peer, reason, now);
        // Beside a right signature a false certificate is refused without
        // Reject. A PrepareQC and a Decide are nothing but their certificate.
        let verdict = if checked == Checked::BadCertificate && signer.is_some() {
            gossipsub::MessageAcceptance::Ignore
        } else {
            gossipsub::MessageAcceptance::Reject
        };
        tracing::debug!(target: "n42::net::checks", %peer, member, ?checked, ?signer,
            "consensus message not used");
        self.answer(&mut work, verdict);
        if spent && !member {
            self.cut_peer(peer, "failed checks");
        }
    }

    /// A true message of a view the engine is far below: its certificate may
    /// still move the view, but it is checked at most once a second for each
    /// signer, and the message is not passed on.
    fn keep_far(&mut self, mut work: Work) {
        self.answer(&mut work, gossipsub::MessageAcceptance::Ignore);
        let (peer, member, mut item) = work;
        item.owed = None;
        item.sender_checked = true;
        let message = &item.envelope.message;
        let view = crate::gossipsub::profile1::h2_message_view(message);
        // A vote has no certificate and moves no view: the engine would drop it.
        let vote = matches!(message, H2Message::Vote(_) | H2Message::CommitVote(_));
        // For an engine that abstains its certificates show nothing new.
        let abstaining = self
            .message_checks
            .as_ref()
            .is_some_and(|checks| checks.marks.abstaining().is_some());
        if let (Some(checks), Some(signer)) =
            (self.message_checks.as_mut(), claimed_signer(message))
            && (vote
                || abstaining
                || checks
                    .far
                    .wait(signer, peer, view, (peer, member, item))
                    .is_some())
        {
            metrics::counter!("n42_message_checks_far_dropped_total").increment(1);
        }
    }

    /// Says a good message again by request and hands it up, as `after` has it;
    /// a repeat that differs from the copy known here gives way to that one.
    fn use_good(&mut self, mut work: Work, after: After) {
        if !after.pass_on_again && !after.hand_up {
            return;
        }
        let message = &mut work.2.envelope.message;
        let mut has_it = Some(work.0);
        if let Some(checks) = &self.message_checks
            && let Some(better) = checks.counted.better(message)
        {
            *message = better;
            // Whoever sent the lower copy may not know this one.
            has_it = None;
        }
        if after.pass_on_again {
            self.pass_on_again(&work, has_it);
        }
        if after.hand_up {
            self.hand_up(work, true);
        }
    }

    /// Shows the engine a view of this node's own signature.
    /// The message itself may be refused, dropped or known already.
    fn show_own_view(&mut self, item: &Item) {
        let message = &item.envelope.message;
        if item.own
            && let Some(checks) = self.message_checks.as_mut()
            && !checks.own_other_shown
            && checks.own_other.is_none()
            && let Some(other) = checks.marks.own_other_block(message)
        {
            checks.own_other = Some((other, item.arrival.same()));
            self.show_unsent_own_views();
        }
        if !item.own
            || !self
                .message_checks
                .as_ref()
                .is_some_and(|checks| checks.shows_own_view(message))
        {
            return;
        }
        // One for another block may lie below the views that were shown: that is harmless.
        let views = own_views(message);
        if let Some(checks) = self.message_checks.as_mut() {
            match &mut checks.own_unsent {
                Some((unsent, _)) => *unsent = higher(*unsent, views),
                empty => *empty = Some((views, item.arrival.same())),
            }
        }
        self.show_unsent_own_views();
    }

    /// Shows the engine what found no room before. Called in every turn.
    fn show_unsent_own_views(&mut self) {
        if let Some(checks) = self.message_checks.as_ref()
            && let Some((other, _)) = &checks.own_other
        {
            let event = NetworkEvent::OwnOtherBlock(Box::new(other.clone()));
            if self.try_emit(event, true) == Backlogged::Kept
                && let Some(checks) = self.message_checks.as_mut()
            {
                checks.own_other = None;
                checks.own_other_shown = true;
            }
        }
        let Some(checks) = self.message_checks.as_mut() else {
            return;
        };
        let Some((views, _)) = &checks.own_unsent else {
            return;
        };
        let views = *views;
        // The engine may have signed it itself by now, or signs no more at all.
        if checks
            .marks
            .own()
            .is_none_or(|(_, base)| !any_above(views, base))
        {
            checks.own_unsent = None;
            return;
        }
        let shown = self.try_emit(
            NetworkEvent::OwnSignedView {
                view: views[0],
                new_view: views[1],
            },
            true,
        );
        if shown == Backlogged::Kept
            && let Some(checks) = self.message_checks.as_mut()
        {
            checks.own_shown = higher(checks.own_shown, views);
            checks.own_unsent = None;
        }
    }

    /// Hands a message up; `checked` when its certificates were found good. One
    /// that shows an abstaining engine more than all before is charged to no
    /// peer's places.
    fn hand_up(&mut self, (source, _, item): Work, checked: bool) {
        let arrival = item.arrival;
        let leads_to = leads_to(&item.envelope.message);
        let more = self
            .message_checks
            .as_ref()
            .is_some_and(|checks| checks.may_show_more(&item.envelope.message));
        let event = if let Some(request) = item.request {
            NetworkEvent::ConsensusMsgTimeout {
                source,
                envelope: Box::new(item.envelope),
                verified_key: request.signer,
            }
        } else if item.road == Road::H2V4Topic {
            NetworkEvent::H2V4Message {
                source,
                envelope: Box::new(item.envelope),
            }
        } else {
            NetworkEvent::Gov5H2Message {
                source,
                message: Box::new(item.envelope.message),
            }
        };
        match (self.try_emit(event, more), &mut self.message_checks) {
            (Backlogged::Kept, Some(checks)) if more && checked => checks.cert_shown = leads_to,
            (Backlogged::Dropped | Backlogged::Lost, _) if more => arrival.not_checked(),
            _ => {}
        }
    }

    /// Sends a repeated Timeout of another member to every peer that serves
    /// `/rpc/consensus_msg/1`, but not to the one that has it. What goes on is
    /// what was checked: the HighTC, which nobody signed, stays behind.
    fn pass_on_again(&mut self, (_, _, item): &Work, has_it: Option<PeerId>) {
        let mut envelope = item.envelope.clone();
        let H2Message::Timeout(timeout) = &mut envelope.message else {
            return;
        };
        if self.my_validator_index == Some(timeout.sender) {
            return;
        }
        timeout.high_tc = Default::default();
        metrics::counter!("n42_message_checks_passed_on_again_total").increment(1);
        self.send_consensus_msg(envelope, has_it);
    }

    /// Answers for a message whose checks all held. What gossip could not pass
    /// on any more counts as not passed on: the next copy goes.
    fn answer_good(&mut self, work: &mut Work, pass_on: bool) {
        let verdict = if pass_on {
            gossipsub::MessageAcceptance::Accept
        } else {
            gossipsub::MessageAcceptance::Ignore
        };
        if !self.answer(work, verdict)
            && pass_on
            && let Some(checks) = self.message_checks.as_mut()
        {
            checks
                .counted
                .not_passed_on(&work.2.envelope.message, work.2.way());
        }
    }

    /// Gives gossip the verdict owed for a message, or the peer that asked its
    /// answer: 1 for what gossip rejects, 0 for the rest. Returns whether gossip
    /// passed it on.
    fn answer(&mut self, work: &mut Work, verdict: gossipsub::MessageAcceptance) -> bool {
        let (peer, _, item) = work;
        metrics::histogram!("n42_message_checks_wait_ms")
            .record(item.arrived.elapsed().as_secs_f64() * 1000.0);
        if let Some(channel) = item.request.as_mut().and_then(|r| r.channel.take()) {
            let taken = verdict != gossipsub::MessageAcceptance::Reject;
            let code = self.consensus_msg_receiver.finish(taken);
            self.answer_consensus_msg(*peer, channel, code, "checked");
        }
        let Some(id) = &item.owed else {
            return false;
        };
        self.gossip_validation.record(verdict);
        let label = match verdict {
            gossipsub::MessageAcceptance::Accept => "accept",
            gossipsub::MessageAcceptance::Reject => "reject",
            gossipsub::MessageAcceptance::Ignore => "ignore",
        };
        metrics::counter!("n42_profile1_gossip_validation_total",
            "verdict" => label, "topic" => "h2_checked")
        .increment(1);
        let accepted = verdict == gossipsub::MessageAcceptance::Accept;
        let in_time = self
            .swarm
            .behaviour_mut()
            .gossipsub
            .report_message_validation_result(id, peer, verdict);
        if accepted && !in_time {
            // Out of gossip's cache: this node uses it, but does not pass it on.
            metrics::counter!("n42_message_checks_late_verdict_total").increment(1);
        }
        accepted && in_time
    }
}

impl MessageChecks {
    pub(super) fn is_member(&self, peer: &PeerId) -> bool {
        self.members.is_empty() || self.is_listed(peer)
    }

    /// Whether `peer` is in the list of the members, which may be empty.
    pub(super) fn is_listed(&self, peer: &PeerId) -> bool {
        self.members.contains(peer)
    }

    /// Counts a charged check, whatever its kind. Only a listed member is named:
    /// the number of labels is bounded by the list.
    fn note_charge(&mut self, peer: PeerId, reason: &'static str, now: Instant) {
        if !self.members.contains(&peer) {
            metrics::counter!("n42_message_checks_charged_total",
                "peer" => "unlisted", "reason" => reason)
            .increment(1);
            return;
        }
        metrics::counter!("n42_message_checks_charged_total",
            "peer" => peer.to_string(), "reason" => reason)
        .increment(1);
        if self
            .charge_logged
            .get(&peer)
            .is_none_or(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            self.charge_logged.insert(peer, now);
            tracing::warn!(target: "n42::net::checks", %peer, reason,
                "a consensus message delivered by a configured member failed its check; the member that delivers it need not have made it (at most one line a minute for each)");
        }
    }

    /// One line a minute for each peer.
    fn log_own_refused(&mut self, now: Instant) {
        if self.marks.abstaining().is_none() {
            self.own_refused.clear();
            return;
        }
        for (peer, refused) in &mut self.own_refused {
            let early = refused
                .logged
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(60));
            if early || (refused.count == 0 && !refused.gossip) {
                continue;
            }
            tracing::warn!(target: "n42::net::checks", %peer, count = refused.count,
                more_by_gossip = refused.gossip,
                since_seconds = now.duration_since(refused.since).as_secs(),
                "messages that name this node's own key were refused unread: their peer has too many waiting; copies from others still come in (at most one line a minute for each peer)");
            *refused = OwnRefused {
                count: 0,
                since: now,
                gossip: self.queues.is_paused(peer),
                logged: Some(now),
            };
        }
    }

    /// Whether `message` claims this node's own signature in a view higher than
    /// any shown to the engine, which wants to know, or for another block than its own.
    fn shows_own_view(&self, message: &H2Message) -> bool {
        if !self.own_other_shown && self.marks.own_other_block(message).is_some() {
            return true;
        }
        let signer = claimed_signer(message);
        self.marks.own().is_some_and(|(own, base)| {
            signer == Some(own) && any_above(own_views(message), higher(self.own_shown, base))
        })
    }

    /// Whether the certificates of `message` lead further, if they hold, than all
    /// that was shown to the engine, which abstains.
    fn may_show_more(&self, message: &H2Message) -> bool {
        self.marks.abstaining().is_some()
            && leads_to(message) > self.cert_shown.max(self.marks.view())
    }

    #[cfg(test)]
    pub(super) fn own_refused_count(&self, peer: &PeerId) -> Option<u64> {
        self.own_refused.get(peer).map(|refused| refused.count)
    }

    #[cfg(test)]
    pub(super) fn marks(&self) -> Arc<EngineMarks> {
        self.marks.clone()
    }

    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        self.queues.len()
    }

    /// Messages that wait before the others.
    #[cfg(test)]
    pub(super) fn waiting_own(&self) -> usize {
        self.queues.urgent()
    }

    pub(super) fn engine(&self) -> Engine {
        Engine {
            view: self.marks.view(),
            lock: self.marks.lock(),
        }
    }

    fn start(&mut self, mut work: Work, threads: &CheckThreads) {
        self.running += 1;
        let (verifier, done) = (self.verifier.clone(), self.done_tx.clone());
        let engine_view = self.marks.view();
        let own = self.marks.own().map(|(own, _)| own);
        let more = self.may_show_more(&work.2.envelope.message);
        threads.run(move || {
            let item = &work.2;
            let message = &item.envelope.message;
            let names_own = own.is_some() && claimed_signer(message) == own;
            let far = claimed_signer(message).is_some()
                && crate::gossipsub::profile1::h2_message_view(message)
                    > engine_view.saturating_add(n42_consensus::FUTURE_VIEW_WINDOW);
            // The signature is a run of its own: when the certificates' check breaks off, it
            // is known who signed. A message that may be this node's own gets a second try.
            let signed = || match item.sender_checked {
                true => Checked::Good,
                false => verifier.sender(&item.envelope),
            };
            let certificates = || verifier.certificates(&item.envelope);
            let sender = unbroken(&work.0, &signed)
                .or_else(|| names_own.then(|| unbroken(&work.0, &signed)).flatten());
            let found = match sender {
                None => Found::Panicked,
                Some(Checked::Good) if far && !item.sender_checked && !more => Found::FarSender,
                Some(Checked::Good) => match unbroken(&work.0, &certificates) {
                    None => Found::Panicked,
                    Some(checked) if far && !item.sender_checked => Found::Far(checked),
                    Some(checked) => Found::All(checked),
                },
                Some(other) => Found::All(other),
            };
            work.2.own = names_own && sender == Some(Checked::Good);
            work.2.own_unknown = names_own && sender.is_none();
            let _ = done.send((work, found));
        });
    }
}

/// The outcome of `check`, `None` when it broke off: a panic must not keep the place of
/// the check for ever.
fn unbroken(peer: &PeerId, check: &dyn Fn() -> Checked) -> Option<Checked> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(check))
        .inspect_err(|_| {
            metrics::counter!("n42_message_checks_panicked_total").increment(1);
            tracing::error!(target: "n42::net::checks", %peer,
                "the check of a consensus message panicked");
        })
        .ok()
}

const fn wrapped(identity: H2V4ChainIdentity, message: H2Message) -> H2V4Envelope {
    H2V4Envelope {
        identity,
        changes_hash: B256::ZERO,
        message,
    }
}
