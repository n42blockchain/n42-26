//! Profile 1 (mixed production standard): V1's headers and refusals fed
//! through the orchestrator's import entry points — follower import (block
//! data), sync import, the authenticated catch-up import (shared by the
//! reverse walk and the range client) — and the Round-1 vote gate.

use super::*;
use crate::profile1_header::Profile1ImportGate;
use alloy_primitives::hex;
use n42_chainspec::profile1::{Profile1Header, profile1_chain_spec};
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Blocks nobody has named: how many are executed, and when.
mod unnamed;

fn testdata(file: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1")
        .join(file);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

pub(super) fn raw(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().unwrap()).unwrap()
}

pub(super) struct V1 {
    pub(super) vector: Value,
    pub(super) block1: Vec<u8>,
    pub(super) block2: Vec<u8>,
}

/// The vote clock of the tests that read it, in unix seconds.
/// Used by `round1_vote_waits_until_the_header_time_is_near` alone: tests run
/// in parallel, so no other test may store to it.
static VOTE_CLOCK: AtomicU64 = AtomicU64::new(0);

fn vote_clock() -> u64 {
    VOTE_CLOCK.load(Ordering::SeqCst)
}

pub(super) fn v1() -> (V1, Profile1ImportGate) {
    let vector = testdata("header_profile_v1.json");
    let (_, config, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
    let gate = Profile1ImportGate::new(&config, genesis).unwrap();
    let v1 = V1 {
        block1: raw(&vector["headers"][0]["rlp"]),
        block2: raw(&vector["headers"][1]["rlp"]),
        vector,
    };
    (v1, gate)
}

impl V1 {
    /// The refusals checked on import, with the vector's names.
    /// V1's import refusals the header gate decides. Its two requestsHash
    /// refusals are not among them: under AM25 requestsHash is a deferred
    /// field, refused by the engine's deferred check (`n42-node`'s
    /// `profile1_deferred.rs`), not by the static header rules.
    fn import_refusals(&self) -> Vec<(String, Vec<u8>)> {
        // rc4 V1 (AM27): every import refusal, "requestsHash absent"
        // included, is refused statically; none is left to the deferred check.
        self.refusals("import")
    }

    fn refusals(&self, check: &str) -> Vec<(String, Vec<u8>)> {
        self.vector["refusals"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|refusal| refusal["check"] == check)
            .map(|refusal| (refusal["name"].as_str().unwrap().to_owned(), raw(&refusal["rlp"])))
            .collect()
    }
}

fn profile1_orchestrator(gate: Profile1ImportGate) -> ConsensusService {
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_profile1_gate(gate)
}

/// Native block data for `header`: the header travels in
/// `native_header_rlp`, the payload names the header's hash.
fn block_data(header: &[u8], view: u64) -> (B256, BlockDataBroadcast) {
    let hash = alloy_primitives::keccak256(header);
    let decoded = Profile1Header::decode(header);
    let parent = decoded
        .as_ref()
        .map(|header| header.header.parent_hash)
        .unwrap_or_default();
    let mut payload = test_execution_data(parent, hash);
    if let Ok(header) = &decoded {
        payload.payload.as_v1_mut().block_number = header.header.number;
    }
    let payload_json = serde_json::to_vec(&payload).unwrap();
    (
        hash,
        BlockDataBroadcast {
            block_hash: hash,
            view,
            payload_json,
            timestamp: 1,
            execution_output: None,
            leader_ready_unix_ms: 0,
            native_header_rlp: Some(header.to_vec()),
        },
    )
}

/// gov5's wire form `[header, txs, verifiers, rewards]` of an empty block
/// whose rewards are `devBlockReward` to `coinbase` and to the faucet (A8).
pub(super) fn gov5_wire_block(header: &[u8], coinbase: alloy_primitives::Address) -> Vec<u8> {
    use alloy_rlp::Encodable;
    let faucet: alloy_primitives::Address =
        "0x42e9819036f61bF665D5f727E8C03121f12f586e".parse().unwrap();
    let reward = U256::from(1_000_000_000_000_000_000_u64);
    let mut rewards_payload = Vec::new();
    for address in [coinbase, faucet] {
        let mut item = Vec::new();
        address.encode(&mut item);
        reward.encode(&mut item);
        alloy_rlp::Header { list: true, payload_length: item.len() }.encode(&mut rewards_payload);
        rewards_payload.extend_from_slice(&item);
    }
    let mut rewards = Vec::new();
    alloy_rlp::Header { list: true, payload_length: rewards_payload.len() }.encode(&mut rewards);
    rewards.extend_from_slice(&rewards_payload);
    let mut payload = header.to_vec();
    payload.extend_from_slice(&[0xc0, 0xc0]);
    payload.extend_from_slice(&rewards);
    let mut out = Vec::new();
    alloy_rlp::Header { list: true, payload_length: payload.len() }.encode(&mut out);
    out.extend_from_slice(&payload);
    out
}

#[tokio::test]
async fn follower_import_admits_v1_and_refuses_every_import_refusal() {
    let (f, gate) = v1();
    let mut orch = profile1_orchestrator(gate);

    for (header, view) in [(&f.block1, 1), (&f.block2, 2)] {
        let (hash, broadcast) = block_data(header, view);
        orch.handle_block_data(bincode::serialize(&broadcast).unwrap()).await;
        orch.drain_run_ends();
        assert!(orch.pending_block_data.contains_key(&hash), "V1 block {view} is cached");
        assert!(orch.profile1.as_ref().unwrap().header(&hash).is_some());
    }

    let refusals = f.import_refusals();
    assert_eq!(refusals.len(), 24);
    for (name, header) in refusals {
        let (hash, broadcast) = block_data(&header, 2);
        orch.handle_block_data(bincode::serialize(&broadcast).unwrap()).await;
        assert!(
            !orch.pending_block_data.contains_key(&hash),
            "{name}: a refused header must not be cached for import or vote"
        );
        assert!(orch.profile1.as_ref().unwrap().header(&hash).is_none(), "{name}");
    }

    // The vote-time refusal is a valid header on import.
    for (name, header) in f.refusals("vote") {
        let (hash, broadcast) = block_data(&header, 2);
        orch.handle_block_data(bincode::serialize(&broadcast).unwrap()).await;
        assert!(orch.pending_block_data.contains_key(&hash), "{name} imports");
    }
}

/// The view of pushed block data is the sender's own claim, and the block
/// journal writes it to disk before any certificate names the block: a view
/// beyond the window, or another one than the header's, is refused before the
/// data is staged. The refusal leaves no trace: the same block with its right
/// view is taken afterwards.
#[tokio::test]
async fn pushed_block_data_with_a_wrong_view_is_not_staged_and_the_block_stays_welcome() {
    let (f, gate) = v1();
    let dir = tempfile::tempdir().unwrap();
    let (journal, _) = crate::block_journal::BlockJournal::open(
        dir.path().join(crate::block_journal::BLOCK_JOURNAL_FILE),
    )
    .unwrap();
    let journal = Arc::new(journal);
    let mut orch = profile1_orchestrator(gate).with_block_journal(journal.clone());
    let current = orch.engine.current_view();
    let (hash, honest) = block_data(&f.block1, 1);

    let announce = |data: Vec<u8>| NetworkEvent::BlockAnnouncement {
        source: PeerId::random(),
        data: data.into(),
    };
    let push = |view: u64, with_header: bool| {
        let mut forged = honest.clone();
        forged.view = view;
        if !with_header {
            forged.native_header_rlp = None;
        }
        bincode::serialize(&forged).unwrap()
    };
    let window = current + n42_consensus::FUTURE_VIEW_WINDOW;
    for view in [u64::MAX, u64::MAX - 1, window + 1, window, 2, 0] {
        orch.handle_network_event(announce(push(view, true))).await;
        assert!(!orch.pending_block_data.contains_key(&hash), "view {view} is cached");
        assert!(!journal.holds(&hash), "view {view} is staged for the journal");
    }
    // The header is known by now; a copy without it is judged by the same view.
    orch.handle_network_event(announce(push(2, false))).await;
    assert!(!journal.holds(&hash), "a push without its header is staged");

    orch.handle_network_event(announce(bincode::serialize(&honest).unwrap()))
        .await;
    assert!(orch.pending_block_data.contains_key(&hash), "the right view is refused");
    assert!(journal.holds(&hash));
}

/// Without a native header the window alone bounds a push.
#[tokio::test]
async fn a_push_without_a_header_is_bounded_by_the_window() {
    let (f, _) = v1();
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    let window = orch.engine.current_view() + n42_consensus::FUTURE_VIEW_WINDOW;
    for (byte, view, taken) in [(1, window + 1, false), (2, u64::MAX, false), (3, window, true)] {
        let mut data = block_data(&f.block1, view).1;
        data.block_hash = B256::repeat_byte(byte);
        data.native_header_rlp = None;
        let hash = data.block_hash;
        orch.handle_network_event(NetworkEvent::BlockAnnouncement {
            source: PeerId::random(),
            data: bincode::serialize(&data).unwrap().into(),
        })
        .await;
        assert_eq!(orch.pending_block_data.contains_key(&hash), taken, "view {view}");
    }
}

/// Rule 5e: a block imported while the member abstains is on its disk, so a floor
/// that comes after it covers the view in its header.
#[tokio::test]
async fn an_import_while_abstaining_counts_for_a_later_floor() {
    for catch_up in [false, true] {
        let (f, gate) = v1();
        let mut orch = profile1_orchestrator(gate);
        orch.engine.allow_floor_from_reports();
        orch.engine.abstain_without_vote_floor();
        let hash = n42_consensus::remember_gov5_native_header(&f.block2);
        let parent = Profile1Header::decode(&f.block2).unwrap().header.parent_hash;
        if catch_up {
            orch.finish_h2_v4_catchup_block(hash, 2, 1, parent, 2, false).await;
        } else {
            orch.record_eager_import_completion(hash, 1, parent, 2, false, None);
        }
        assert_eq!(orch.engine.current_view(), 1);
        orch.engine.allow_floor_from_reports();
        let floor = orch.engine.adopt_view_report_floor(0).unwrap();
        assert_eq!(floor, Some(2), "catch-up: {catch_up}");
    }
}

#[tokio::test]
async fn follower_import_without_the_parent_is_held_back() {
    let (f, gate) = v1();
    let mut orch = profile1_orchestrator(gate);
    let (hash, broadcast) = block_data(&f.block2, 2);
    orch.handle_block_data(bincode::serialize(&broadcast).unwrap()).await;
    assert!(!orch.pending_block_data.contains_key(&hash), "block 1 was never admitted");
}

#[tokio::test]
async fn sync_import_refuses_before_new_payload() {
    let (f, gate) = v1();
    let mut orch = profile1_orchestrator(gate);
    let mock = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    orch.el = Some(mock.clone());
    orch.async_finalize_fcu = false;

    let (hash1, broadcast) = block_data(&f.block1, 1);
    let mut broadcast_json = broadcast.clone();
    broadcast_json.payload_json = compress_payload(&broadcast.payload_json);
    assert!(orch.import_and_notify(broadcast_json).await, "V1 block 1 imports");
    assert_eq!(mock.new_payload_hashes(), vec![hash1]);

    for (name, header) in f.import_refusals() {
        let (_, mut broadcast) = block_data(&header, 2);
        broadcast.payload_json = compress_payload(&broadcast.payload_json);
        assert!(!orch.import_and_notify(broadcast).await, "{name}");
    }
    assert_eq!(mock.new_payload_hashes(), vec![hash1], "no refused header reached execution");

    // A sync block without its header is refused on Profile 1.
    let unknown = B256::repeat_byte(0x5a);
    let mut headerless = block_data(&f.block2, 2).1;
    headerless.block_hash = unknown;
    headerless.native_header_rlp = None;
    headerless.payload_json =
        compress_payload(&serde_json::to_vec(&test_execution_data(hash1, unknown)).unwrap());
    assert!(!orch.import_and_notify(headerless).await);
    assert_eq!(mock.new_payload_hashes(), vec![hash1]);
}

/// The catch-up import (reverse walk and range client) checks the header
/// before the payload is rebuilt. A valid V1 block passes the gate and goes
/// on to `new_payload` under its Profile-1 hash (the payload is a V3 payload
/// with the requests hash in its sidecar; the engine validator binds the
/// 24-element header back from the remembered encoding). No refused header
/// gets past the gate.
#[tokio::test]
async fn catchup_import_refuses_before_new_payload() {
    let (f, gate) = v1();
    let block1 = Profile1Header::decode(&f.block1).unwrap();
    let block2 = Profile1Header::decode(&f.block2).unwrap();
    let mut orch = profile1_orchestrator(gate);
    let mock = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    orch.el = Some(mock.clone());
    let source = n42_network::PeerId::random();
    let admitted = |orch: &ConsensusService, hash: B256| {
        orch.profile1.as_ref().unwrap().header(&hash).is_some()
    };

    // gov5 bodies decode only with the Profile-1 layout.
    let wire1 = gov5_wire_block(&f.block1, block1.header.beneficiary);
    assert!(n42_network::decode_gov5_block_rlp(&wire1).is_err());
    let decoded1 = orch.decode_wire_block(&wire1).unwrap();
    assert_eq!(decoded1.block_hash, block1.hash());
    let payload1 = crate::replay_import::build_gov5_gossip_execution_data(&decoded1).unwrap();
    assert_eq!(payload1.block_hash(), block1.hash());
    assert_eq!(
        payload1.sidecar.requests_hash(),
        Some(n42_chainspec::profile1::PROFILE1_REQUESTS_HASH)
    );
    assert!(
        orch.import_h2_v4_catchup_block(source, decoded1, 1, true)
            .await
    );
    assert!(
        admitted(&orch, block1.hash()),
        "V1 block 1 passes the header gate"
    );
    assert_eq!(mock.new_payload_hashes(), vec![block1.hash()]);

    let mut refused = 0;
    for (name, header) in f.import_refusals() {
        let Ok(decoded) = Profile1Header::decode(&header) else {
            // A layout refusal never decodes as a Profile-1 body.
            let wire = gov5_wire_block(&header, block2.header.beneficiary);
            assert!(orch.decode_wire_block(&wire).is_err(), "{name}");
            refused += 1;
            continue;
        };
        let block = n42_network::Gov5GossipBlock {
            block_hash: decoded.hash(),
            header: decoded.header.clone(),
            transactions: Vec::new(),
            rewards: Vec::new(),
            mobile_registry_root: Some(decoded.mobile_registry_root),
        };
        assert!(
            !orch
                .import_h2_v4_catchup_block(source, block, 2, true)
                .await,
            "{name}"
        );
        assert!(!admitted(&orch, decoded.hash()), "{name}");
        refused += 1;
    }
    assert_eq!(refused, 24);

    let wire2 = gov5_wire_block(&f.block2, block2.header.beneficiary);
    let decoded2 = orch.decode_wire_block(&wire2).unwrap();
    assert!(
        orch.import_h2_v4_catchup_block(source, decoded2, 2, true)
            .await
    );
    assert!(
        admitted(&orch, block2.hash()),
        "V1 block 2 passes the header gate"
    );
    assert_eq!(
        mock.new_payload_hashes(),
        vec![block1.hash(), block2.hash()],
        "only the two valid blocks reach new_payload"
    );
}

/// Rule 5e (iii): a fetched parent of the same view as its child is refused on
/// Profile 1, one below it is taken.
#[tokio::test]
async fn a_fetched_parent_lies_below_its_child_on_profile1() {
    let (f, _) = v1();
    let coinbase = Profile1Header::decode(&f.block2).unwrap().header.beneficiary;
    let at_view = |view: u64, number: u64, parent: B256| {
        let mut header = Profile1Header::decode(&f.block2).unwrap();
        header.header.number = number;
        header.header.parent_hash = parent;
        let mut extra = header.header.extra_data.to_vec();
        extra[4..12].copy_from_slice(&view.to_le_bytes());
        header.header.extra_data = extra.into();
        (header.hash(), gov5_wire_block(&header.encode(), coinbase))
    };
    for (parent_view, taken) in [(20, false), (19, true)] {
        let mut orch = profile1_orchestrator(v1().1);
        orch.el = Some(Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        )));
        let source = n42_network::PeerId::random();
        let number = orch.head_block_number;
        // The parent's own parent is missing too, so nothing is executed here.
        let (parent, parent_wire) = at_view(parent_view, number + 2, B256::repeat_byte(0x77));
        let (child, child_wire) = at_view(20, number + 3, parent);
        orch.remember_h2_v4_block_view(child, 21);
        orch.name_block(child, crate::orchestrator::unnamed::NamedBy::Certificate);
        orch.handle_h2_v4_gov5_block(source, child_wire, None).await;
        assert_eq!(orch.h2_v4_block_views.get(&parent), Some(&0));
        orch.handle_h2_v4_gov5_block(source, parent_wire, Some(parent)).await;
        let expected = if taken { parent_view } else { 0 };
        assert_eq!(orch.h2_v4_block_views.get(&parent), Some(&expected));
    }
}

