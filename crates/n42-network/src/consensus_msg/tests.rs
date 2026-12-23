use super::*;
use libp2p::request_response::Codec as _;
use n42_primitives::BlsSecretKey;
use serde_json::Value;
use std::sync::Arc;

const V13: &[u8] = include_bytes!("../../testdata/am42/consensus_msg.json");
const V13_SHA256: &str = "c1cdf7757fa86be02b6127f4ac03049d1f2352b6832b6e65e0cc5708d8565d6b";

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
    let committees = Committees::Fixed(Arc::new(keys.to_vec()));
    answer_with(receiver, slots, peer, bytes, now, ctx, &committees).0
}

/// The receiver's own `receive`, as the service's handler calls it, with
/// the signature checked inline against the keys it hands back. Also returns
/// whether a signature was checked.
fn answer_with(
    receiver: &mut ConsensusMsgReceiver,
    slots: &Arc<tokio::sync::Semaphore>,
    peer: PeerId,
    bytes: &[u8],
    now: Instant,
    ctx: ReceiveContext,
    committees: &Committees,
) -> (u8, bool) {
    match receiver.receive(peer, bytes, now, ctx, committees, slots) {
        Received::Answer(code) => (code, false),
        Received::Verify(envelope, keys, _permit) => {
            let valid = verify_timeout_signature(ctx.identity, &keys, &envelope).is_some();
            (receiver.finish(valid), true)
        }
    }
}

#[test]
fn the_vendored_v13_is_rs_e48ae738c() {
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
    // The ruled order of a ready receiver, as [`ConsensusMsgReceiver::receive`]
    // runs it (the last three stages are the caller's).
    let order: Vec<&str> = v["receiverOrder"]
        .as_array()
        .expect("receiverOrder")
        .iter()
        .map(|stage| stage.as_str().unwrap())
        .collect();
    assert_eq!(
        order,
        [
            "rate limit by transport peer id",
            "decode and stateless AM36",
            "committee lookup for the Timeout's view",
            "signer index against that committee",
            "verify slot",
            "BLS verify",
            "delivered-set check and fill",
            "engine",
        ]
    );
}

/// Every V13 case, each from an empty receiver: the result bytes in order.
#[test]
fn every_v13_case_gives_its_results() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let cases = v["cases"].as_array().expect("cases");
    // Every case by name and step count: a case or a step this loop does
    // not run fails here, not silently.
    let listed: Vec<(&str, usize)> = cases
        .iter()
        .map(|case| {
            (
                case["name"].as_str().unwrap(),
                case["steps"].as_array().unwrap().len(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("valid", 1),
            ("corrupted_signature", 1),
            ("same_view_repeat_within_window", 2),
            ("same_view_repeat_after_base_eff", 2),
            ("refused_request_consumes_the_budget", 2),
            ("another_peer_has_its_own_budget", 2),
            ("no_free_verify_slot_consumes_the_budget", 3),
            ("receiver_not_ready", 2),
            ("view_in_an_epoch_without_committee", 1),
            ("malformed_request_for_a_view_without_committee", 2),
            ("malformed_message_of_another_kind", 1),
            ("well_formed_message_of_another_kind_is_dropped", 2),
            ("certificate_bitmap_width_is_a_committee_check", 1),
            ("sender_index_is_a_committee_check", 3),
            ("unknown_committee_counts_as_one_request", 3),
        ]
    );
    let mut ran = 0;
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
            let message = &v["messages"][step["message"].as_str().unwrap()];
            let bytes = hex_bytes(&message["envelope"]);
            let in_flight = step["checksInFlight"].as_u64().unwrap_or(0) as u32;
            let held =
                (in_flight > 0).then(|| slots.clone().try_acquire_many_owned(in_flight).unwrap());
            let now = start + Duration::from_millis(step["atMs"].as_u64().unwrap());
            // `receiverReady: false`: a member whose node layer has not set
            // the window and the keys. The service answers from the serving
            // state alone, before the receiver sees the request.
            let ready = step["receiverReady"].as_bool().unwrap_or(true);
            // `committeeKnown: false`: the receiver's keys do not cover the
            // Timeout's view (here: a set that ends one view below it).
            let committees = if step["committeeKnown"].as_bool().unwrap_or(true) {
                Committees::Fixed(Arc::new(keys.clone()))
            } else {
                // The view comes from the vector, not from the bytes: a
                // malformed request need not be readable.
                let view = message["view"].as_u64().expect("view");
                Committees::Views {
                    first: 1,
                    last: view - 1,
                    keys: Arc::new(keys.clone()),
                }
            };
            let got = match serving_state(true, true, ready) {
                Serving::NotReady => RESULT_RATE_LIMITED,
                Serving::Ready => {
                    let (code, checked) =
                        answer_with(&mut receiver, &slots, peer, &bytes, now, ctx, &committees);
                    if step["committeeKnown"].as_bool() == Some(false) {
                        assert!(!checked, "{name} step {i}: no signature check");
                    }
                    code
                }
                Serving::Unsupported => unreachable!("a serving member"),
            };
            drop(held);
            assert_eq!(
                u64::from(got),
                step["result"].as_u64().unwrap(),
                "{name} step {i}"
            );
            ran += 1;
        }
    }
    // Includes sender_index_is_a_committee_check: a Timeout naming sender
    // 0xFFFFFFFF answers 2 without the committee, and 1 against a known
    // one, also with every slot taken (#161).
    assert_eq!(ran, 28, "V13 has 28 steps");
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
            high_tc: crate::h2_wire::H2HighTc::Absent,
        }),
    };
    let bytes = crate::h2_v4::encode_envelope(&envelope).unwrap();
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
    assert!(matches!(
        receiver.receive(
            PeerId::random(),
            &bytes,
            Instant::now(),
            ctx(&v),
            &Committees::Fixed(Arc::new(keys(&v))),
            &slots
        ),
        Received::Answer(RESULT_TAKEN)
    ));
    assert_eq!(slots.available_permits(), MAX_VERIFY_IN_FLIGHT);
}

