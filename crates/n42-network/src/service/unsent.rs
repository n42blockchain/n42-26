//! Our own consensus messages that gossip gave to nobody are offered again.
//!
//! gossipsub's `publish` fails when no peer is subscribed, or when the send
//! queues of all of them are full. In the second case it has noted the
//! message as sent all the same: the same bytes are refused as a duplicate
//! until its seen time is over. Direct streams are not bound by that. So such
//! a message goes out by the direct streams again and again with growing
//! pauses, and by gossip whenever gossip takes it, until gossip has given it
//! to a peer, its time is over ([`Until`]), or [`KEEP`] has passed.
//!
//! The bytes are the ones signed and journalled before the first try: nothing
//! is signed here, and giving a message up touches no journal.

use super::*;
use crate::message_checks::Engine;

/// How long a message is offered: longer than gossip's seen time (30 s on Profile 1).
const KEEP: Duration = Duration::from_secs(150);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(16);
/// Messages kept; the oldest goes first. A view needs less than ten.
const MOST: usize = 64;

/// How long a message has a use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Until {
    /// A vote for a PrepareQC: until this member holds a certificate of the
    /// view or has left the view.
    Certified,
    /// Another message a member signs: until this member has left the view.
    ViewLeft,
    /// A certificate: until a later view has committed.
    LaterCommit,
}

impl Until {
    pub(super) const fn of(message: &H2Message) -> Self {
        match message {
            H2Message::Vote(_) => Self::Certified,
            H2Message::PrepareQc(_) | H2Message::Decide(_) => Self::LaterCommit,
            _ => Self::ViewLeft,
        }
    }

    /// `engine` is unknown without a verifier.
    fn is_over(self, view: u64, engine: Option<Engine>, committed_view: Option<u64>) -> bool {
        crate::gossipsub::profile1::h2_message_is_stale(view, committed_view)
            || engine.is_some_and(|engine| match self {
                Self::Certified => engine.view > view || engine.lock >= view,
                Self::ViewLeft => engine.view > view,
                Self::LaterCommit => false,
            })
    }
}

#[derive(Debug)]
struct Entry {
    view: u64,
    until: Until,
    topic: gossipsub::IdentTopic,
    data: Vec<u8>,
    /// The bytes for the direct stream, on the copy for the chain's own topic. A
    /// Decide's second copy, for the older topic, carries none.
    direct: Option<Vec<u8>>,
    since: Instant,
    pause: Duration,
    due: Instant,
}

#[derive(Debug, Default)]
pub(super) struct Unsent(VecDeque<Entry>);

impl Unsent {
    fn note(
        &mut self,
        (view, until): (u64, Until),
        topic: gossipsub::IdentTopic,
        data: Vec<u8>,
        direct: Option<Vec<u8>>,
        now: Instant,
    ) {
        if self
            .0
            .iter()
            .any(|entry| entry.topic.hash() == topic.hash() && entry.data == data)
        {
            return;
        }
        if self.0.len() == MOST {
            self.0.pop_front();
            metrics::counter!("n42_unsent_messages_dropped_total").increment(1);
        }
        self.0.push_back(Entry {
            view,
            until,
            topic,
            data,
            direct,
            since: now,
            pause: FIRST_PAUSE,
            due: now + FIRST_PAUSE,
        });
    }

    /// Takes out what is to be offered now; what is given back through
    /// [`Self::again`] stays.
    fn due(
        &mut self,
        engine: Option<Engine>,
        committed_view: Option<u64>,
        now: Instant,
    ) -> Vec<Entry> {
        self.0.retain(|entry| {
            now.duration_since(entry.since) < KEEP
                && !entry.until.is_over(entry.view, engine, committed_view)
        });
        let (due, rest) = std::mem::take(&mut self.0)
            .into_iter()
            .partition::<Vec<_>, _>(|entry| entry.due <= now);
        self.0 = rest.into();
        due
    }