/// AM27 (B4): the slot-grid checks hold on every orchestrator import path:
/// follower import (block data), sync import and the authenticated catch-up
/// import (reverse walk and range client). Off-grid and same-slot variants of
/// V1 block 2 never reach `new_payload`; on-grid and skip-slot ones do.
#[tokio::test]
async fn am27_slot_grid_is_checked_on_every_import_path() {
    let variants = crate::profile1_header::am27_block2_variants();
    assert_eq!(variants.iter().filter(|(_, _, admitted)| !admitted).count(), 4);

    // Follower import.
    let (f, gate) = v1();
    let mut orch = profile1_orchestrator(gate);
    let (_, broadcast) = block_data(&f.block1, 1);
    orch.handle_block_data(bincode::serialize(&broadcast).unwrap()).await;
    orch.drain_run_ends();
    for (name, header, admitted) in &variants {
        let (hash, broadcast) = block_data(header, 2);
        orch.handle_block_data(bincode::serialize(&broadcast).unwrap()).await;
        assert_eq!(orch.pending_block_data.contains_key(&hash), *admitted, "follower: {name}");
        assert_eq!(orch.profile1.as_ref().unwrap().header(&hash).is_some(), *admitted, "{name}");
    }

    // Sync import.
    let (f, gate) = v1();
    let mut orch = profile1_orchestrator(gate);
    let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    orch.el = Some(mock.clone());
    orch.async_finalize_fcu = false;
    let (hash1, mut broadcast) = block_data(&f.block1, 1);
    broadcast.payload_json = compress_payload(&broadcast.payload_json);
    assert!(orch.import_and_notify(broadcast).await);
    let mut expected = vec![hash1];
    for (name, header, admitted) in &variants {
        let (hash, mut broadcast) = block_data(header, 2);
        broadcast.payload_json = compress_payload(&broadcast.payload_json);
        assert_eq!(orch.import_and_notify(broadcast).await, *admitted, "sync: {name}");
        if *admitted {
            expected.push(hash);
        }
    }
    assert_eq!(mock.new_payload_hashes(), expected, "only grid-valid blocks reach execution");

    // Catch-up import (reverse walk and range client).
    let (f, gate) = v1();
    let mut orch = profile1_orchestrator(gate);
    let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    orch.el = Some(mock.clone());
    let source = n42_network::PeerId::random();
    let block1 = Profile1Header::decode(&f.block1).unwrap();
    let wire1 = gov5_wire_block(&f.block1, block1.header.beneficiary);
    let decoded1 = orch.decode_wire_block(&wire1).unwrap();
    assert!(
        orch.import_h2_v4_catchup_block(source, decoded1, 1, true)
            .await
    );
    let mut expected = vec![block1.hash()];
    for (name, header, admitted) in &variants {
        let decoded = Profile1Header::decode(header).unwrap();
        let wire = gov5_wire_block(header, decoded.header.beneficiary);
        let block = orch.decode_wire_block(&wire).unwrap();
        assert_eq!(
            orch.import_h2_v4_catchup_block(source, block, 2, true)
                .await,
            *admitted,
            "catch-up: {name}"
        );
        if *admitted {
            expected.push(decoded.hash());
        }
    }
    assert_eq!(mock.new_payload_hashes(), expected);
}