/// Another kind than a Timeout is judged by the committee-independent
/// checks only (rate limit, decode, stateless AM36) and then dropped with
/// 0: its signer index is not judged, because the transport does not carry
/// that kind (n42-52, 2026-12-09). A well-formed Vote naming voter
/// 0xFFFFFFFF is answered 0 with no slot free and with a one-member
/// committee alike, and takes no signature check; the same Vote cut short
/// does not decode and is answered 1.
#[test]
fn another_kind_is_not_judged_by_its_signer_index() {
    let v = v13();
    let envelope = H2V4Envelope {
        identity: identity(&v),
        changes_hash: B256::ZERO,
        message: H2Message::Vote(crate::h2_wire::H2Vote {
            view: 7,
            block_hash: B256::repeat_byte(1),
            voter: u32::MAX,
            signature: BlsSecretKey::key_gen(&[9; 32]).unwrap().sign(b"x"),
            high_tc: crate::h2_wire::H2HighTc::Absent,
        }),
    };
    let bytes = crate::h2_v4::encode_envelope(&envelope).unwrap();
    let truncated = &bytes[..bytes.len() - 2];
    assert_eq!(peek_kind_and_view(truncated), peek_kind_and_view(&bytes));
    let keys = keys(&v);
    let now = Instant::now();
    for free in [0, MAX_VERIFY_IN_FLIGHT] {
        for committee in [keys.clone(), keys[..1].to_vec()] {
            let committees = Committees::Fixed(Arc::new(committee));
            for (request, expected, answered) in [
                (&bytes[..], RESULT_TAKEN, [1, 0, 0]),
                (truncated, RESULT_INVALID, [0, 1, 0]),
            ] {
                let slots = Arc::new(tokio::sync::Semaphore::new(free));
                let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
                let got = answer_with(
                    &mut receiver,
                    &slots,
                    PeerId::random(),
                    request,
                    now,
                    ctx(&v),
                    &committees,
                );
                assert_eq!(got, (expected, false), "{free} slots free");
                assert_eq!(slots.available_permits(), free, "no slot is taken");
                assert_eq!(receiver.answered, answered);
                assert_eq!(receiver.rate_limit_entries(), 1, "the entry is kept");
            }
        }
    }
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
    let start = now;
    for n in 0..MAX_SEND_FAILURES {
        let now = start + CONSENSUS_MSG_REPLY_TIMEOUT * n;
        sender.on_sent(b, None, false, now, retry);
    }
    let now = start + CONSENSUS_MSG_REPLY_TIMEOUT * (MAX_SEND_FAILURES - 1);
    assert_eq!(sender.targets([a, b], now), vec![a]);
    assert_eq!(sender.targets([a, b], now + retry), vec![a, b]);
    // A reconnect forgets an unsupported peer.
    sender.forget_peer(&d);
    assert_eq!(sender.targets([d], now), vec![d]);
}