    fn again(&mut self, mut entry: Entry, now: Instant) {
        entry.pause = (entry.pause * 2).min(LONGEST_PAUSE);
        entry.due = now + entry.pause;
        self.0.push_back(entry);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

/// Whether gossip gave the message to no peer at all.
const fn nobody_took(error: &gossipsub::PublishError) -> bool {
    matches!(
        error,
        gossipsub::PublishError::NoPeersSubscribedToTopic
            | gossipsub::PublishError::AllQueuesFull(_)
            // Of ours only while an earlier try found all queues full.
            | gossipsub::PublishError::Duplicate
    )
}

impl NetworkService {
    /// Publishes a consensus message of ours and keeps it when nobody took it.
    pub(super) fn publish_h2(
        &mut self,
        (view, until): (u64, Until),
        topic: gossipsub::IdentTopic,
        data: Vec<u8>,
        direct: Option<Vec<u8>>,
    ) {
        let result = self
            .swarm
            .behaviour_mut()
            .gossipsub
            .publish(topic.clone(), data.clone());
        match result {
            Ok(_) => {}
            // The engine sends the same bytes again: they were taken the
            // first time, or are kept here already.
            Err(gossipsub::PublishError::Duplicate) => {}
            // Without the engine's marks nothing says when its use is over.
            Err(error) if nobody_took(&error) && !self.keep_unsent => {
                tracing::debug!(target: "n42::net", %error, %topic, view, "nobody took a consensus message");
            }
            Err(error) if nobody_took(&error) => {
                metrics::counter!("n42_unsent_messages_total").increment(1);
                tracing::warn!(target: "n42::net", %error, %topic, view, "nobody took a consensus message; it is offered again");
                self.unsent
                    .note((view, until), topic, data, direct, Instant::now());
            }
            Err(error) => {
                tracing::warn!(target: "n42::net", %error, %topic, view, "failed to publish a consensus message");
            }
        }
    }

    pub(super) fn offer_unsent(&mut self, now: Instant) {
        let engine = self.message_checks.as_ref().map(|checks| checks.engine());
        for entry in self.unsent.due(engine, self.profile1_committed_view, now) {
            if let Some(data) = &entry.direct {
                self.send_h2_direct(data);
            }
            let result = self
                .swarm
                .behaviour_mut()
                .gossipsub
                .publish(entry.topic.clone(), entry.data.clone());
            if result.as_ref().is_err_and(nobody_took) {
                self.unsent.again(entry, now);
            }
        }
    }

    /// Sends the bytes to every peer that has the direct stream.
    pub(super) fn send_h2_direct(&mut self, data: &[u8]) -> usize {
        let peers = self.h2_v4_direct_peers(&self.gov5_hotstuff_direct_peers);
        for peer in &peers {
            self.swarm
                .behaviour_mut()
                .gov5_hotstuff_direct
                .send_request(
                    peer,
                    Gov5HotstuffDirectRequest {
                        data: data.to_vec(),
                    },
                );
        }
        peers.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(unsent: &mut Unsent, view: u64, now: Instant) {
        unsent.note(
            (view, Until::LaterCommit),
            h2_v4_topic(),
            vec![view as u8],
            None,
            now,
        );
    }

    #[test]
    fn a_kept_message_is_due_with_growing_pauses_until_its_time_is_over() {
        let (mut unsent, start) = (Unsent::default(), Instant::now());
        note(&mut unsent, 7, start);
        note(&mut unsent, 7, start);
        assert_eq!(unsent.len(), 1, "the same bytes once");
        let mut offered = Vec::new();
        for second in 0..200 {
            let now = start + Duration::from_secs(second);
            for entry in unsent.due(None, None, now) {
                offered.push(second);
                unsent.again(entry, now);
            }
        }
        assert_eq!(offered[..6], [1, 3, 7, 15, 31, 47]);
        assert!(
            offered.iter().any(|at| (60..80).contains(at)),
            "after the seen time"
        );
        assert_eq!(unsent.len(), 0);
    }

    #[test]
    fn a_message_of_a_left_view_is_not_offered_and_the_list_is_bounded() {
        let (mut unsent, start) = (Unsent::default(), Instant::now());
        for view in 0..(MOST as u64 + 5) {
            note(&mut unsent, view, start);
        }
        assert_eq!(unsent.len(), MOST);
        let views: Vec<_> = unsent
            .due(None, Some(66), start + FIRST_PAUSE)
            .iter()
            .map(|entry| entry.view)
            .collect();
        assert_eq!(views, [66, 67, 68]);
    }

    /// A vote ends with its view or a certificate of it, another signed message
    /// with its view, a certificate with a later commit.
    #[test]
    fn a_message_is_offered_only_as_long_as_it_has_a_use() {
        let engine = |view, lock| Some(Engine { view, lock });
        for (until, engine, over) in [
            (Until::Certified, engine(7, 6), false),
            (Until::Certified, engine(7, 7), true),
            (Until::Certified, engine(8, 6), true),
            (Until::ViewLeft, engine(6, 6), false),
            (Until::ViewLeft, engine(7, 7), false),
            (Until::ViewLeft, engine(8, 7), true),
            (Until::LaterCommit, engine(9, 7), false),
            (Until::LaterCommit, None, false),
        ] {
            assert_eq!(
                until.is_over(7, engine, Some(7)),
                over,
                "{until:?} {engine:?}"
            );
            assert!(until.is_over(7, engine, Some(8)));
            let (mut unsent, start) = (Unsent::default(), Instant::now());
            unsent.note((7, until), h2_v4_topic(), vec![7], None, start);
            let due = unsent.due(engine, Some(7), start + FIRST_PAUSE);
            assert_eq!(due.is_empty(), over);
        }
    }

    /// A participant and a connected peer that has the direct stream and, if
    /// `subscribed`, listens on the topic.
    async fn joined(subscribed: bool) -> (NetworkService, Swarm<N42Behaviour>, B256) {
        let genesis = B256::repeat_byte(0x11);
        let build = |index| {
            crate::transport::build_interop_participant_swarm(
                libp2p::identity::Keypair::generate_ed25519(),
                crate::transport::TransportConfig::for_network_size(4),
                index,
                genesis,
            )
            .unwrap()
        };
        let mut peer = build(0);
        if subscribed {
            peer.behaviour_mut()
                .gossipsub
                .subscribe(&gov5_h2_topic(genesis))
                .unwrap();
        }
        let (mut service, ..) =
            NetworkService::new_gov5_h2_participant(build(1), HashMap::new(), false, 94, genesis)
                .unwrap();
        service
            .trust_signed_messages_without_peer_bindings()
            .unwrap();
        peer.listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                tokio::select! {
                    event = peer.select_next_some() => {
                        if let SwarmEvent::NewListenAddr { address, .. } = event {
                            service.swarm.dial(address).unwrap();
                        }
                    }
                    event = service.swarm.select_next_some() => service.handle_swarm_event(event),
                }
                let listens = service
                    .swarm
                    .behaviour()
                    .gossipsub
                    .all_peers()
                    .any(|(_, topics)| topics.contains(&&gov5_h2_topic(genesis).hash()));
                if !service.gov5_hotstuff_direct_peers.is_empty() && listens == subscribed {
                    break;
                }
            }
        })
        .await
        .expect("connected");
        service.keep_unsent = true;
        (service, peer, genesis)
    }