/// A17 (AM27): a Profile-1 leader builds only at its slot start and stamps
/// it, on the grid counted from genesis, after a timeout too.
#[tokio::test]
async fn am27_leader_waits_for_the_slot_and_stamps_its_start() {
    let (f, gate) = v1();
    let genesis_time = Profile1Header::decode(&f.vector["genesis"]["rlp"].as_str().map(|s| hex::decode(s).unwrap()).unwrap())
        .unwrap()
        .header
        .timestamp;
    let grid = gate.grid();
    assert_eq!(grid.genesis_time, genesis_time);
    let genesis_hash = f.vector["genesisHash"].as_str().unwrap().parse::<B256>().unwrap();
    let mut orch = profile1_orchestrator(gate);
    let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    orch.el = Some(mock.clone());
    orch.head_block_hash = genesis_hash;

    // The plan for a build on genesis right now: on G's grid, in the future
    // (V1's genesis is in 2026-11 ... the plan never goes back before now).
    let now_ms = u128::from(crate::now_unix_ms());
    let (stamp, start_ms) = orch.profile1_proposal_plan(genesis_hash, None).unwrap();
    assert!(grid.is_on_grid(stamp));
    assert!(stamp > genesis_time);
    assert!(start_ms >= now_ms && start_ms < now_ms + 8_000 + 50);

    // next_slot_boundary (the scheduled build) uses the same grid.
    let (boundary, delay) = orch.next_slot_boundary();
    assert!(grid.is_on_grid(boundary), "{boundary} is on G's grid");
    assert!(delay <= Duration::from_millis(8_000));

    // Payload attributes keep the slot stamp (no +1 bump off the grid), even
    // when the last committed timestamp is ahead of it.
    let committed = orch.last_committed_timestamp;
    orch.last_committed_timestamp = stamp + 3;
    let attrs = orch.build_payload_attributes(Some(stamp), B256::ZERO);
    assert_eq!(attrs.timestamp, stamp);
    orch.last_committed_timestamp = committed;

    // A build asked for mid-slot (a view entered after a timeout or a late
    // parent) does not start: it waits for the slot start, armed with the
    // grid stamp.
    let built_before = mock.build_parents().len();
    orch.do_trigger_payload_build(None).await;
    let (planned, _) = orch.profile1_proposal_plan(genesis_hash, None).unwrap();
    if u128::from(crate::now_unix_ms()) < start_ms {
        assert_eq!(mock.build_parents().len(), built_before, "no build before the slot start");
        assert!(orch.next_build_at.is_some());
        assert!(matches!(orch.next_slot_timestamp, Some(t) if t == stamp || t == planned));
    }
    // At the slot start the armed build runs and stamps exactly G + s·I.
    let armed = orch.next_slot_timestamp.take().unwrap_or(planned);
    orch.next_build_at = None;
    let wait = (u128::from(armed) * 1000).saturating_sub(u128::from(crate::now_unix_ms()));
    tokio::time::sleep(Duration::from_millis(wait as u64 + 5)).await;
    orch.do_trigger_payload_build(Some(armed)).await;
    assert_eq!(mock.build_parents().last(), Some(&genesis_hash));
    assert_eq!(mock.build_timestamps().last(), Some(&armed));
    assert!(grid.is_on_grid(armed));
    crate::profile1_header::check_profile1_import_time(armed, genesis_time, grid).unwrap();
}

#[tokio::test]
async fn round1_vote_waits_until_the_header_time_is_near() {
    let (f, gate) = v1();
    let vote_refusal = f.vector["refusals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|refusal| refusal["check"] == "vote")
        .unwrap()
        .clone();
    let now = vote_refusal["nowUnix"].as_u64().unwrap();
    let header = raw(&vote_refusal["rlp"]);
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, mut cmd_rx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_profile1_gate(gate.with_clock(vote_clock));
    let time = Profile1Header::decode(&header).unwrap().header.timestamp;
    // B4 live import shares the vote's bound: at the vector's clock the
    // header is more than 2 s ahead and live import refuses it, without
    // poisoning it; two seconds before its time it is imported.
    VOTE_CLOCK.store(now, Ordering::SeqCst);
    let (block1_hash, block1_data) = block_data(&f.block1, 1);
    orch.handle_block_data(bincode::serialize(&block1_data).unwrap()).await;
    orch.drain_run_ends();
    assert!(orch.pending_block_data.contains_key(&block1_hash));
    let (hash, broadcast) = block_data(&header, 2);
    orch.handle_block_data(bincode::serialize(&broadcast).unwrap())
        .await;
    assert!(
        !orch.pending_block_data.contains_key(&hash),
        "B4: live import refused"
    );
    VOTE_CLOCK.store(time - 2, Ordering::SeqCst);
    orch.handle_block_data(bincode::serialize(&broadcast).unwrap())
        .await;
    assert!(
        orch.pending_block_data.contains_key(&hash),
        "B4: imported at floor(now) + 2"
    );
    while cmd_rx.try_recv().is_ok() {}
    let block_hash = alloy_primitives::keccak256(&header);
    let vote = ConsensusMessage::Vote(Vote {
        view: 2,
        block_hash,
        voter: 0,
        signature: test_key(0x13).sign(b"test"),
    });

    // The vector's clock: the header is more than 2 s ahead, no vote leaves.
    VOTE_CLOCK.store(now, Ordering::SeqCst);
    orch.handle_engine_output(EngineOutput::SendToValidator(0, vote.clone())).await;
    assert!(cmd_rx.try_recv().is_err(), "B4: the Round-1 vote is held back");

    // Two seconds before the header's time the bound holds. AM38 item 6:
    // the vote also needs the proposal's justify view below the header view
    // (2), so the engine's record of it decides too.
    VOTE_CLOCK.store(time - 2, Ordering::SeqCst);
    orch.handle_engine_output(EngineOutput::SendToValidator(0, vote.clone())).await;
    assert!(cmd_rx.try_recv().is_err(), "AM38: no justify view recorded, no vote");
    orch.engine.note_round1_vote_justify_view(2, block_hash, 2);
    orch.handle_engine_output(EngineOutput::SendToValidator(0, vote.clone())).await;
    assert!(cmd_rx.try_recv().is_err(), "AM38: header view 2 <= justify view 2");
    orch.engine.note_round1_vote_justify_view(2, block_hash, 1);
    orch.handle_engine_output(EngineOutput::SendToValidator(0, vote)).await;
    assert!(matches!(cmd_rx.try_recv(), Ok(NetworkCommand::BroadcastConsensus(_))));

    // A vote for a block whose header was never admitted does not leave.
    let unknown = ConsensusMessage::Vote(Vote {
        view: 3,
        block_hash: B256::repeat_byte(0x77),
        voter: 0,
        signature: test_key(0x13).sign(b"test"),
    });
    orch.handle_engine_output(EngineOutput::SendToValidator(0, unknown)).await;
    assert!(cmd_rx.try_recv().is_err());
}

/// The same engine output on a chain without a profile is unchanged.
#[tokio::test]
async fn non_profile_votes_are_not_gated() {
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, mut cmd_rx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    let vote = ConsensusMessage::Vote(Vote {
        view: 1,
        block_hash: B256::repeat_byte(0x77),
        voter: 0,
        signature: test_key(0x13).sign(b"test"),
    });
    orch.handle_engine_output(EngineOutput::SendToValidator(0, vote)).await;
    assert!(matches!(cmd_rx.try_recv(), Ok(NetworkCommand::BroadcastConsensus(_))));
}

/// A Profile-1 header remembered in the native header registry: V1's
/// block 2 moved to `number` under `parent`, with `change` applied.
pub(super) fn remembered_header(number: u64, parent: B256, change: impl FnOnce(&mut Profile1Header)) -> Profile1Header {
    let (f, _) = v1();
    let mut header = Profile1Header::decode(&f.block2).unwrap();
    header.header.number = number;
    header.header.parent_hash = parent;
    change(&mut header);
    n42_consensus::remember_gov5_native_header(&header.encode());
    assert!(n42_consensus::remembered_profile1_header(&header.hash()).is_some());
    header
}

fn halted_orchestrator(
    gate: Profile1ImportGate,
) -> (
    ConsensusService,
    Arc<MockExecutionLayer>,
    Arc<crate::halt::Halt>,
    mpsc::Sender<NetworkEvent>,
) {
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, _prx) = make_test_network();
    let (net_event_tx, net_event_rx) = mpsc::channel(8192);
    let halt = Arc::new(crate::halt::Halt::in_memory());
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_profile1_gate(gate)
        .with_halt(halt.clone());
    let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    orch.el = Some(mock.clone());
    orch.async_finalize_fcu = false;
    (orch, mock, halt, net_event_tx)
}