/// One pause of a peer fails every request open to it, the Timeouts of a whole
/// committee: that is one failure.
#[test]
fn a_burst_of_unanswered_sends_counts_once() {
    let mut sender = ConsensusMsgSender::default();
    let (peer, start, retry) = (PeerId::random(), Instant::now(), Duration::from_secs(48));
    for burst in 0..MAX_SEND_FAILURES {
        let now = start + CONSENSUS_MSG_REPLY_TIMEOUT * burst;
        assert_eq!(sender.targets([peer], now), vec![peer]);
        for n in 0..12 {
            sender.on_sent(peer, None, false, now + Duration::from_millis(n), retry);
        }
    }
    let now = start + CONSENSUS_MSG_REPLY_TIMEOUT * MAX_SEND_FAILURES;
    assert!(sender.targets([peer], now).is_empty());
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
    for n in 0..MAX_SEND_FAILURES - 1 {
        let now = now + CONSENSUS_MSG_REPLY_TIMEOUT * n;
        sender.on_sent(peer, None, false, now, retry);
    }
    for _ in 0..10 * MAX_SEND_FAILURES {
        sender.on_sent(peer, Some(RESULT_RATE_LIMITED), false, now, retry);
        assert_eq!(sender.targets([peer], now), vec![peer]);
        assert!(!sender.supports(&peer));
    }
    // The count restarted: two more unanswered sends do not set it aside.
    for n in 0..MAX_SEND_FAILURES - 1 {
        let now = now + CONSENSUS_MSG_REPLY_TIMEOUT * n;
        sender.on_sent(peer, None, false, now, retry);
    }
    assert_eq!(sender.targets([peer], now), vec![peer]);
    // Ready: the first 0 marks it.
    sender.on_sent(peer, Some(RESULT_TAKEN), false, now, retry);
    assert!(sender.supports(&peer));
}

/// Ruled 2026-12-09 (n42-52), case (ii): a Timeout whose view lies where the
/// receiver has no committee is answered 2 whether its signature is valid or
/// not, with no signature check; 1 is given only after a check against the
/// committee that governs the view. With the committee known the same bytes
/// get 0 and 1. A fixed set (Profile 1, the only serving line) knows every
/// view, so it never answers 2 here.
#[test]
fn a_view_without_a_committee_is_answered_two_never_one() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = Arc::new(keys(&v));
    let valid = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    let forged = hex_bytes(&v["messages"]["timeout_corrupted_signature"]["envelope"]);
    let (_, view) = peek_kind_and_view(&valid).unwrap();
    assert_eq!(peek_kind_and_view(&forged), Some((5, view)));
    let slots = verify_slots();
    let now = Instant::now();
    let run = |committees: &Committees, bytes: &[u8]| {
        let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
        let got = answer_with(
            &mut receiver,
            &slots,
            PeerId::random(),
            bytes,
            now,
            ctx,
            committees,
        );
        (got, receiver.answered, receiver.rate_limit_entries())
    };

    // The set ends below the view (a later epoch), or starts above it (an
    // epoch this receiver no longer has): 2 for both signatures, unchecked,
    // the rate-limit entry kept.
    for (first, last) in [(1, view - 1), (view + 1, u64::MAX)] {
        let committees = Committees::Views {
            first,
            last,
            keys: keys.clone(),
        };
        assert!(committees.for_view(view).is_none());
        for bytes in [&valid, &forged] {
            let ((code, checked), answered, entries) = run(&committees, bytes);
            assert_eq!(code, RESULT_RATE_LIMITED, "{first}..={last}");
            assert!(!checked, "no signature check");
            assert_eq!(
                slots.available_permits(),
                MAX_VERIFY_IN_FLIGHT,
                "no check slot is held"
            );
            assert_eq!(answered, [0, 0, 1]);
            assert_eq!(entries, 1, "the entry is kept");
        }
    }

    // The committee known, by range or fixed: 0 and 1, after the check.
    let ranged = Committees::Views {
        first: view,
        last: view,
        keys: keys.clone(),
    };
    for committees in [ranged, Committees::Fixed(keys)] {
        assert_eq!(run(&committees, &valid).0, (RESULT_TAKEN, true));
        assert_eq!(run(&committees, &forged).0, (RESULT_INVALID, true));
        // A fixed set has every view's committee.
        if matches!(committees, Committees::Fixed(_)) {
            for view in [1, view, u64::MAX] {
                assert!(committees.for_view(view).is_some());
            }
        }
    }
}

