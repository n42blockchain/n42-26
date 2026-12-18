//! PROTOTYPE flood measurement for G1 Option A (proto/gossip-backpressure,
//! not for merge). A TOOL, ignored by default: it prints numbers for the
//! half-page (/data/n42-build/audit-notes/gossip-g1-optionA-rs-26.md) and
//! asserts only the hard properties (every honest copy delivered, nothing
//! dropped by the budget).
//!
//! Five in-process Profile-1 swarms over TCP+yamux on 127.0.0.1:
//!   A (0) floods: `FLOOD_RATE` (default 3500) garbage messages per second,
//!         rejected by every validator; it also relays the honest messages
//!         it receives, so honest copies reach B through the flooder too,
//!         and once a second it publishes its own valid "vote".
//!   B (1) the measured receiver; C (2) and D (3) honest members that
//!         publish a burst of 3n+4 = 25 messages once a second (n = 7);
//!   E (4) is connected to B only, so it sees what B forwards.
//! Links: A-B, A-C, B-C, B-D, C-D, B-E.
//!
//! Budgets (both layers) are read from the environment at swarm build:
//! `N42_GOSSIP_MSG_BUDGET` and `N42_GOSSIP_BACKPRESSURE`; unset = off, which
//! is the baseline run.
//!
//! cargo test -p n42-network --test gossip_backpressure_flood -- --ignored --nocapture

