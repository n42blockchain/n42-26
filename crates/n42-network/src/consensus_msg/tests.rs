use super::*;
use libp2p::request_response::Codec as _;
use n42_primitives::BlsSecretKey;
use serde_json::Value;
use std::sync::Arc;

const V13: &[u8] = include_bytes!("../../testdata/am42/consensus_msg.json");
const V13_SHA256: &str = "141e249e6e88801f7747a07de23656d63bc3be73357cbe3a2c94ec474e019723";

fn v13() -> Value {
    serde_json::from_slice(V13).expect("V13")
}

fn hex_bytes(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("hex").trim_start_matches("0x")).expect("hex")
}

fn identity(v: &Value) -> H2V4ChainIdentity {
    H2V4ChainIdentity {
        chain_id: v["chainId"].as_u64().expect("chain id"),
        genesis_hash: B256::from_slice(&hex_bytes(&v["genesisHash"])),
    }
}

/// Four member keys with the vector's sender key at its index; the others
/// are local test keys (the vector names only the sender's).
fn keys(v: &Value) -> Vec<BlsPublicKey> {
    let sender = usize::try_from(v["sender"]["index"].as_u64().expect("index")).unwrap();
    let pk: [u8; 48] = hex_bytes(&v["sender"]["blsPublicKey"])
        .try_into()
        .expect("48 bytes");
    (0..4)
        .map(|i| {
            if i == sender {
                BlsPublicKey::from_bytes(&pk).expect("V13 key")
            } else {
                BlsSecretKey::key_gen(&[0x40 + i as u8; 32])
                    .unwrap()
                    .public_key()
            }
        })
        .collect()
}

fn ctx(v: &Value) -> ReceiveContext {
    ReceiveContext {
        identity: identity(v),
        window: rate_limit_window(Duration::from_millis(v["baseEffMs"].as_u64().unwrap())),
    }
}

/// One request through the node's order, with the signature checked inline.
fn answer(
    receiver: &mut ConsensusMsgReceiver,
    slots: &Arc<tokio::sync::Semaphore>,
    peer: PeerId,
    bytes: &[u8],
    now: Instant,
    ctx: ReceiveContext,
    keys: &[BlsPublicKey],
) -> u8 {
    match receiver.receive(peer, bytes, now, ctx, slots) {
        Received::Answer(code) => code,
        Received::Verify(envelope, _permit) => {
            receiver.finish(verify_timeout_signature(ctx.identity, keys, &envelope).is_some())
        }
    }
}

#[test]
fn the_vendored_v13_is_rs_e69a47a99() {
    use sha2::{Digest, Sha256};
    assert_eq!(hex::encode(Sha256::digest(V13)), V13_SHA256);
    let v = v13();
    assert_eq!(v["protocol"].as_str(), Some(CONSENSUS_MSG_PROTOCOL));
    assert_eq!(v["verifySlots"].as_u64(), Some(MAX_VERIFY_IN_FLIGHT as u64));
    assert_eq!(
        v["windowMs"].as_u64(),
        Some(
            rate_limit_window(Duration::from_millis(v["baseEffMs"].as_u64().unwrap())).as_millis()
                as u64
        )
    );
    let results = &v["results"];
    assert!(results["0"].is_string() && results["1"].is_string() && results["2"].is_string());
}

/// Every V13 case, each from an empty receiver: the result bytes in order.
#[test]
fn every_v13_case_gives_its_results() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let cases = v["cases"].as_array().expect("cases");
    assert!(cases.len() >= 7, "V13 lists seven cases");
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
        let slots = verify_slots();
        let mut peers: HashMap<String, PeerId> = HashMap::new();
        let start = Instant::now();
        for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            let peer = *peers
                .entry(step["peer"].as_str().unwrap().to_string())
                .or_insert_with(PeerId::random);
            let bytes = hex_bytes(&v["messages"][step["message"].as_str().unwrap()]["envelope"]);
            let in_flight = step["checksInFlight"].as_u64().unwrap_or(0) as u32;
            let held =
                (in_flight > 0).then(|| slots.clone().try_acquire_many_owned(in_flight).unwrap());
            let now = start + Duration::from_millis(step["atMs"].as_u64().unwrap());
            let got = answer(&mut receiver, &slots, peer, &bytes, now, ctx, &keys);
            drop(held);
            assert_eq!(
                u64::from(got),
                step["result"].as_u64().unwrap(),
                "{name} step {i}"
            );
        }
    }
}