/// The ruled order (n42-52, 2026-12-09): the sender's index is judged
/// against the committee that governs the view before a signature-check
/// slot is asked for. A Timeout whose sender that committee does not have
/// is answered 1 whether or not a slot is free, takes no slot and no
/// signature check, and keeps its rate-limit entry; a member's Timeout that
/// finds no slot is answered 2; without the committee the answer is 2
/// whatever the index.
#[test]
fn a_sender_outside_the_committee_is_answered_one_before_a_slot() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let sender = usize::try_from(v["sender"]["index"].as_u64().unwrap()).unwrap();
    let valid = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    let (_, view) = peek_kind_and_view(&valid).unwrap();
    // A committee that ends just below the sender's index: the same bytes
    // now carry an index it does not have.
    let short = Arc::new(keys[..sender].to_vec());
    assert!(!short.is_empty() && short.len() == sender);
    let full = Arc::new(keys);
    let now = Instant::now();
    let run = |committees: &Committees, free: usize| {
        let slots = Arc::new(tokio::sync::Semaphore::new(free));
        let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
        let got = answer_with(
            &mut receiver,
            &slots,
            PeerId::random(),
            &valid,
            now,
            ctx,
            committees,
        );
        assert_eq!(slots.available_permits(), free, "no slot is left held");
        (got, receiver.answered, receiver.rate_limit_entries())
    };

    // Not a member of the governing committee: 1, with no slot free and
    // with every slot free alike.
    for free in [0, MAX_VERIFY_IN_FLIGHT] {
        let ((code, checked), answered, entries) = run(&Committees::Fixed(short.clone()), free);
        assert_eq!(code, RESULT_INVALID, "{free} slots free");
        assert!(!checked, "no signature check");
        assert_eq!(answered, [0, 1, 0]);
        assert_eq!(entries, 0, "a signer that cannot be costs no entry");
    }
    // The slot is not even asked for: a closed semaphore would refuse.
    {
        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_VERIFY_IN_FLIGHT));
        slots.close();
        let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
        let committees = Committees::Fixed(short.clone());
        let got = receiver.receive(PeerId::random(), &valid, now, ctx, &committees, &slots);
        assert!(matches!(got, Received::Answer(RESULT_INVALID)));
    }

    // A member: 2 with no slot free, 0 with one.
    let ((code, checked), answered, entries) = run(&Committees::Fixed(full.clone()), 0);
    assert_eq!((code, checked), (RESULT_RATE_LIMITED, false));
    assert_eq!(answered, [0, 0, 1]);
    assert_eq!(entries, 1);
    assert_eq!(
        run(&Committees::Fixed(full), MAX_VERIFY_IN_FLIGHT).0,
        (RESULT_TAKEN, true)
    );

    // The committee of the view unknown: 2 whatever the index, slot or not.
    let absent = Committees::Views {
        first: view + 1,
        last: u64::MAX,
        keys: short,
    };
    for free in [0, MAX_VERIFY_IN_FLIGHT] {
        let ((code, checked), answered, _) = run(&absent, free);
        assert_eq!((code, checked), (RESULT_RATE_LIMITED, false));
        assert_eq!(answered, [0, 0, 1]);
    }
}

/// The bytes of a Timeout with another signer index, read back from the
/// place behind the high QC.
fn signed_by(timeout: &[u8], signer: u32) -> Vec<u8> {
    let mut bytes = timeout.to_vec();
    let at = ENVELOPE_HEADER_LEN + 5 + 8;
    let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    bytes[at + 4 + len..at + 8 + len].copy_from_slice(&signer.to_le_bytes());
    let (_, _, read) = peek_limit_key(&bytes).expect("holds its key");
    assert_eq!(read, Some(signer));
    bytes
}