/// E12 fault injection: a block committed by consensus whose carried state
/// root is not this node's result for its parent halts the node before it
/// imports, makes canonical, votes or builds anything, and the halted loop
/// processes nothing more.
#[tokio::test]
async fn e12_a_committed_block_with_wrong_carried_fields_halts() {
    let (_, gate) = v1();
    let (mut orch, mock, halt, net_event_tx) = halted_orchestrator(gate);
    let parent = B256::repeat_byte(0xe1);
    let header = remembered_header(41, parent, |header| {
        header.header.state_root = B256::repeat_byte(0xbd);
    });
    // This node's own result for the parent differs in the state root only.
    let mut own = n42_consensus::ExecutedFields::carried_by(&header.header);
    own.state_root = B256::repeat_byte(0x0d);
    n42_consensus::remember_executed_fields(parent, own).unwrap();
    let hash = header.hash();
    orch.pending_block_data
        .insert(hash, test_block_data(parent, hash, 7).into());

    orch.handle_engine_output(EngineOutput::BlockCommitted {
        view: 7,
        block_hash: hash,
        commit_qc: QuorumCertificate::genesis(),
        validator_changes: None,
    })
    .await;

    let evidence = halt.evidence().expect("halted");
    assert_eq!(evidence.view, 7);
    assert!(evidence.commit_qc.is_some(), "the commit QC is kept as evidence");
    match &evidence.reason {
        crate::halt::HaltReason::CarriedFields { block, parent: p, field, .. } => {
            assert_eq!((*block, *p, field.as_str()), (hash, parent, "stateRoot"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(orch.committed_block_count, 0, "the commit is not acted on");
    assert!(mock.new_payload_hashes().is_empty(), "nothing imported");
    assert!(mock.fcu_heads().is_empty(), "nothing made canonical");

    // The halted loop drops a proposal and engine output unprocessed and
    // ends only when its channels close.
    let (_, block) = block_data(&header.encode(), 8);
    net_event_tx
        .send(NetworkEvent::BlockAnnouncement {
            source: libp2p::PeerId::random(),
            data: bincode::serialize(&block).unwrap().into(),
        })
        .await
        .unwrap();
    drop(net_event_tx);
    tokio::time::timeout(Duration::from_secs(5), orch.run())
        .await
        .expect("the halted loop ends when its channels close");
    assert!(mock.new_payload_hashes().is_empty());
    assert!(mock.fcu_heads().is_empty());
    assert!(mock.build_parents().is_empty(), "nothing built");
}

/// E12: a block the import refused for its carried fields halts the node
/// when it is committed, with the import's evidence.
#[tokio::test]
async fn e12_a_committed_block_the_import_refused_halts() {
    let (_, gate) = v1();
    let (mut orch, mock, halt, _net_event_tx) = halted_orchestrator(gate);
    let hash = B256::repeat_byte(0xe2);
    let carried = n42_consensus::ExecutedFields {
        state_root: B256::repeat_byte(1),
        receipts_root: B256::repeat_byte(2),
        logs_bloom: Default::default(),
        gas_used: 21_000,
        requests_hash: n42_chainspec::profile1::PROFILE1_REQUESTS_HASH,
    };
    let expected = n42_consensus::ExecutedFields { gas_used: 42_000, ..carried };
    n42_consensus::record_carried_mismatch(
        hash,
        n42_consensus::CarriedMismatch {
            parent: B256::repeat_byte(0xe3),
            field: "gasUsed",
            carried,
            expected,
        },
    );
    orch.handle_engine_output(EngineOutput::BlockCommitted {
        view: 3,
        block_hash: hash,
        commit_qc: QuorumCertificate::genesis(),
        validator_changes: None,
    })
    .await;
    match halt.evidence().expect("halted").reason {
        crate::halt::HaltReason::CarriedFields { field, own, .. } => {
            assert_eq!(field, "gasUsed");
            assert_eq!(own["gasUsed"], 42_000);
        }
        other => panic!("{other:?}"),
    }
    assert!(mock.fcu_heads().is_empty());
}

/// E12: two committed blocks at one height halt the node; the first commit
/// alone does not.
#[tokio::test]
async fn e12_a_conflicting_commit_halts() {
    let (_, gate) = v1();
    let (mut orch, _mock, halt, _net_event_tx) = halted_orchestrator(gate);
    let parent = B256::repeat_byte(0xe4);
    let first = remembered_header(52, parent, |_| {});
    let second = remembered_header(52, parent, |header| header.header.timestamp += 1);
    for (view, header) in [(5, &first), (6, &second)] {
        let hash = header.hash();
        orch.pending_block_data
            .insert(hash, test_block_data(parent, hash, view).into());
        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view,
            block_hash: hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;
        assert_eq!(halt.is_halted(), view == 6, "view {view}");
    }
    assert_eq!(
        halt.evidence().unwrap().reason,
        crate::halt::HaltReason::ConflictingCommit {
            number: 52,
            committed: first.hash(),
            conflicting: second.hash(),
        }
    );
}

/// A single-validator engine restored in view 6 whose last committed QC (view
/// 5) names `hash`.
fn make_test_engine_committed_on(
    hash: B256,
) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    let sk = test_key(0x11);
    let set = ValidatorSet::new(
        &[ValidatorInfo {
            address: Address::with_last_byte(1),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        }],
        0,
    );
    let qc = QuorumCertificate {
        view: 5,
        block_hash: hash,
        ..QuorumCertificate::genesis()
    };
    let (output_tx, output_rx) = mpsc::channel(1024);
    let engine = ConsensusEngine::with_recovered_state(
        0,
        sk,
        EpochManager::new(set),
        60_000,
        120_000,
        output_tx,
        6,
        qc.clone(),
        qc,
        0,
        5,
    );
    (engine, output_rx)
}

/// E12 after a restart: the height record is seeded from the last committed
/// QC's block and its ancestors, so the first commit after the start halts
/// the node when it is a sibling of a committed block, and what was queued
/// behind it is not sent. A child of the committed block does not halt.
#[tokio::test]
async fn e12_the_first_commit_after_a_restart_is_checked_and_halts() {
    let grandparent = remembered_header(70, B256::repeat_byte(0xe7), |_| {});
    let committed = remembered_header(71, grandparent.hash(), |_| {});
    let child = remembered_header(72, committed.hash(), |_| {});
    let sibling = remembered_header(71, grandparent.hash(), |header| header.header.timestamp += 1);
    let old_sibling = remembered_header(70, B256::repeat_byte(0xe7), |header| {
        header.header.timestamp += 1;
    });
    for (next, halts) in [(&child, false), (&sibling, true), (&old_sibling, true)] {
        let (_, gate) = v1();
        let (engine, _engine_rx) = make_test_engine_committed_on(committed.hash());
        let network = Arc::new(MockConsensusNetwork::with_peers(Vec::new()));
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let (_output_tx, output_rx) = mpsc::channel(1024);
        let halt = Arc::new(crate::halt::Halt::in_memory());
        let mut orch =
            ConsensusService::new(engine, network.clone(), net_event_rx, output_rx)
                .with_profile1_gate(gate)
                .with_halt(halt.clone());
        orch.seed_committed_heights();
        let hash = next.hash();
        let tripped = orch.profile1_check_committed(6, hash, None);
        assert_eq!((tripped, halt.is_halted()), (halts, halts), "{hash}");
        if !halts {
            continue;
        }
        orch.handle_engine_output(EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(
            TimeoutMessage {
                view: 6,
                high_qc: QuorumCertificate::genesis(),
                sender: 0,
                signature: test_key(0x11).sign(b"queued"),
            },
        )))
        .await;
        assert!(network.broadcasts().is_empty(), "a halted node sends nothing");
    }
}

/// The start seeds the height record before its loop handles any commit.
#[tokio::test]
async fn e12_run_checks_a_queued_commit_against_the_chain_before_the_start() {
    let parent = B256::repeat_byte(0xe8);
    let committed = remembered_header(81, parent, |_| {});
    let sibling = remembered_header(81, parent, |header| header.header.timestamp += 1);
    let (_, gate) = v1();
    let (engine, _engine_rx) = make_test_engine_committed_on(committed.hash());
    let network = Arc::new(MockConsensusNetwork::with_peers(Vec::new()));
    let (net_event_tx, net_event_rx) = mpsc::channel(8192);
    let (output_tx, output_rx) = mpsc::channel(1024);
    let halt = Arc::new(crate::halt::Halt::in_memory());
    let orch = ConsensusService::new(engine, network, net_event_rx, output_rx)
        .with_profile1_gate(gate)
        .with_halt(halt.clone());
    output_tx
        .send(EngineOutput::BlockCommitted {
            view: 6,
            block_hash: sibling.hash(),
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await
        .unwrap();
    drop(output_tx);
    let ended = tokio::time::timeout(Duration::from_secs(5), orch.run()).await;
    assert!(halt.is_halted(), "the first commit after the start is checked");
    ended.expect("the halted loop ends when a channel closes");
    drop(net_event_tx);
}

/// A committed block that this node's execution refuses halts it, whatever the reason and
/// whichever comes first, the commit or the refusal.
#[tokio::test]
async fn e12_any_refusal_of_a_committed_block_halts() {
    for refused_first in [true, false] {
        let (_, gate) = v1();
        let halt = Arc::new(crate::halt::Halt::in_memory());
        let mut orch = profile1_orchestrator(gate).with_halt(halt.clone());
        let number = 90 + u64::from(refused_first);
        let block = remembered_header(number, B256::repeat_byte(0xe9), |_| {}).hash();
        let other = B256::repeat_byte(0xea);
        let refuse = |orch: &ConsensusService, hash| {
            orch.bad_blocks
                .insert_invalid_payload(hash, "wrong state root", "test")
        };
        refuse(&orch, other);
        orch.halt_for_a_refused_commit();
        assert!(!halt.is_halted(), "nobody committed it");
        if refused_first {
            refuse(&orch, block);
            orch.halt_for_a_refused_commit();
            assert!(!halt.is_halted());
            assert!(orch.profile1_check_committed(6, block, None));
        } else {
            assert!(!orch.profile1_check_committed(6, block, None));
            refuse(&orch, block);
            orch.halt_for_a_refused_commit();
        }
        match halt.evidence().expect("halted").reason {
            crate::halt::HaltReason::Unexecutable { block: found, error } => {
                assert_eq!(found, block);
                assert!(error.contains("wrong state root"));
            }
            other => panic!("{other:?}"),
        }
    }
}

/// Each turn of the loop looks at both before it takes the next event.
#[test]
fn e12_the_loop_looks_for_halts_before_the_next_event() {
    let code: String = include_str!("../mod.rs").split_whitespace().collect();
    assert!(code.contains(
        "loop{self.halt_for_the_own_key();self.halt_for_a_refused_commit();ifself.halted(){self.idle_halted().await;"
    ));
}

/// Off Profile 1 there is no halt latch: the same commit proceeds.
#[tokio::test]
async fn e12_needs_a_halt_latch() {
    let (_, gate) = v1();
    let mut orch = profile1_orchestrator(gate);
    let hash = B256::repeat_byte(0xe5);
    n42_consensus::record_carried_mismatch(
        hash,
        n42_consensus::CarriedMismatch {
            parent: B256::ZERO,
            field: "stateRoot",
            carried: n42_consensus::ExecutedFields::carried_by(&Default::default()),
            expected: n42_consensus::ExecutedFields::carried_by(&Default::default()),
        },
    );
    assert!(!orch.profile1_check_committed(1, hash, None));
}

/// E14: on Profile 1 the commit's forkchoice update makes the committed
/// block the head, its parent safe and the highest persisted ancestor
/// finalized; off Profile 1 all three are the committed block.
#[tokio::test]
async fn e14_commit_forkchoice_tags() {
    let p8 = B256::repeat_byte(0x48);
    let p9 = B256::repeat_byte(0x49);
    let head = remembered_header(10, p9, |header| header.header.gas_limit += 1).hash();
    for profile1 in [true, false] {
        let (_, gate) = v1();
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
            .with_profile1_gate(gate);
        if profile1 {
            let links = std::collections::HashMap::from([
                (head, (10u64, p9)),
                (p9, (9, p8)),
                (p8, (8, B256::repeat_byte(0x47))),
            ]);
            orch = orch.with_fcu_tags(crate::fcu_tags::ForkchoiceTags::new(
                move |hash| links.get(hash).copied(),
                move || Some((8, p8)),
            ));
        }
        let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
        orch.el = Some(mock.clone());
        orch.async_finalize_fcu = false;
        orch.head_block_hash = p9;
        orch.pending_block_data
            .insert(head, test_block_data(p9, head, 10).into());
        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view: 10,
            block_hash: head,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;
        orch.handle_commit_execution_timeout(10, head);
        if let Ok(Some((hash, view, outcome, ts))) =
            tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv()).await
        {
            orch.handle_import_done(hash, view, outcome, ts).await;
        }
        let states = mock.fcu_states();
        let expected = if profile1 { (head, p9, p8) } else { (head, head, head) };
        assert!(states.contains(&expected), "profile1={profile1}: {states:?}");
        if profile1 {
            assert!(
                states.iter().all(|(_, safe, finalized)| *safe != head && *finalized != head),
                "the committed head is never safe or finalized on Profile 1: {states:?}"
            );
        }
    }
}

/// A Profile-1 orchestrator over a mock execution layer whose E14 tags read
/// `links`, an empty persisted marker, the database tip `tip` and the stored
/// tags `floor` (reth's safe/finalized at boot).
fn tagged_orchestrator(
    links: std::collections::HashMap<B256, (u64, B256)>,
    tip: (u64, B256),
    floor: (Option<u64>, Option<u64>),
) -> (ConsensusService, Arc<MockExecutionLayer>, crate::fcu_tags::ForkchoiceTags) {
    let (_, gate) = v1();
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let tags = crate::fcu_tags::ForkchoiceTags::new(move |hash| links.get(hash).copied(), || None)
        .with_database_tip(move || Some(tip))
        .with_floor(floor.0, floor.1);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_profile1_gate(gate)
        .with_fcu_tags(tags.clone());
    let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    orch.el = Some(mock.clone());
    orch.async_finalize_fcu = false;
    (orch, mock, tags)
}

/// D3/D4 after a CP1 bundle start at P: reth already answers safe =
/// finalized = P (stored by the init), the startup update asserts nothing
/// below P, and the first commit's update carries safe and finalized at or
/// above P (finalized from reth's database tip, its persisted marker still
/// empty). No update ever names a tag below P.
#[tokio::test]
async fn e14_a_bundle_start_never_sends_tags_below_the_pivot() {
    const P: u64 = 40;
    let below = B256::repeat_byte(0x3f);
    let pivot = B256::repeat_byte(0x40);
    let next = remembered_header(P + 1, pivot, |header| header.header.gas_limit += 3).hash();
    let links = std::collections::HashMap::from([
        (next, (P + 1, pivot)),
        (pivot, (P, below)),
        (below, (P - 1, B256::repeat_byte(0x3e))),
    ]);
    let (mut orch, mock, tags) = tagged_orchestrator(links, (P, pivot), (Some(P), Some(P)));
    orch.head_block_hash = pivot;
    orch.head_block_number = P;

    orch.announce_startup_forkchoice_tags().await;
    assert!(mock.fcu_states().is_empty(), "E14 would name P-1: nothing is sent");
    assert_eq!(tags.floor(), (P, P));

    orch.pending_block_data
        .insert(next, test_block_data(pivot, next, 10).into());
    orch.handle_engine_output(EngineOutput::BlockCommitted {
        view: 10,
        block_hash: next,
        commit_qc: QuorumCertificate::genesis(),
        validator_changes: None,
    })
    .await;
    orch.handle_commit_execution_timeout(10, next);
    if let Ok(Some((hash, view, outcome, ts))) =
        tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv()).await
    {
        orch.handle_import_done(hash, view, outcome, ts).await;
    }
    let states = mock.fcu_states();
    assert_eq!(states.first(), Some(&(next, pivot, pivot)), "{states:?}");
    for (_, safe, finalized) in &states {
        assert!(*safe == B256::ZERO || *safe == pivot, "{states:?}");
        assert!(*finalized == B256::ZERO || *finalized == pivot, "{states:?}");
    }
}

/// D3c on a restart with nothing committed yet in this run: the startup
/// update names the restored head with its E14 tags (finalized from the
/// database tip), above the stored tags, so a node that never commits again
/// answers both tags from this run.
#[tokio::test]
async fn e14_the_startup_forkchoice_names_the_restored_head() {
    let p7 = B256::repeat_byte(0x57);
    let p8 = B256::repeat_byte(0x58);
    let p9 = B256::repeat_byte(0x59);
    let links = std::collections::HashMap::from([
        (p9, (9u64, p8)),
        (p8, (8, p7)),
        (p7, (7, B256::repeat_byte(0x56))),
    ]);
    let (mut orch, mock, tags) = tagged_orchestrator(links, (9, p9), (Some(7), Some(7)));
    orch.head_block_hash = p9;
    orch.announce_startup_forkchoice_tags().await;
    assert_eq!(mock.fcu_states(), vec![(p9, p8, p8)]);
    assert_eq!(tags.floor(), (8, 8));
}

/// D3c on a genesis start: genesis is head, safe and finalized. Off Profile
/// 1 (no tags) no startup update is sent.
#[tokio::test]
async fn e14_the_startup_forkchoice_on_a_genesis_start() {
    let genesis = B256::repeat_byte(0x60);
    let links = std::collections::HashMap::from([(genesis, (0u64, B256::ZERO))]);
    let (mut orch, mock, _tags) = tagged_orchestrator(links, (0, genesis), (None, None));
    orch.head_block_hash = genesis;
    orch.announce_startup_forkchoice_tags().await;
    assert_eq!(mock.fcu_states(), vec![(genesis, genesis, genesis)]);

    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let mut plain = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    plain.el = Some(mock.clone());
    plain.head_block_hash = genesis;
    plain.announce_startup_forkchoice_tags().await;
    assert!(mock.fcu_states().is_empty());
}

/// Phase B pitfall (design 3.6): with Round 1 cast on the check, a quorum
/// can commit a block before this node's import of it completes. The commit
/// is held, not re-imported beside the running import, and is finalised
/// when that import reports Valid.
#[tokio::test]
async fn phase_b_a_decide_before_the_import_is_queued() {
    let (_, gate) = v1();
    let (mut orch, mock, _halt, _net_event_tx) = halted_orchestrator(gate);
    let parent = B256::repeat_byte(0x61);
    let hash = B256::repeat_byte(0x62);
    orch.head_block_hash = parent;
    orch.pending_block_data
        .insert(hash, test_block_data(parent, hash, 4).into());
    let in_flight = EagerImportInFlight::enter(&orch.eager_imports_in_flight, hash);

    orch.handle_engine_output(EngineOutput::BlockCommitted {
        view: 4,
        block_hash: hash,
        commit_qc: QuorumCertificate::genesis(),
        validator_changes: None,
    })
    .await;
    orch.handle_commit_execution_timeout(4, hash);
    assert!(mock.new_payload_hashes().is_empty(), "no second import beside the running one");
    assert_ne!(orch.head_block_hash, hash, "not canonical before its import");

    drop(in_flight);
    orch.handle_eager_import_done(hash, 1, parent, 1, false, None).await;
    assert_eq!(orch.head_block_hash, hash, "finalised on the import's Valid");
    assert!(mock.fcu_heads().contains(&hash));
}

/// Phase B in the orchestrator: a check outcome becomes the engine event;
/// Retry and Unsupported leave the vote to the import.
#[tokio::test]
async fn phase_b_check_outcomes_reach_the_engine() {
    use crate::deferred_check::DeferredCheck;
    let (_, gate) = v1();
    let mut orch = profile1_orchestrator(gate);
    let (block, parent) = (B256::repeat_byte(0x71), B256::repeat_byte(0x70));
    orch.handle_deferred_check_done(block, parent, DeferredCheck::Retry("parent".into()));
    orch.handle_deferred_check_done(block, parent, DeferredCheck::Unsupported);
    orch.handle_deferred_check_done(block, parent, DeferredCheck::Refused("nonce".into()));
    orch.handle_deferred_check_done(block, parent, DeferredCheck::Checked);
    // The engine is not on Profile-1 vote rules in this harness; the calls
    // above must simply be accepted without output.
    assert!(orch.output_rx.try_recv().is_err());
}

/// An execution layer whose deferred check answers from a script.
pub(super) struct ScriptedCheck {
    outcomes: std::sync::Mutex<VecDeque<crate::deferred_check::DeferredCheck>>,
    checked: std::sync::Mutex<Vec<B256>>,
}

impl ScriptedCheck {
    pub(super) fn new(outcomes: Vec<crate::deferred_check::DeferredCheck>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: std::sync::Mutex::new(outcomes.into()),
            checked: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub(super) fn checked(&self) -> Vec<B256> {
        self.checked.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ExecutionLayer for ScriptedCheck {
    async fn new_payload(
        &self,
        _payload: ExecutionData,
    ) -> Result<PayloadStatus, crate::el::ElError> {
        Ok(PayloadStatus::from_status(PayloadStatusEnum::Valid))
    }

    async fn fork_choice_updated(
        &self,
        _state: ForkchoiceState,
    ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
        Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
    }

    async fn fork_choice_updated_with_attrs(
        &self,
        _state: ForkchoiceState,
        _attrs: PayloadAttributes,
    ) -> Result<ForkchoiceUpdated, crate::el::ElError> {
        Ok(ForkchoiceUpdated::from_status(PayloadStatusEnum::Valid))
    }

    async fn resolve_payload(
        &self,
        _id: PayloadId,
        _kind: crate::el::ResolveKind,
    ) -> Option<Result<crate::el::BuiltBlock, crate::el::ElError>> {
        None
    }

    async fn deferred_check(
        &self,
        payload: &ExecutionData,
    ) -> crate::deferred_check::DeferredCheck {
        self.checked.lock().unwrap().push(payload.payload.block_hash());
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| crate::deferred_check::DeferredCheck::Retry("script ended".into()))
    }

    fn runs_deferred_check(&self) -> bool {
        true
    }
}

fn retry_report(parent: B256, hash: B256, reruns: u8) -> DeferredCheckDone {
    DeferredCheckDone {
        hash,
        parent,
        outcome: crate::deferred_check::DeferredCheck::Retry("parent result not filed".into()),
        payload: Some(test_execution_data(parent, hash)),
        reruns,
    }
}

/// The next deferred check report, or a failure after five seconds (a
/// re-run that never starts must fail the test, not hang it).
async fn next_check_report(orch: &mut ConsensusService) -> DeferredCheckDone {
    tokio::time::timeout(Duration::from_secs(5), orch.deferred_check_rx.recv())
        .await
        .expect("the retried check runs again")
        .unwrap()
}

/// Gap 1 in the orchestrator: a check that answered Retry runs again when
/// its parent's import completes, and its new verdict reaches the engine
/// path; a Retry reported after that import runs again at once; the
/// re-runs are bounded.
#[tokio::test]
async fn gap1_a_retried_check_runs_again_once_its_parent_imports() {
    use crate::deferred_check::DeferredCheck;
    let (_, gate) = v1();
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let el = ScriptedCheck::new(vec![
        DeferredCheck::Checked,
        DeferredCheck::Refused("nonce".into()),
    ]);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    orch.el = Some(el.clone());
    let mut orch = orch.with_profile1_gate(gate);

    // Import-first order: the Retry waits for the parent.
    let (parent, block) = (B256::repeat_byte(0x80), B256::repeat_byte(0x81));
    orch.handle_deferred_check_report(retry_report(parent, block, 0));
    orch.rerun_deferred_checks_after(B256::repeat_byte(0x7f));
    tokio::task::yield_now().await;
    assert!(el.checked().is_empty(), "not re-run before its parent imports");
    assert_eq!(orch.deferred_check_retries.len(), 1);
    orch.rerun_deferred_checks_after(parent);
    let done = next_check_report(&mut orch).await;
    assert_eq!((done.hash, done.parent, done.reruns), (block, parent, 1));
    assert!(matches!(done.outcome, DeferredCheck::Checked));
    assert_eq!(el.checked(), vec![block]);
    assert!(orch.deferred_check_retries.is_empty());
    orch.handle_deferred_check_report(done);

    // Check-after-import order: the parent imported before the Retry
    // landed; the check runs again at once.
    let (parent, block) = (B256::repeat_byte(0x90), B256::repeat_byte(0x91));
    orch.rerun_deferred_checks_after(parent);
    orch.handle_deferred_check_report(retry_report(parent, block, 0));
    let done = next_check_report(&mut orch).await;
    assert_eq!((done.hash, done.reruns), (block, 1));
    assert!(matches!(done.outcome, DeferredCheck::Refused(_)));
    assert!(orch.deferred_check_retries.is_empty());

    // Bounded: a check out of re-runs is neither kept nor run again.
    let (parent, block) = (B256::repeat_byte(0xa0), B256::repeat_byte(0xa1));
    orch.handle_deferred_check_report(retry_report(parent, block, MAX_DEFERRED_CHECK_RERUNS));
    orch.rerun_deferred_checks_after(parent);
    tokio::task::yield_now().await;
    assert!(orch.deferred_check_retries.is_empty());
    assert!(orch.deferred_check_rx.try_recv().is_err());
    assert_eq!(el.checked().len(), 2);
}

/// Every report until none arrives for half a second, each handled as the
/// loop handles it; returns how many came.
async fn drain_check_reports(orch: &mut ConsensusService) -> usize {
    let mut reports = 0;
    while let Ok(Some(done)) =
        tokio::time::timeout(Duration::from_millis(500), orch.deferred_check_rx.recv()).await
    {
        reports += 1;
        orch.handle_deferred_check_report(done);
    }
    reports
}

/// The re-run cap is per block, not per chain of reports. Two reports of
/// the same block (a second first run after its block data came again, or
/// a late report of an earlier run) used to start a re-run each: two
/// concurrent re-runs, each counting its own 3 (6 in all). A kept Retry
/// was replaced by the newer report and its count, which restarted the
/// cap. A Retry that lands after the block's definite verdict (a stale
/// run) used to be run again too.
#[tokio::test]
async fn gap1_the_rerun_cap_holds_per_block_across_concurrent_reports() {
    use crate::deferred_check::DeferredCheck;
    let (_, gate) = v1();
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    // An empty script: every run answers Retry.
    let el = ScriptedCheck::new(Vec::new());
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    orch.el = Some(el.clone());
    let mut orch = orch.with_profile1_gate(gate);

    // The parent imported; two first-run Retries of the block land, the
    // second while the re-run started by the first is still running.
    let (parent, block) = (B256::repeat_byte(0xc0), B256::repeat_byte(0xc1));
    orch.rerun_deferred_checks_after(parent);
    orch.handle_deferred_check_report(retry_report(parent, block, 0));
    orch.handle_deferred_check_report(retry_report(parent, block, 0));
    drain_check_reports(&mut orch).await;
    assert_eq!(
        el.checked().len(),
        usize::from(MAX_DEFERRED_CHECK_RERUNS),
        "at most {MAX_DEFERRED_CHECK_RERUNS} re-runs of one block"
    );
    // Out of re-runs: a further first-run Retry of the block does not
    // start a new count.
    orch.handle_deferred_check_report(retry_report(parent, block, 0));
    assert_eq!(drain_check_reports(&mut orch).await, 0);

    // A kept Retry is not reset by a later report with a lower count.
    let (parent, block) = (B256::repeat_byte(0xd0), B256::repeat_byte(0xd1));
    let before = el.checked().len();
    orch.handle_deferred_check_report(retry_report(parent, block, MAX_DEFERRED_CHECK_RERUNS - 1));
    orch.handle_deferred_check_report(retry_report(parent, block, 0));
    assert_eq!(orch.deferred_check_retries.len(), 1);
    orch.rerun_deferred_checks_after(parent);
    drain_check_reports(&mut orch).await;
    assert_eq!(el.checked().len() - before, 1, "one re-run left, not a fresh three");

    // A Retry that lands after the block's definite verdict is stale: it
    // is neither kept nor run again.
    let (parent, block) = (B256::repeat_byte(0xe0), B256::repeat_byte(0xe1));
    let before = el.checked().len();
    orch.handle_deferred_check_report(DeferredCheckDone {
        outcome: DeferredCheck::Checked,
        ..retry_report(parent, block, 0)
    });
    orch.handle_deferred_check_report(retry_report(parent, block, 0));
    assert!(orch.deferred_check_retries.is_empty());
    orch.rerun_deferred_checks_after(parent);
    assert_eq!(drain_check_reports(&mut orch).await, 0);
    assert_eq!(el.checked().len(), before);
}

/// Unsupported keeps today's rule: an execution layer without the check
/// leaves the engine releasing the vote on the import; one that runs it
/// makes the engine wait for the verdict. Off Profile 1 no Retry is kept.
#[tokio::test]
async fn gap1_the_verdict_wait_follows_the_execution_layer() {
    let new_orch = || {
        let (engine, output_rx) = make_test_engine();
        let (network, _cmd_rx, _prx) = make_test_network();
        let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
        ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
    };
    let gate = || v1().1;
    let orch = new_orch().with_profile1_gate(gate());
    assert!(!orch.engine.round1_check_required(), "no execution layer");

    let mut orch = new_orch();
    orch.el = Some(Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    )));
    let orch = orch.with_profile1_gate(gate());
    assert!(!orch.engine.round1_check_required(), "Unsupported: today's rule");

    let mut orch = new_orch();
    orch.el = Some(ScriptedCheck::new(Vec::new()));
    let orch = orch.with_profile1_gate(gate());
    assert!(orch.engine.round1_check_required());

    let mut native = new_orch();
    let (parent, block) = (B256::repeat_byte(0xb0), B256::repeat_byte(0xb1));
    native.handle_deferred_check_report(retry_report(parent, block, 0));
    assert!(native.deferred_check_retries.is_empty(), "no Profile 1, nothing kept");
}

/// gov5's V6 messages (every consensus message kind) in the engine's form.
fn v6_messages() -> Vec<ConsensusMessage> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V6/consensus_messages_v6.json");
    let json: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let identity = n42_network::h2_v4::H2V4ChainIdentity {
        chain_id: json["chainId"].as_u64().unwrap(),
        genesis_hash: json["genesisHash"].as_str().unwrap().parse().unwrap(),
    };
    json["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| {
            let envelope =
                n42_network::h2_v4::decode_gossip(&raw(&message["gossipSnappy"]), identity).unwrap();
            n42_network::consensus_from_h2_v4(envelope).unwrap()
        })
        .collect()
}