/// The framed requests decode to the envelopes (the vector writes an
/// uncompressed chunk), and this codec's own framing (compressed) too.
#[tokio::test]
async fn the_v13_framing_reads_and_this_codec_round_trips() {
    let v = v13();
    let protocol = StreamProtocol::new(CONSENSUS_MSG_PROTOCOL);
    for name in ["timeout", "timeout_corrupted_signature"] {
        let message = &v["messages"][name];
        let envelope = hex_bytes(&message["envelope"]);
        let framed = hex_bytes(&message["framedRequest"]);
        let mut codec = ConsensusMsgCodec;
        let read = codec
            .read_request(&protocol, &mut framed.as_slice())
            .await
            .expect("V13 framing");
        assert_eq!(read.0, envelope, "{name}");
        let mut wire = Vec::new();
        codec
            .write_request(&protocol, &mut wire, ConsensusMsgRequest(envelope.clone()))
            .await
            .unwrap();
        let back = codec
            .read_request(&protocol, &mut wire.as_slice())
            .await
            .unwrap();
        assert_eq!(back.0, envelope, "{name}");
        assert_eq!(
            peek_kind_and_view(&envelope),
            Some((5, message["view"].as_u64().unwrap()))
        );
        let decoded = decode_envelope(&envelope, identity(&v)).expect("decodes");
        let H2Message::Timeout(timeout) = &decoded.message else {
            panic!("a Timeout");
        };
        assert_eq!(
            u64::from(timeout.sender),
            message["sender"].as_u64().unwrap()
        );
        if let Some(preimage) = message.get("signingPreimage") {
            assert_eq!(
                ConsensusSigningProfile::H2V4(identity(&v)).timeout_message(timeout.view),
                hex_bytes(preimage)
            );
        }
    }
}

#[tokio::test]
async fn the_response_is_one_byte_and_an_over_bound_request_is_refused() {
    let protocol = StreamProtocol::new(CONSENSUS_MSG_PROTOCOL);
    let mut codec = ConsensusMsgCodec;
    for code in [RESULT_TAKEN, RESULT_INVALID, RESULT_RATE_LIMITED] {
        let mut wire = Vec::new();
        codec
            .write_response(&protocol, &mut wire, code)
            .await
            .unwrap();
        assert_eq!(wire, vec![code]);
        assert_eq!(
            codec
                .read_response(&protocol, &mut wire.as_slice())
                .await
                .unwrap(),
            code
        );
    }
    assert!(
        codec
            .read_response(&protocol, &mut [].as_slice())
            .await
            .is_err()
    );
    // A declaration above the v4 bound is refused on the varint alone.
    let mut declared = Vec::new();
    crate::gov5_rpc::encode_uvarint(MAX_ENVELOPE_LEN + 1, &mut declared);
    let err = codec
        .read_request(&protocol, &mut declared.as_slice())
        .await
        .expect_err("over the bound");
    assert_ne!(err.kind(), io::ErrorKind::UnexpectedEof, "{err}");
    let mut wire = Vec::new();
    assert!(
        codec
            .write_request(
                &protocol,
                &mut wire,
                ConsensusMsgRequest(vec![0; MAX_ENVELOPE_LEN + 1])
            )
            .await
            .is_err()
    );
}

#[test]
fn unkeyed_bytes_are_invalid_for_free_and_a_keyed_undecodable_one_costs_budget() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
    let peer = PeerId::random();
    let now = Instant::now();
    assert_eq!(
        answer(&mut receiver, &slots, peer, &[0; 10], now, ctx, &keys),
        RESULT_INVALID
    );
    // Too short to name a kind and a view: no rate-limit key, no budget.
    assert_eq!(receiver.rate_limit_entries(), 0);
    // Wrong chain identity at a valid header: Reject on gossip, 1 here,
    // and the key is spent.
    let mut foreign = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    foreign[7] ^= 1;
    assert_eq!(
        answer(&mut receiver, &slots, peer, &foreign, now, ctx, &keys),
        RESULT_INVALID
    );
    assert_eq!(receiver.rate_limit_entries(), 1);
    let good = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    assert_eq!(
        answer(&mut receiver, &slots, peer, &good, now, ctx, &keys),
        RESULT_RATE_LIMITED
    );
    assert_eq!(receiver.answered, [0, 2, 1]);
}