/// One peer passes on the Timeouts of all members of a view, and its own is
/// not refused for them.
#[test]
fn the_rate_limit_counts_each_signer_of_a_view() {
    let v = v13();
    let (ctx, keys) = (ctx(&v), keys(&v));
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
    let (peer, now) = (PeerId::random(), Instant::now());
    let own = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    let me = v["sender"]["index"].as_u64().unwrap() as u32;
    let others: Vec<_> = (0..keys.len() as u32).filter(|i| *i != me).collect();
    let mut ask = |bytes: &[u8]| answer(&mut receiver, &slots, peer, bytes, now, ctx, &keys);
    for signer in &others {
        assert_eq!(ask(&signed_by(&own, *signer)), RESULT_INVALID, "its check");
        assert_eq!(ask(&signed_by(&own, *signer)), RESULT_RATE_LIMITED);
    }
    assert_eq!(ask(&own), RESULT_TAKEN);
    assert_eq!(ask(&own), RESULT_RATE_LIMITED);
}

/// Made-up signers cost their peer no key, and a high QC length that the bytes
/// do not hold, or above the bound, is answered 1 without an entry.
#[test]
fn a_signer_outside_the_committee_fills_no_cap() {
    let v = v13();
    let (ctx, keys) = (ctx(&v), keys(&v));
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(1);
    let (peer, now) = (PeerId::random(), Instant::now());
    let own = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    for made_up in 0..100 {
        let bytes = signed_by(&own, keys.len() as u32 + made_up);
        let got = answer(&mut receiver, &slots, peer, &bytes, now, ctx, &keys);
        assert_eq!(got, RESULT_INVALID);
    }
    for len in [MAX_QC as u32 + 1, u32::MAX, MAX_QC as u32] {
        let mut bytes = own.clone();
        let at = ENVELOPE_HEADER_LEN + 5 + 8;
        bytes[at..at + 4].copy_from_slice(&len.to_le_bytes());
        let got = answer(&mut receiver, &slots, peer, &bytes, now, ctx, &keys);
        assert_eq!(got, RESULT_INVALID);
    }
    assert_eq!(receiver.rate_limit_entries(), 0);
    assert_eq!(
        answer(&mut receiver, &slots, peer, &own, now, ctx, &keys),
        RESULT_TAKEN
    );
    assert_eq!((per_peer_keys(4), per_peer_keys(7)), (16, 28));
}

/// Where the committee of a view is unknown, nobody can say who is a member:
/// 100 made-up signers have one entry together.
#[test]
fn signers_of_an_unknown_committee_share_one_entry() {
    let v = v13();
    let (ctx, slots) = (ctx(&v), verify_slots());
    let own = hex_bytes(&v["messages"]["timeout"]["envelope"]);
    let (_, view) = peek_kind_and_view(&own).unwrap();
    let committees = Committees::Views {
        first: view + 1,
        last: u64::MAX,
        keys: Arc::new(keys(&v)),
    };
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(1);
    let (peer, now) = (PeerId::random(), Instant::now());
    for made_up in 0..100 {
        let bytes = signed_by(&own, made_up);
        let (code, checked) =
            answer_with(&mut receiver, &slots, peer, &bytes, now, ctx, &committees);
        assert_eq!((code, checked), (RESULT_RATE_LIMITED, false));
    }
    assert_eq!(receiver.rate_limit_entries(), 1);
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

/// A canonical H2 signer bitmap `width` wide with every signer set.
fn full_bitmap(width: usize) -> Vec<u8> {
    let mut bitmap = u16::try_from(width).unwrap().to_le_bytes().to_vec();
    bitmap.resize(2 + width.div_ceil(8), 0);
    for index in 0..width {
        bitmap[2 + index / 8] |= 1 << (index % 8);
    }
    bitmap
}

/// The V13 Timeout with its certificates replaced. The sender signs the
/// view alone, so the signature stays valid whatever the certificates.
fn timeout_with(
    v: &Value,
    high_qc_width: Option<usize>,
    high_tc: Option<(usize, Option<usize>)>,
) -> Vec<u8> {
    let mut envelope = decode_envelope(
        &hex_bytes(&v["messages"]["timeout"]["envelope"]),
        identity(v),
    )
    .unwrap();
    let H2Message::Timeout(timeout) = &mut envelope.message else {
        panic!("the V13 timeout");
    };
    let signature = timeout.signature.to_bytes().to_vec();
    let qc = |width: Option<usize>, view: u64| match width {
        // `None`: the genesis QC (view 0, no signature, no signers).
        None => crate::h2_wire::H2QuorumCertificate {
            view: 0,
            block_hash: B256::ZERO,
            aggregate_signature: Vec::new(),
            signers_bitmap: Vec::new(),
        },
        Some(width) => crate::h2_wire::H2QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(7),
            aggregate_signature: signature.clone(),
            signers_bitmap: full_bitmap(width),
        },
    };
    timeout.high_qc = qc(high_qc_width, timeout.view - 2);
    timeout.high_tc = match high_tc {
        None => crate::h2_wire::H2HighTc::Absent,
        Some((width, qc_width)) => {
            crate::h2_wire::H2HighTc::Certificate(crate::h2_wire::H2TimeoutCertificate {
                view: timeout.view - 1,
                aggregate_signature: signature.clone(),
                signers_bitmap: full_bitmap(width),
                high_qc: qc(qc_width, timeout.view - 3),
            })
        }
    };
    crate::h2_v4::encode_envelope(&envelope).unwrap()
}