/// A follower (AM6) on Profile 1 with an H2-v4 transport, the halt latch
/// and a recording network under its follower wrapper.
fn follower_orchestrator(
    gate: Profile1ImportGate,
) -> (ConsensusService, MockConsensusNetwork, Arc<MockExecutionLayer>, Arc<crate::halt::Halt>) {
    let (engine, output_rx) = make_test_engine();
    let network = MockConsensusNetwork::default();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let halt = Arc::new(crate::halt::Halt::in_memory());
    let mut orch = ConsensusService::new(engine, Arc::new(network.clone()), net_event_rx, output_rx)
        .with_h2_v4_participant(test_h2_identity())
        .with_profile1_gate(gate)
        .with_halt(halt.clone())
        .with_follower();
    let mock = Arc::new(MockExecutionLayer::new(PayloadStatusEnum::Valid, PayloadStatusEnum::Valid));
    orch.el = Some(mock.clone());
    orch.async_finalize_fcu = false;
    (orch, network, mock, halt)
}

fn assert_nothing_published(network: &MockConsensusNetwork) {
    assert!(network.broadcasts().is_empty(), "{:?}", network.broadcasts());
    assert!(network.h2_v4_broadcasts().is_empty(), "{:?}", network.h2_v4_broadcasts());
    assert!(network.direct_messages().is_empty(), "{:?}", network.direct_messages());
}