/// A peer that used its sixteen keys is refused new ones for the window;
/// another peer is not affected, and the first is served again later.
#[test]
fn a_full_peer_is_refused_alone_and_recovers_after_the_window() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
    let junk = PeerId::random();
    let honest = PeerId::random();
    let now = Instant::now();
    let good = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    let at_view = |view: u64| {
        let mut bytes = good.clone();
        let at = ENVELOPE_HEADER_LEN + 5;
        bytes[at..at + 8].copy_from_slice(&view.to_le_bytes());
        bytes
    };
    for view in 0..PER_PEER_KEYS as u64 {
        // Junk views far in the future: no view bound, each costs a key.
        let code = answer(
            &mut receiver,
            &slots,
            junk,
            &at_view(u64::MAX / 2 + view),
            now,
            ctx,
            &keys,
        );
        assert_eq!(code, RESULT_INVALID, "a forged view does not verify");
    }
    assert_eq!(
        answer(&mut receiver, &slots, junk, &good, now, ctx, &keys),
        RESULT_RATE_LIMITED,
        "the seventeenth key of the window"
    );
    assert_eq!(
        answer(&mut receiver, &slots, honest, &good, now, ctx, &keys),
        RESULT_TAKEN,
        "another peer has its own budget"
    );
    assert_eq!(
        answer(
            &mut receiver,
            &slots,
            junk,
            &good,
            now + ctx.window,
            ctx,
            &keys
        ),
        RESULT_TAKEN,
        "after the window"
    );
}

/// The backstop: departed peers' entries are evicted for a connected peer;
/// a connected peer's never are.
#[test]
fn the_backstop_evicts_departed_peers_only() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let slots = verify_slots();
    // Room for 1 peer x 16 keys x 2.
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(1);
    assert_eq!(receiver.rate_limit_cap(), 2 * PER_PEER_KEYS);
    let good = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    let at_view = |view: u64| {
        let mut bytes = good.clone();
        let at = ENVELOPE_HEADER_LEN + 5;
        bytes[at..at + 8].copy_from_slice(&view.to_le_bytes());
        bytes
    };
    let now = Instant::now();
    let (a, b, c) = (PeerId::random(), PeerId::random(), PeerId::random());
    for (peer, base) in [(a, 1_000u64), (b, 2_000)] {
        for i in 0..PER_PEER_KEYS as u64 {
            answer(
                &mut receiver,
                &slots,
                peer,
                &at_view(base + i),
                now,
                ctx,
                &keys,
            );
        }
    }
    assert_eq!(receiver.rate_limit_entries(), receiver.rate_limit_cap());
    // Both connected: the backstop refuses a third peer.
    assert_eq!(
        answer(&mut receiver, &slots, c, &good, now, ctx, &keys),
        RESULT_RATE_LIMITED
    );
    // `a` leaves: its entries go first, and `b` keeps all of its own.
    receiver.forget_peer_at(&a, now);
    assert_eq!(
        answer(&mut receiver, &slots, c, &good, now, ctx, &keys),
        RESULT_TAKEN
    );
    assert_eq!(
        answer(&mut receiver, &slots, b, &at_view(2_000), now, ctx, &keys),
        RESULT_RATE_LIMITED,
        "b's spent key is still live"
    );
}

/// A reconnect under the same id within the window keeps the spent budget.
#[test]
fn a_reconnect_keeps_the_spent_budget() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
    let peer = PeerId::random();
    let now = Instant::now();
    let good = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    assert_eq!(
        answer(&mut receiver, &slots, peer, &good, now, ctx, &keys),
        RESULT_TAKEN
    );
    receiver.forget_peer_at(&peer, now);
    assert_eq!(
        answer(
            &mut receiver,
            &slots,
            peer,
            &good,
            now + Duration::from_secs(1),
            ctx,
            &keys
        ),
        RESULT_RATE_LIMITED
    );
}