    /// What reaches the peer in `time`: (by direct streams, by gossip).
    async fn received(
        service: &mut NetworkService,
        peer: &mut Swarm<N42Behaviour>,
        wanted: &[u8],
        time: Duration,
    ) -> (usize, usize) {
        let (mut direct, mut gossip) = (0, 0);
        let _ = tokio::time::timeout(time, async {
            loop {
                tokio::select! {
                    event = service.swarm.select_next_some() => service.handle_swarm_event(event),
                    event = peer.select_next_some() => match event {
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gov5HotstuffDirect(
                            libp2p::request_response::Event::Message {
                                message: libp2p::request_response::Message::Request { request, .. },
                                ..
                            },
                        )) if request.data == wanted => direct += 1,
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(
                            gossipsub::Event::Message { message, .. },
                        )) if message.data == wanted => gossip += 1,
                        _ => {}
                    }
                }
            }
        })
        .await;
        (direct, gossip)
    }

    /// All send queues full: gossip has noted the message and gives it to
    /// nobody, now or when it is published again. The direct stream brings it.
    #[tokio::test]
    async fn a_message_that_met_full_queues_is_offered_again_by_the_direct_stream() {
        let (mut service, mut peer, genesis) = joined(true).await;
        // One thread and no await meanwhile, so no connection empties a queue.
        let full = (0..20_000u32).any(|n| {
            matches!(
                service
                    .swarm
                    .behaviour_mut()
                    .gossipsub
                    .publish(gov5_h2_topic(genesis), n.to_le_bytes()),
                Err(gossipsub::PublishError::AllQueuesFull(_))
            )
        });
        assert!(full, "the queues are full");
        let message = b"a vote".to_vec();
        service.publish_h2(
            (9, Until::ViewLeft),
            gov5_h2_topic(genesis),
            message.clone(),
            Some(message.clone()),
        );
        assert_eq!(service.unsent.len(), 1);
        let now = Instant::now();
        service.offer_unsent(now);
        assert_eq!(
            received(&mut service, &mut peer, &message, Duration::from_secs(2)).await,
            (0, 0),
            "nobody took it, and it is not due yet"
        );
        service.offer_unsent(now + FIRST_PAUSE * 2);
        assert_eq!(
            received(&mut service, &mut peer, &message, Duration::from_secs(2)).await,
            (1, 0)
        );
        assert_eq!(service.unsent.len(), 1, "gossip still owes it");
    }

    /// A node without the checks lets such a message go, as it always did.
    #[tokio::test]
    async fn without_the_checks_nothing_is_kept() {
        let (mut service, _peer, genesis) = joined(false).await;
        service.keep_unsent = false;
        let message = b"a vote".to_vec();
        service.publish_h2((9, Until::ViewLeft), gov5_h2_topic(genesis), message, None);
        assert_eq!(service.unsent.len(), 0);
    }

    /// Nobody listened when the message was published; it goes out by gossip
    /// once somebody does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_without_a_listener_is_published_once_there_is_one() {
        let (mut service, mut peer, genesis) = joined(false).await;
        let message = b"a vote".to_vec();
        service.publish_h2(
            (9, Until::ViewLeft),
            gov5_h2_topic(genesis),
            message.clone(),
            None,
        );
        assert_eq!(service.unsent.len(), 1);
        peer.behaviour_mut()
            .gossipsub
            .subscribe(&gov5_h2_topic(genesis))
            .unwrap();
        received(&mut service, &mut peer, &message, Duration::from_secs(2)).await;
        service.offer_unsent(Instant::now() + FIRST_PAUSE);
        assert_eq!(
            received(&mut service, &mut peer, &message, Duration::from_secs(2)).await,
            (0, 1)
        );
        assert_eq!(service.unsent.len(), 0);
    }

    /// A vote goes out on the chain's own topic alone, a Decide on
    /// `/n42/h2/4` too. Nobody listens here, so what is published is kept.
    #[tokio::test]
    async fn only_a_decide_goes_out_on_the_shared_topic_too() {
        let view = 9;
        let block_hash = B256::repeat_byte(9);
        let signature = n42_primitives::BlsSecretKey::key_gen(&[7; 32])
            .unwrap()
            .sign(b"any");
        let messages = [
            H2Message::Vote(crate::h2_wire::H2Vote {
                view,
                block_hash,
                voter: 1,
                signature,
                high_tc: Default::default(),
            }),
            H2Message::Decide(crate::h2_wire::H2Decide {
                view,
                block_hash,
                commit_qc: crate::h2_wire::H2QuorumCertificate {
                    view,
                    block_hash,
                    aggregate_signature: vec![1; 96],
                    signers_bitmap: vec![4, 0, 0x0f],
                },
            }),
        ];
        for (message, shared) in messages.into_iter().zip([false, true]) {
            let (mut service, _peer, genesis_hash) = joined(false).await;
            service.handle_command(NetworkCommand::BroadcastH2V4(H2V4Envelope {
                identity: H2V4ChainIdentity {
                    chain_id: 94,
                    genesis_hash,
                },
                changes_hash: B256::ZERO,
                message,
            }));
            let topics: Vec<_> = service
                .unsent
                .due(None, None, Instant::now() + FIRST_PAUSE)
                .into_iter()
                .map(|entry| entry.topic.hash())
                .collect();
            assert!(topics.contains(&gov5_h2_topic(genesis_hash).hash()));
            assert_eq!(topics.contains(&h2_v4_topic().hash()), shared);
        }
    }
}