/// AM6 guard: whatever the engine (or any other caller) asks, a follower
/// publishes no vote, commit vote, timeout, NewView, proposal, QC or Decide,
/// and never builds; requests it needs to follow (range fetch) still leave.
#[tokio::test]
async fn follower_publishes_no_consensus_message() {
    let (_, gate) = v1();
    let (mut orch, network, mock, _halt) = follower_orchestrator(gate);
    assert!(orch.is_follower());
    assert_eq!(
        orch.range_catchup.mode(),
        crate::range_catchup::AnchorMode::Enforce,
        "Profile 1 range catch-up enforces anchors (§3)"
    );
    let messages = v6_messages();
    let kinds: std::collections::BTreeSet<_> =
        messages.iter().map(crate::net_port::consensus_message_kind).collect();
    assert_eq!(kinds.len(), 7, "every message kind: {kinds:?}");
    for message in messages {
        orch.handle_engine_output(EngineOutput::BroadcastMessage(message.clone())).await;
        orch.handle_engine_output(EngineOutput::SendToValidator(0, message.clone())).await;
        // The network wrapper refuses the same messages on its own.
        orch.broadcast_engine_consensus(message.clone()).unwrap();
        orch.broadcast_via_rotor(message.clone());
        orch.network.send_direct(libp2p::PeerId::random(), message.clone()).unwrap();
        orch.network.broadcast_consensus(message).unwrap();
    }
    assert!(orch.pending_vote_resend.is_none(), "no vote kept for a resend");
    orch.network.announce_block_reliable(vec![1]).await.unwrap();
    orch.network.broadcast_gov5_block_reliable(vec![1]).await.unwrap();
    orch.network.broadcast_blob_sidecar(vec![1]).unwrap();
    orch.do_trigger_payload_build(None).await;
    assert!(mock.build_parents().is_empty(), "a follower never builds");
    assert_nothing_published(&network);

    let peer = libp2p::PeerId::random();
    orch.network.request_gov5_range(peer, 1, 8).unwrap();
    assert_eq!(network.range_requests.lock().unwrap().as_slice(), &[(peer, 1, 8)]);
}