/// A NewView at the V13 Timeout's view whose TC signer bitmap is `width`
/// wide.
fn new_view_with_tc_width(v: &Value, width: usize) -> Vec<u8> {
    let envelope = decode_envelope(
        &hex_bytes(&v["messages"]["timeout"]["envelope"]),
        identity(v),
    )
    .unwrap();
    let H2Message::Timeout(timeout) = &envelope.message else {
        panic!("the V13 timeout");
    };
    let new_view = H2V4Envelope {
        identity: envelope.identity,
        changes_hash: B256::ZERO,
        message: H2Message::NewView(crate::h2_wire::H2NewView {
            view: timeout.view,
            timeout_certificate: crate::h2_wire::H2TimeoutCertificate {
                view: timeout.view - 1,
                aggregate_signature: timeout.signature.to_bytes().to_vec(),
                signers_bitmap: full_bitmap(width),
                high_qc: timeout.high_qc.clone(),
            },
            leader: timeout.sender,
            signature: timeout.signature.clone(),
        }),
    };
    crate::h2_v4::encode_envelope(&new_view).unwrap()
}

/// n42-52, 2026-12-09 (ruling on #163 M1, option B): a Timeout's HighQC
/// bitmap width is judged against the committee that governs its view,
/// after the committee lookup and the sender-index check and before a slot:
/// a width other than the committee's size is 1 with the committee known
/// and 2 without. A genesis HighQC is not judged (the engine takes it); a
/// piggybacked HighTC and its HighQC are not judged by width; another kind
/// is not judged.
#[test]
fn a_certificate_not_the_committees_width_is_answered_one_before_a_slot() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let n = keys.len();
    let view = v["messages"]["timeout"]["view"].as_u64().unwrap();
    let known = Committees::Fixed(Arc::new(keys.clone()));
    let unknown = Committees::Views {
        first: view + 1,
        last: u64::MAX,
        keys: Arc::new(keys),
    };
    let now = Instant::now();
    let run = |bytes: &[u8], committees: &Committees, free: usize| {
        let slots = Arc::new(tokio::sync::Semaphore::new(free));
        let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
        let got = answer_with(
            &mut receiver,
            &slots,
            PeerId::random(),
            bytes,
            now,
            ctx,
            committees,
        );
        assert_eq!(slots.available_permits(), free, "no slot is left held");
        (got, receiver.answered, receiver.rate_limit_entries())
    };

    // The committee's width, or a genesis HighQC: the path is unchanged
    // (0 after the signature check). A HighTC of any width, with a HighQC of
    // any width inside it, is not judged by width.
    for fits in [
        timeout_with(&v, None, None),
        timeout_with(&v, Some(n), None),
        timeout_with(&v, Some(n), Some((n, Some(n)))),
        timeout_with(&v, None, Some((n, None))),
        timeout_with(&v, Some(n), Some((n - 1, Some(n)))),
        timeout_with(&v, Some(n), Some((n, Some(n + 1)))),
        timeout_with(&v, None, Some((n + 8, None))),
        timeout_with(&v, Some(n), Some((n + 1, Some(n - 1)))),
    ] {
        assert_eq!(
            run(&fits, &known, MAX_VERIFY_IN_FLIGHT).0,
            (RESULT_TAKEN, true)
        );
    }

    // A HighQC of another width: 1 with the committee known, with no slot
    // free and with every slot free alike, no signature check, the entry
    // kept; 2 without the committee. A HighTC that fits does not save it.
    for wrong in [
        timeout_with(&v, Some(n - 1), None),
        timeout_with(&v, Some(n + 1), None),
        timeout_with(&v, Some(n - 1), Some((n, Some(n)))),
    ] {
        for free in [0, MAX_VERIFY_IN_FLIGHT] {
            let ((code, checked), answered, entries) = run(&wrong, &known, free);
            assert_eq!(
                (code, checked),
                (RESULT_INVALID, false),
                "{free} slots free"
            );
            assert_eq!(answered, [0, 1, 0]);
            assert_eq!(entries, 1, "the entry is kept");
            let ((code, checked), answered, _) = run(&wrong, &unknown, free);
            assert_eq!((code, checked), (RESULT_RATE_LIMITED, false));
            assert_eq!(answered, [0, 0, 1]);
        }
    }

    // Another kind is not judged by its certificate widths: a NewView
    // whose TC bitmap is three signers wide is dropped with 0.
    let new_view = new_view_with_tc_width(&v, 3);
    assert_eq!(
        run(&new_view, &known, MAX_VERIFY_IN_FLIGHT).0,
        (RESULT_TAKEN, false)
    );
}