/// Kinds other than Timeout pass AM36 and are answered 0 without a check.
#[test]
fn another_kind_is_taken_without_a_signature_check() {
    let v = v13();
    let id = identity(&v);
    let envelope = H2V4Envelope {
        identity: id,
        changes_hash: B256::ZERO,
        message: H2Message::Vote(crate::h2_wire::H2Vote {
            view: 7,
            block_hash: B256::repeat_byte(1),
            voter: 1,
            signature: BlsSecretKey::key_gen(&[9; 32]).unwrap().sign(b"x"),
            high_tc: None,
        }),
    };
    let bytes = crate::h2_v4::encode_envelope(&envelope).unwrap();
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
    assert!(matches!(
        receiver.receive(PeerId::random(), &bytes, Instant::now(), ctx(&v), &slots),
        Received::Answer(RESULT_TAKEN)
    ));
    assert_eq!(slots.available_permits(), MAX_VERIFY_IN_FLIGHT);
}

#[test]
fn the_delivered_set_lives_half_a_base() {
    let ttl = Duration::from_secs(6);
    let mut set = DeliveredSet::new(ttl);
    let id = B256::repeat_byte(7);
    let now = Instant::now();
    assert!(set.note(id, now), "first copy goes to the engine");
    assert!(
        !set.note(id, now + Duration::from_secs(1)),
        "a repeat does not"
    );
    assert!(set.contains(&id, now + Duration::from_secs(5)));
    assert!(
        set.note(id, now + ttl),
        "a re-send one window later goes to the engine again"
    );
}

#[test]
fn the_sender_marks_support_only_on_zero() {
    let mut sender = ConsensusMsgSender::default();
    let now = Instant::now();
    let retry = Duration::from_secs(48);
    let (a, b, c, d) = (
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
        PeerId::random(),
    );
    sender.on_sent(a, Some(RESULT_TAKEN), false, now, retry);
    sender.on_sent(b, Some(RESULT_INVALID), false, now, retry);
    sender.on_sent(c, Some(RESULT_RATE_LIMITED), false, now, retry);
    sender.on_sent(d, None, true, now, retry);
    assert!(sender.supports(&a));
    assert!(!sender.supports(&b) && !sender.supports(&c) && !sender.supports(&d));
    assert_eq!(sender.targets([a, b, c, d], now), vec![a, b, c]);
    // Three unanswered sends in a row: skipped until retry_after.
    for _ in 0..MAX_SEND_FAILURES {
        sender.on_sent(b, None, false, now, retry);
    }
    assert_eq!(sender.targets([a, b], now), vec![a]);
    assert_eq!(sender.targets([a, b], now + retry), vec![a, b]);
    // A reconnect forgets an unsupported peer.
    sender.forget_peer(&d);
    assert_eq!(sender.targets([d], now), vec![d]);
}

/// Ruled 2026-12-09 (n42-52): a receiver that is not ready answers 2, and
/// the sender treats it as any 2. The peer stays a target for the next
/// Timeout (the retry), is not counted as taking the protocol until it
/// answers 0, and an answer clears the unanswered-send count, so a peer that
/// is starting is never set aside for `retry_after` as a silent one is.
#[test]
fn the_sender_keeps_a_peer_that_answers_not_ready() {
    let mut sender = ConsensusMsgSender::default();
    let now = Instant::now();
    let retry = Duration::from_secs(48);
    let peer = PeerId::random();
    for _ in 0..MAX_SEND_FAILURES - 1 {
        sender.on_sent(peer, None, false, now, retry);
    }
    for _ in 0..10 * MAX_SEND_FAILURES {
        sender.on_sent(peer, Some(RESULT_RATE_LIMITED), false, now, retry);
        assert_eq!(sender.targets([peer], now), vec![peer]);
        assert!(!sender.supports(&peer));
    }
    // The count restarted: two more unanswered sends do not set it aside.
    for _ in 0..MAX_SEND_FAILURES - 1 {
        sender.on_sent(peer, None, false, now, retry);
    }
    assert_eq!(sender.targets([peer], now), vec![peer]);
    // Ready: the first 0 marks it.
    sender.on_sent(peer, Some(RESULT_TAKEN), false, now, retry);
    assert!(sender.supports(&peer));
}