use futures::StreamExt;
use libp2p::{Multiaddr, PeerId, Swarm, gossipsub, swarm::SwarmEvent};
use n42_network::transport::{N42Behaviour, N42BehaviourEvent, TransportConfig};
use std::{
    collections::HashSet,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;

const NODES: usize = 5;
const LINKS: [(usize, usize); 6] = [(0, 1), (0, 2), (1, 2), (1, 3), (2, 3), (1, 4)];
const BURST: u64 = 25; // 3n + 4, n = 7
const SIZE: usize = 330; // about a consensus vote on the wire

const HONEST: u8 = 0;
const GARBAGE: u8 = 1;
const FLOODER_VOTE: u8 = 2;

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

fn payload(kind: u8, sender: u8, seq: u64) -> Vec<u8> {
    let mut data = vec![kind, sender];
    data.extend_from_slice(&seq.to_be_bytes());
    data.extend_from_slice(&now_ns().to_be_bytes());
    data.resize(SIZE, 0x5a);
    data
}

fn parse(data: &[u8]) -> (u8, u8, u64, u64) {
    let seq = u64::from_be_bytes(data[2..10].try_into().unwrap());
    let sent = u64::from_be_bytes(data[10..18].try_into().unwrap());
    (data[0], data[1], seq, sent)
}

type NodeResult = (usize, Seen, Vec<(PeerId, f64)>);

#[derive(Debug, Default)]
struct Seen {
    honest: HashSet<(u8, u64)>,
    honest_latency_ms: Vec<f64>,
    flooder_votes: HashSet<u64>,
    garbage: u64,
    local_over_budget: u64,
    slow_peer_events: u64,
    /// Own messages handed back (only the local over-budget path can do it).
    own_echo: u64,
    /// Honest messages delivered a second time.
    duplicate: u64,
    mesh_peers: usize,
}

fn transport() -> TransportConfig {
    let mut config = TransportConfig::for_network_size(NODES);
    config.profile1_max_block_bytes = Some(64 << 20);
    config
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "manual: prototype flood measurement"]
async fn gossip_backpressure_flood() {
    // The signer index A writes into its garbage: 9 (no member, the relay
    // lane) by default, 0 = its own index (the own-signed lane).
    let garbage_signer: u8 =
        std::env::var("FLOOD_GARBAGE_SIGNER").map_or(9, |v| v.parse().unwrap());
    let old_c = std::env::var("FLOOD_OLD_C").is_ok_and(|v| v == "1");
    let rate: u64 = std::env::var("FLOOD_RATE").map_or(3500, |v| v.parse().unwrap());
    let seconds: u64 = std::env::var("FLOOD_SECONDS").map_or(20, |v| v.parse().unwrap());
    let genesis = alloy_primitives::B256::repeat_byte(0x42);
    // The gov5 H2 consensus topic (rs re-review: not the block topic).
    let topic = n42_network::gossipsub::topics::gov5_h2_topic(genesis);

    let mut swarms: Vec<Swarm<N42Behaviour>> = (0..NODES)
        .map(|i| {
            n42_network::transport::build_interop_participant_swarm(
                libp2p::identity::Keypair::generate_ed25519(),
                transport(),
                i as u32,
                genesis,
            )
            .unwrap()
        })
        .collect();
    let peers: Vec<PeerId> = swarms.iter().map(|s| *s.local_peer_id()).collect();
    let mut addrs: Vec<Multiaddr> = Vec::new();
    // Own-signed lane (ruling 2026-12-17), on with FLOOD_OWN_LANE=<msgs/s>:<burst>:
    // the signer index is byte 1 of the payload (A stamps its own index on
    // its garbage too), the peer -> index map is the node order.
    if let Ok(raw) = std::env::var("FLOOD_OWN_LANE") {
        let (rate, burst) = raw.split_once(':').unwrap();
        let budget = n42_network::gossip_backpressure::Budget {
            bytes_per_sec: rate.parse().unwrap(),
            burst_bytes: burst.parse().unwrap(),
        };
        let index_of: std::collections::HashMap<PeerId, u32> = peers
            .iter()
            .enumerate()
            .map(|(i, p)| (*p, i as u32))
            .collect();
        for swarm in &mut swarms {
            swarm.behaviour_mut().gossipsub.set_own_lane(
                n42_network::gossip_backpressure::OwnLane {
                    // (kind, view = seq, signer = byte 1)
                    signer_of: std::sync::Arc::new(|_, data: &[u8]| {
                        let (kind, sender, seq, _) = parse(data);
                        Some((kind, seq, u32::from(sender)))
                    }),
                    index_of: index_of.clone(),
                    budget,
                },
            );
        }
    }
    for swarm in &mut swarms {
        // rs review B2: the budget applies to the consensus topic only.
        swarm
            .behaviour()
            .gossipsub
            .set_budget_topics([topic.hash()]);
    }
    for swarm in &mut swarms {
        for g2 in n42_network::gossipsub::profile1::g2_topics(genesis, true) {
            swarm.behaviour_mut().gossipsub.subscribe(&g2).unwrap();
        }
        swarm
            .listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .unwrap();
    }
    for swarm in &mut swarms {
        loop {
            if let SwarmEvent::NewListenAddr { address, .. } = swarm.select_next_some().await {
                addrs.push(address);
                break;
            }
        }
    }
    for (a, b) in LINKS {
        swarms[a].dial(addrs[b].clone()).unwrap();
    }

    let warmup = Duration::from_secs(5);
    let run = warmup + Duration::from_secs(seconds) + Duration::from_secs(5);
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<NodeResult>();
    for (index, mut swarm) in swarms.into_iter().enumerate() {
        let topic = topic.clone();
        let done_tx = done_tx.clone();
        let peers = peers.clone();
        tokio::spawn(async move {
            let start = tokio::time::Instant::now();
            let mut seen = Seen::default();
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            let mut ticks: u64 = 0;
            let mut seq: u64 = 0;
            let flood_window =
                |e: Duration| e >= warmup && e < warmup + Duration::from_secs(seconds);
            while start.elapsed() < run {
                tokio::select! {
                    event = swarm.select_next_some() => match event {
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(gossipsub::Event::Message {
                            propagation_source, message_id, message,
                        })) => {
                            let (kind, sender, s, sent) = parse(&message.data);
                            if String::from_utf8_lossy(&message_id.0).starts_with("n42-local-over-budget/") {
                                seen.local_over_budget += 1;
                            }
                            // FLOOD_OLD_C=1: C is an honest old-version forwarder
                            // that relays the flood unverified.
                            let verdict = if kind == GARBAGE && old_c && index == 2 {
                                seen.garbage += 1;
                                gossipsub::MessageAcceptance::Accept
                            } else if kind == GARBAGE {
                                seen.garbage += 1;
                                gossipsub::MessageAcceptance::Reject
                            } else {
                                if kind == HONEST && sender as usize == index {
                                    seen.own_echo += 1;
                                } else if kind == HONEST && !seen.honest.insert((sender, s)) {
                                    seen.duplicate += 1;
                                } else if kind == HONEST {
                                    seen.honest_latency_ms
                                        .push(now_ns().saturating_sub(sent) as f64 / 1e6);
                                }
                                if kind == FLOODER_VOTE {
                                    seen.flooder_votes.insert(s);
                                }
                                gossipsub::MessageAcceptance::Accept
                            };
                            let _ = swarm.behaviour_mut().gossipsub.report_message_validation_result(
                                &message_id, &propagation_source, verdict);
                        }
                        SwarmEvent::Behaviour(N42BehaviourEvent::Gossipsub(gossipsub::Event::SlowPeer { .. })) => {
                            seen.slow_peer_events += 1;
                        }
                        _ => {}
                    },
                    _ = tick.tick() => {
                        ticks += 1;
                        let e = start.elapsed();
                        if !flood_window(e) {
                            continue;
                        }
                        let g = swarm.behaviour_mut();
                        match index {
                            0 => {
                                for _ in 0..rate / 100 {
                                    seq += 1;
                                    let _ = g.gossipsub.publish(topic.clone(), payload(GARBAGE, garbage_signer, seq));
                                }
                                if ticks.is_multiple_of(100) {
                                    let _ = g.gossipsub.publish(topic.clone(), payload(FLOODER_VOTE, 0, ticks / 100));
                                }
                            }
                            2 | 3 if ticks % 100 == (index as u64) * 7 => {
                                for _ in 0..BURST {
                                    seq += 1;
                                    let _ = g.gossipsub.publish(topic.clone(), payload(HONEST, index as u8, seq));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            seen.mesh_peers = swarm
                .behaviour()
                .gossipsub
                .mesh_peers(&topic.hash())
                .count();
            let scores = peers
                .iter()
                .filter_map(|p| swarm.behaviour().gossipsub.peer_score(p).map(|s| (*p, s)))
                .collect();
            let _ = done_tx.send((index, seen, scores));
        });
    }
    drop(done_tx);
    let mut results: Vec<NodeResult> = Vec::new();
    while let Some(r) = done_rx.recv().await {
        results.push(r);
    }
    results.sort_by_key(|r| r.0);

    println!(
        "FLOOD rate={rate}/s seconds={seconds} garbage_signer={garbage_signer} old_c={old_c} own_lane={:?} msg_budget={:?} byte_budget={:?}",
        std::env::var("FLOOD_OWN_LANE").ok(),
        std::env::var("N42_GOSSIP_MSG_BUDGET").ok(),
        std::env::var("N42_GOSSIP_BACKPRESSURE").ok()
    );
    let names = ["A", "B", "C", "D", "E"];
    for (index, seen, scores) in &mut results {
        seen.honest_latency_ms
            .sort_by(|a, b| a.partial_cmp(b).unwrap());
        let l = &seen.honest_latency_ms;
        let score_line: Vec<String> = scores
            .iter()
            .map(|(p, s)| {
                let who = peers.iter().position(|q| q == p).map_or("?", |i| names[i]);
                format!("{who}={s:.1}")
            })
            .collect();
        println!(
            "{}: honest={} (from C {} D {}) lat_ms p50={:.1} p99={:.1} max={:.1} flooder_votes={} garbage={} local_over_budget={} own_echo={} dup={} mesh={} slow_peer={} scores[{}]",
            names[*index],
            seen.honest.len(),
            seen.honest.iter().filter(|(s, _)| *s == 2).count(),
            seen.honest.iter().filter(|(s, _)| *s == 3).count(),
            pct(l, 0.5),
            pct(l, 0.99),
            l.last().copied().unwrap_or(f64::NAN),
            seen.flooder_votes.len(),
            seen.garbage,
            seen.local_over_budget,
            seen.own_echo,
            seen.duplicate,
            seen.mesh_peers,
            seen.slow_peer_events,
            score_line.join(" ")
        );
    }
    // Honest members C and D publish BURST per second over the flood window.
    let expected_per_sender = BURST * seconds;
    for receiver in [1usize, 4] {
        let seen = &results[receiver].1;
        for sender in [2u8, 3] {
            let got = seen.honest.iter().filter(|(s, _)| *s == sender).count() as u64;
            assert!(
                got + BURST >= expected_per_sender,
                "{} got {got} of ~{expected_per_sender} honest messages from {}",
                names[receiver],
                names[sender as usize]
            );
        }
    }
}