/// AM6 follower on a Profile-1 chain: it imports and makes canonical the
/// blocks the validators commit, each carrying its parent's result equal to
/// this node's own (A10), then halts (E12) on a committed block whose carried
/// state root is not its own result for the parent, importing nothing more.
/// It publishes nothing throughout.
#[tokio::test]
async fn follower_imports_a_profile1_chain_and_halts_on_a_tampered_carried_field() {
    let (_, gate) = v1();
    let (mut orch, network, mock, halt) = follower_orchestrator(gate);
    let genesis = B256::repeat_byte(0xf0);
    orch.head_block_hash = genesis;
    let mut parent = genesis;
    let mut chain = Vec::new();
    for number in 71..=74u64 {
        let header = remembered_header(number, parent, |header| {
            header.header.gas_limit += number;
        });
        // This node's own execution of the parent is what the child carries.
        n42_consensus::remember_executed_fields(
            parent,
            n42_consensus::ExecutedFields::carried_by(&header.header),
        )
        .unwrap();
        chain.push(header.hash());
        parent = header.hash();
    }
    for (view, hash) in (20u64..).zip(chain.iter().copied()) {
        let parent = orch.head_block_hash;
        orch.pending_block_data.insert(hash, test_block_data(parent, hash, view).into());
        orch.handle_engine_output(EngineOutput::BlockCommitted {
            view,
            block_hash: hash,
            commit_qc: QuorumCertificate::genesis(),
            validator_changes: None,
        })
        .await;
        orch.handle_commit_execution_timeout(view, hash);
        if let Ok(Some((hash, view, outcome, ts))) =
            tokio::time::timeout(Duration::from_secs(2), orch.import_done_rx.recv()).await
        {
            orch.handle_import_done(hash, view, outcome, ts).await;
        }
        assert_eq!(orch.head_block_hash, hash, "view {view}: committed and canonical");
    }
    assert!(!halt.is_halted());
    assert_eq!(mock.new_payload_hashes(), chain, "every block imported, in order");
    for hash in &chain {
        assert!(mock.fcu_heads().contains(hash));
    }

    // The next committed block carries a state root that is not this node's
    // own result for its parent.
    let tampered = remembered_header(75, parent, |header| {
        header.header.state_root = B256::repeat_byte(0xbd);
    });
    let mut own = n42_consensus::ExecutedFields::carried_by(&tampered.header);
    own.state_root = B256::repeat_byte(0x0d);
    n42_consensus::remember_executed_fields(parent, own).unwrap();
    let hash = tampered.hash();
    orch.pending_block_data.insert(hash, test_block_data(parent, hash, 30).into());
    orch.handle_engine_output(EngineOutput::BlockCommitted {
        view: 30,
        block_hash: hash,
        commit_qc: QuorumCertificate::genesis(),
        validator_changes: None,
    })
    .await;
    match halt.evidence().expect("E12 halt").reason {
        crate::halt::HaltReason::CarriedFields { block, field, .. } => {
            assert_eq!((block, field.as_str()), (hash, "stateRoot"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(mock.new_payload_hashes(), chain, "the tampered block is not imported");
    assert_eq!(orch.head_block_hash, parent, "nor made canonical");
    assert_nothing_published(&network);
}

/// A whole-set kill can leave the consensus snapshot's execution-validated
/// head one block below reth's persisted head; startup then recovers the
/// consensus head to the snapshot's block and seeds the header gate there
/// (here: genesis). V1 block 1 is persisted by reth and still journalled;
/// block 2, its child, is the locked block reth lost. The replay treats
/// block 1 as a known parent, so the gate must hold its header too, or it
/// refuses block 2 (`parent_unknown`) and the node stops on restart.
#[tokio::test]
async fn journal_replay_admits_a_child_of_a_persisted_block_above_the_seeded_head() {
    use crate::block_journal::{BLOCK_JOURNAL_FILE, BlockJournal, Durability, FnPersistedChain};

    let (f, gate) = v1();
    let genesis = gate.identity().genesis_hash;
    let block1 = alloy_primitives::keccak256(&f.block1);
    let block2 = alloy_primitives::keccak256(&f.block2);
    let data = |header: &[u8], parent: B256, hash: B256, number: u64, view: u64| {
        let payload_json =
            serde_json::to_vec(&test_execution_data_at_number(parent, hash, number)).unwrap();
        Arc::new(
            bincode::serialize(&BlockDataBroadcast {
                block_hash: hash,
                view,
                payload_json,
                timestamp: 1,
                execution_output: None,
                leader_ready_unix_ms: 0,
                native_header_rlp: Some(header.to_vec()),
            })
            .unwrap(),
        )
    };
    let persisted = |chain: Vec<B256>| -> Arc<dyn crate::block_journal::PersistedChain> {
        let len = chain.len() as u64;
        Arc::new(FnPersistedChain::new(
            move || len.checked_sub(1),
            move |number| chain.get(number as usize).copied(),
        ))
    };

    // Before the kill: blocks 1 and 2 journalled while only genesis was
    // persisted (block 2's R2 vote made both durable).
    let dir = tempfile::tempdir().unwrap();
    {
        let (journal, _) = BlockJournal::open(dir.path().join(BLOCK_JOURNAL_FILE)).unwrap();
        journal.set_persisted_chain(persisted(vec![genesis]));
        journal.stage_data(block1, 1, data(&f.block1, genesis, block1, 1, 1));
        journal.stage_data(block2, 2, data(&f.block2, block1, block2, 2, 2));
        assert!(matches!(
            journal.ensure_durable(block2).unwrap(),
            Durability::Durable(_)
        ));
    }

    // After the restart: reth persisted block 1; the gate knows genesis only.
    let (journal, _) = BlockJournal::open(dir.path().join(BLOCK_JOURNAL_FILE)).unwrap();
    journal.set_persisted_chain(persisted(vec![genesis, block1]));
    let (engine, output_rx) = make_test_engine_locked_on(block2);
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    let mock_el = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Valid,
    ));
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_block_journal(Arc::new(journal))
        .with_profile1_gate(gate);
    orch.el = Some(mock_el.clone());
    orch.head_block_hash = block1;
    orch.head_block_number = 1;
    assert!(orch.profile1.as_ref().unwrap().header(&block1).is_none());

    let replayed = orch
        .replay_block_journal()
        .await
        .unwrap_or_else(|failure| panic!("{failure}"));
    assert_eq!(replayed, 1);
    assert_eq!(mock_el.new_payload_hashes(), vec![block2]);
    let gate = orch.profile1.as_ref().unwrap();
    assert!(gate.header(&block1).is_some(), "the persisted block's header is held");
    assert!(gate.header(&block2).is_some(), "the locked block is admitted");

    // Neither the gate nor a store has block 1: the journal's copy serves.
    let (_, fresh) = v1();
    orch.profile1 = Some(fresh.with_stored(|_| None));
    assert!(orch.profile1_admit_hash(block2, Some(&f.block2), "test"));
    // Without a journal the parent stays unknown.
    let (_, fresh) = v1();
    orch.profile1 = Some(fresh.with_stored(|_| None));
    orch.block_journal = None;
    assert!(!orch.profile1_admit_hash(block2, Some(&f.block2), "test"));
}

/// A leader votes on its own block while the walk to the QC's block stops at a
/// header that is not here.
#[tokio::test]
async fn a_leader_admits_its_own_block_with_a_gap_below_the_parent() {
    let chain = crate::profile1_reth_gate::tests::stalled_chain(5);
    let tip = chain[4].encode();
    let (f, gate) = v1();
    let mut orch = profile1_orchestrator(v1().1);

    let key = (0..4)
        .map(|index| {
            let bytes: [u8; 32] = raw(&f.vector["validators"][index]["blsSecretKey"])
                .try_into()
                .unwrap();
            n42_primitives::BlsSecretKey::from_bytes(&bytes).unwrap()
        })
        .find(|key| chain[4].verify_seal(&key.public_key()).is_ok())
        .expect("a validator sealed it");
    n42_consensus::remember_gov5_native_header(&tip);
    let mut gate = gate.with_stored(|_| None).with_seal_key(Arc::new(key));
    gate.seed(chain[3].clone());
    orch.profile1 = Some(gate);
    orch.profile1_vote_allowed(chain[4].hash(), 5);
    assert!(orch.profile1.as_ref().unwrap().header(&chain[4].hash()).is_some());
}

/// VIEW 816 (mx7702b): the live proposal block reached execution through
/// the catch-up importer (its certified parent had been buffered as reverse
/// ancestry, so the release carried both) and never got the deferred check
/// the Profile-1 Round-1 vote needs; the vote waited until the view timed
/// out. The catch-up importer now runs the check for a block of the current
/// view that no CommitQC names, and its verdict comes back like a follower
/// import's. A commit-covered block gets no vote and is not checked.
#[tokio::test]
async fn view816_catchup_import_runs_the_deferred_check_for_the_live_block() {
    use crate::deferred_check::DeferredCheck;
    let (f, gate) = v1();
    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, _prx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let el = ScriptedCheck::new(vec![DeferredCheck::Checked]);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx);
    orch.el = Some(el.clone());
    let mut orch = orch.with_profile1_gate(gate);
    let source = n42_network::PeerId::random();
    // Below the current view would never be voted; this block is covered.
    let view = orch.engine.current_view().max(1);

    // A commit-covered catch-up block: imported, not checked.
    let block1 = Profile1Header::decode(&f.block1).unwrap();
    let wire1 = gov5_wire_block(&f.block1, block1.header.beneficiary);
    let decoded1 = orch.decode_wire_block(&wire1).unwrap();
    assert!(orch.import_h2_v4_catchup_block(source, decoded1, view, true).await);
    tokio::task::yield_now().await;
    assert!(orch.deferred_check_rx.try_recv().is_err());
    assert!(el.checked().is_empty(), "a committed block needs no Round-1 check");

    // The live proposal block of the current view, no CommitQC yet: the
    // check runs beside the import and reports a definite verdict.
    let block2 = Profile1Header::decode(&f.block2).unwrap();
    let wire2 = gov5_wire_block(&f.block2, block2.header.beneficiary);
    let decoded2 = orch.decode_wire_block(&wire2).unwrap();
    // The live block's view is the engine's current view (VIEW 816).
    let view2 = orch.engine.current_view();
    assert!(view2 >= 1);
    assert!(orch.import_h2_v4_catchup_block(source, decoded2, view2, false).await);
    let done = tokio::time::timeout(Duration::from_secs(5), orch.deferred_check_rx.recv())
        .await
        .expect("the catch-up import runs the deferred check")
        .unwrap();
    assert_eq!((done.hash, done.parent, done.reruns), (block2.hash(), block1.hash(), 0));
    assert!(matches!(done.outcome, DeferredCheck::Checked));
    assert_eq!(el.checked(), vec![block2.hash()]);
    orch.handle_deferred_check_report(done);

    // Its verdict is filed: a second delivery of the same block does not
    // check it again.
    let decoded2 = orch.decode_wire_block(&wire2).unwrap();
    assert!(orch.import_h2_v4_catchup_block(source, decoded2, view2, false).await);
    tokio::task::yield_now().await;
    assert!(orch.deferred_check_rx.try_recv().is_err());
    assert_eq!(el.checked().len(), 1);
}

/// Re-encodes a header with element 20 (parentBeaconRoot, `root`) written as
/// the empty string, which a nilable-pointer decoder reads as "absent".
fn with_empty_parent_beacon_root(encoded: &[u8], root: B256) -> Vec<u8> {
    use alloy_rlp::Decodable;
    let mut payload = encoded;
    alloy_rlp::Header::decode(&mut payload).unwrap();
    let mut element = vec![0xa0];
    element.extend_from_slice(root.as_slice());
    let at: Vec<usize> = payload
        .windows(element.len())
        .enumerate()
        .filter_map(|(at, window)| (window == element).then_some(at))
        .collect();
    assert_eq!(at.len(), 1, "the root names element 20 only");
    let mut changed = payload[..at[0]].to_vec();
    changed.push(alloy_rlp::EMPTY_STRING_CODE);
    changed.extend_from_slice(&payload[at[0] + element.len()..]);
    let mut out = Vec::new();
    alloy_rlp::Header {
        list: true,
        payload_length: changed.len(),
    }
    .encode(&mut out);
    out.extend_from_slice(&changed);
    // Every other element still decodes: only element 20 is at fault.
    let error = Profile1Header::decode(&out).unwrap_err().to_string();
    assert!(error.contains("parentBeaconBlockRoot"), "{error}");
    assert!(B256::decode(&mut &[alloy_rlp::EMPTY_STRING_CODE][..]).is_err());
    out
}

/// From the block's arrival to the Round-1 vote: a header with an empty
/// parentBeaconRoot, and one whose embedded QC is a genuine commit-domain
/// quorum for view 0 over an ancestor, are refused on import and no vote for
/// them leaves. The same header with a full root and a view-1 QC passes both.
#[tokio::test]
async fn an_empty_beacon_root_and_a_signed_view_0_qc_are_refused_before_the_vote() {
    let (f, gate) = v1();
    let (_, config, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
    let identity = n42_network::h2_v4::H2V4ChainIdentity {
        chain_id: config.chain_id,
        genesis_hash: genesis.hash(),
    };
    let key = |index: usize| {
        let bytes: [u8; 32] = raw(&f.vector["validators"][index]["blsSecretKey"])
            .try_into()
            .unwrap();
        n42_primitives::BlsSecretKey::from_bytes(&bytes).unwrap()
    };
    let qc = |view: u64, block_hash: B256| {
        let message =
            n42_network::h2_v4::commit_signing_message(identity, view, block_hash, B256::ZERO);
        let signatures: Vec<_> = (0..3)
            .map(|index| key(index).sign_h2_v4(&message))
            .collect();
        n42_network::h2_wire::encode_h2_qc(&n42_network::h2_wire::H2QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(
                &signatures.iter().collect::<Vec<_>>(),
            )
            .unwrap()
            .to_bytes()
            .to_vec(),
            signers_bitmap: vec![4, 0, 0b111],
        })
        .unwrap()
    };
    let block1 = Profile1Header::decode(&f.block1).unwrap();
    let block2 = Profile1Header::decode(&f.block2).unwrap();
    let signer = f.vector["headers"][1]["signerIndex"].as_u64().unwrap() as usize;
    let root = B256::repeat_byte(0xbe);
    let sealed = |qc: &[u8]| {
        let mut header = block2.clone();
        header.header.parent_beacon_block_root = Some(root);
        header.header.extra_data = n42_chainspec::profile1::profile1_extra(2, qc);
        header.seal(&key(signer)).unwrap();
        header.encode()
    };
    let control = sealed(&qc(1, block1.hash()));
    let cases = [
        ("control", control.clone(), true),
        (
            "empty parentBeaconRoot",
            with_empty_parent_beacon_root(&control, root),
            false,
        ),
        (
            "signed view-0 QC over genesis",
            sealed(&qc(0, genesis.hash())),
            false,
        ),
        (
            "signed view-0 QC over block 1",
            sealed(&qc(0, block1.hash())),
            false,
        ),
    ];

    let (engine, output_rx) = make_test_engine();
    let (network, _cmd_rx, mut cmd_rx) = make_test_network();
    let (_net_event_tx, net_event_rx) = mpsc::channel(8192);
    let mut orch = ConsensusService::new(engine, Arc::new(network), net_event_rx, output_rx)
        .with_profile1_gate(gate);
    let (_, first) = block_data(&f.block1, 1);
    orch.handle_block_data(bincode::serialize(&first).unwrap())
        .await;
    orch.drain_run_ends();
    for (name, header, admitted) in cases {
        let (hash, broadcast) = block_data(&header, 2);
        orch.handle_block_data(bincode::serialize(&broadcast).unwrap())
            .await;
        assert_eq!(
            orch.pending_block_data.contains_key(&hash),
            admitted,
            "{name}"
        );
        while cmd_rx.try_recv().is_ok() {}
        orch.engine.note_round1_vote_justify_view(2, hash, 1);
        let vote = ConsensusMessage::Vote(Vote {
            view: 2,
            block_hash: hash,
            voter: 0,
            signature: test_key(0x13).sign(b"test"),
        });
        orch.handle_engine_output(EngineOutput::SendToValidator(0, vote))
            .await;
        let sent = matches!(cmd_rx.try_recv(), Ok(NetworkCommand::BroadcastConsensus(_)));
        assert_eq!(sent, admitted, "{name}");
    }
}

/// A header may carry a CommitQC of any block below: it is taken live and by the
/// catch-up, and the vote checks know it. A certificate that doesn't verify is
/// refused at any depth, one of another branch where the walk shows it.
#[tokio::test]
async fn a_header_with_a_commit_qc_far_below_its_parent_is_admitted() {
    use crate::profile1_reth_gate::tests::{child_with_qc, linked_chain};
    let below = linked_chain(5_001);
    let parent = below.last().unwrap();
    let at = |depth: usize| &below[below.len() - 1 - depth];
    let mut side = at(21).clone();
    side.header.gas_limit += 1;
    let mut cases: Vec<_> = [1, 21, 255, 256, 257, 300, 5_000]
        .map(|depth| {
            (
                format!("{depth} below"),
                child_with_qc(parent, at(depth), false),
                true,
            )
        })
        .into();
    cases.push((
        "another branch".to_owned(),
        child_with_qc(parent, &side, false),
        false,
    ));
    for depth in [21, 300] {
        cases.push((
            format!("bad signature, {depth} below"),
            child_with_qc(parent, at(depth), true),
            false,
        ));
    }
    // `kept`: how many of the headers below are in memory.
    let start = |kept: usize| {
        let (_, mut gate) = v1();
        for header in &below[below.len() - kept..] {
            gate.seed(header.clone());
        }
        gate.seed(side.clone());
        let mut orch = profile1_orchestrator(gate);
        let mock = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        orch.el = Some(mock.clone());
        (orch, mock)
    };
    let mut wrong = Vec::new();
    for (name, block, valid) in &cases {
        let (hash, view) = (block.hash(), block.header.number);
        for kept in [below.len(), 257] {
            let (mut orch, _) = start(kept);
            let (_, broadcast) = block_data(&block.encode(), view);
            orch.handle_block_data(bincode::serialize(&broadcast).unwrap())
                .await;
            let live = orch.pending_block_data.contains_key(&hash);
            let gate = orch.profile1.as_mut().unwrap();
            let vote = gate.check_vote(&hash).is_ok()
                && gate.check_vote_view(&hash, view, view - 1).is_ok();

            let (mut orch, mock) = start(kept);
            let wire = gov5_wire_block(&block.encode(), block.header.beneficiary);
            let decoded = orch.decode_wire_block(&wire).unwrap();
            let source = n42_network::PeerId::random();
            let caught_up = orch
                .import_h2_v4_catchup_block(source, decoded, view, true)
                .await
                && mock.new_payload_hashes() == [hash];
            if [live, vote, caught_up] != [*valid; 3] {
                wrong.push(format!(
                    "{name}, {kept} headers: live {live} vote {vote} catch-up {caught_up}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