/// The serving state: only a member (a validator that will run the consensus
/// loop) answers "not ready"; with the settings in place the member flag
/// plays no part; a service that does not serve never answers.
#[test]
fn the_serving_state_table() {
    for member in [false, true] {
        for settings in [false, true] {
            assert_eq!(serving_state(false, member, settings), Serving::Unsupported);
        }
        assert_eq!(serving_state(true, member, true), Serving::Ready);
    }
    assert_eq!(serving_state(true, true, false), Serving::NotReady);
    assert_eq!(serving_state(true, false, false), Serving::Unsupported);
}

/// A departed peer that reconnects and is refused for a full budget is a
/// connected peer again: its entries are not evicted for another peer.
#[test]
fn a_returning_full_peer_is_not_evictable() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(1);
    let good = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    let at_view = |view: u64| {
        let mut bytes = good.clone();
        let at = ENVELOPE_HEADER_LEN + 5;
        bytes[at..at + 8].copy_from_slice(&view.to_le_bytes());
        bytes
    };
    let now = Instant::now();
    let (a, b, c) = (PeerId::random(), PeerId::random(), PeerId::random());
    for (peer, base) in [(a, 1_000u64), (b, 2_000)] {
        for i in 0..PER_PEER_KEYS as u64 {
            answer(
                &mut receiver,
                &slots,
                peer,
                &at_view(base + i),
                now,
                ctx,
                &keys,
            );
        }
    }
    receiver.forget_peer_at(&a, now);
    // `a` reconnects and is refused (its budget is full): connected again.
    receiver.peer_connected(&a);
    assert_eq!(
        answer(&mut receiver, &slots, a, &good, now, ctx, &keys),
        RESULT_RATE_LIMITED
    );
    assert_eq!(
        answer(&mut receiver, &slots, c, &good, now, ctx, &keys),
        RESULT_RATE_LIMITED,
        "no departed peer left to evict"
    );
    assert_eq!(receiver.rate_limit_entries(), 2 * PER_PEER_KEYS);
}

/// A request handed over after the peer's last connection closed does not
/// clear the departed mark: only a new connection does, so the departed
/// peer's entries stay the first evicted.
#[test]
fn a_request_after_disconnect_keeps_the_departed_mark() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(1);
    let good = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    let at_view = |view: u64| {
        let mut bytes = good.clone();
        let at = ENVELOPE_HEADER_LEN + 5;
        bytes[at..at + 8].copy_from_slice(&view.to_le_bytes());
        bytes
    };
    let now = Instant::now();
    let (a, b, c) = (PeerId::random(), PeerId::random(), PeerId::random());
    for (peer, base) in [(a, 1_000u64), (b, 2_000)] {
        for i in 0..PER_PEER_KEYS as u64 - 1 {
            answer(
                &mut receiver,
                &slots,
                peer,
                &at_view(base + i),
                now,
                ctx,
                &keys,
            );
        }
    }
    receiver.forget_peer_at(&a, now);
    // A late request from `a` (no reconnect) is admitted with its last key.
    assert_eq!(
        answer(&mut receiver, &slots, a, &at_view(1_999), now, ctx, &keys),
        RESULT_INVALID
    );
    // `b` fills its budget; the backstop is now full.
    answer(&mut receiver, &slots, b, &at_view(2_999), now, ctx, &keys);
    assert_eq!(receiver.rate_limit_entries(), 2 * PER_PEER_KEYS);
    // `a` is still departed, so its entries make room for `c`.
    assert_eq!(
        answer(&mut receiver, &slots, c, &good, now, ctx, &keys),
        RESULT_TAKEN
    );
    assert_eq!(receiver.rate_limit_entries(), PER_PEER_KEYS + 1);
}