/// A 1 for a certificate width holds nothing more against the peer than
/// the request's own rate-limit entry: once the window has passed, the
/// same peer's Timeout for the same view with fitting certificates is
/// taken. (The service only counts and logs the answer, see devlog-273.)
#[test]
fn a_width_refusal_costs_the_peer_one_request_only() {
    let v = v13();
    let ctx = ctx(&v);
    let keys = keys(&v);
    let n = keys.len();
    let committees = Committees::Fixed(Arc::new(keys));
    let slots = verify_slots();
    let mut receiver = ConsensusMsgReceiver::with_peer_limit(8);
    let peer = PeerId::random();
    let now = Instant::now();
    let wrong = timeout_with(&v, Some(n - 1), None);
    let fits = timeout_with(&v, Some(n), None);
    let ask = |receiver: &mut ConsensusMsgReceiver, bytes: &[u8], at: Instant| {
        answer_with(receiver, &slots, peer, bytes, at, ctx, &committees)
    };
    assert_eq!(ask(&mut receiver, &wrong, now), (RESULT_INVALID, false));
    assert_eq!(receiver.rate_limit_entries(), 1);
    // Inside the window: the one request's entry, as for any request.
    assert_eq!(
        ask(&mut receiver, &fits, now + ctx.window / 2),
        (RESULT_RATE_LIMITED, false)
    );
    assert_eq!(
        ask(
            &mut receiver,
            &fits,
            now + ctx.window + Duration::from_millis(1)
        ),
        (RESULT_TAKEN, true)
    );
    assert_eq!(receiver.answered, [1, 1, 1]);
}

#[test]
fn certificates_fit_committee_widths() {
    let v = v13();
    let keys = keys(&v);
    let n = keys.len();
    let fits = |bytes: &[u8]| {
        certificates_fit_committee(&decode_envelope(bytes, identity(&v)).unwrap(), &keys)
    };
    assert!(fits(&timeout_with(&v, None, None)));
    assert!(fits(&timeout_with(&v, Some(n), Some((n, Some(n))))));
    assert!(!fits(&timeout_with(&v, Some(n - 1), None)));
    assert!(!fits(&timeout_with(&v, Some(n + 1), Some((n, Some(n))))));
    // A piggybacked HighTC is not judged by width, nor its HighQC.
    assert!(fits(&timeout_with(&v, Some(n), Some((n + 1, Some(n))))));
    assert!(fits(&timeout_with(&v, Some(n), Some((n, Some(n - 1))))));
    assert_eq!(signer_bitmap_width(&[]), 0);
    assert_eq!(signer_bitmap_width(&full_bitmap(7)), 7);
    let new_view = new_view_with_tc_width(&v, 3);
    assert!(fits(&new_view), "another kind is not judged");
}
