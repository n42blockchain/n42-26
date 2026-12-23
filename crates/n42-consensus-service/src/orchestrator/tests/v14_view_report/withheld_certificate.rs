//! Ruling 52 (a), (d), (e), (f): a member restarts with an entry record whose
//! block nobody has. The vectors are the common ones of all clients; the
//! members here keep real files (vote log, entry record, lock, block journal).

use super::*;
use crate::block_journal::BlockJournal;
use crate::block_journal::tests::{FixedPersisted, execution};
use n42_network::view_cert::ViewCertResponse;
use n42_primitives::consensus::TimeoutMessage;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

const VECTORS: &str =
    include_str!("../../../../../n42-network/tests/fixtures/withheld-certificate-4.json");
const VECTORS_SHA256: &str = "3d2fc7c17b4738a0697fbe709a5912355e10386b0b6b76bab74e044305635ed1";
const GENESIS: B256 = B256::repeat_byte(0xEE);
/// The repeat interval of the members in the vectors; no test waits for it.
const LONG: u64 = 60_000;

fn vectors() -> Value {
    assert_eq!(
        hex::encode(Sha256::digest(VECTORS.as_bytes())),
        VECTORS_SHA256
    );
    let file: Value = serde_json::from_str(VECTORS).unwrap();
    assert_eq!(file["schema"], "n42-withheld-certificate-4");
    file
}

/// The block of the vectors' name; `P` is the one of PrepareQC(25).
fn block(name: &str) -> B256 {
    B256::repeat_byte(name.as_bytes()[0])
}

/// PrepareQC(`view`) for the block that the vectors give the view.
fn qc(view: u64) -> QuorumCertificate {
    let name = match view {
        0 => return QuorumCertificate::genesis(),
        24 => "Z",
        25 => "P",
        26 => "X",
        28 => "W",
        76 => "Y",
        other => panic!("no block of view {other}"),
    };
    vote_qc_for(view, block(name))
}

/// The QC a record names, `{"view": .., "block": ..}`.
fn named(value: &Value) -> QuorumCertificate {
    vote_qc_for(
        value["view"].as_u64().unwrap(),
        block(value["block"].as_str().unwrap()),
    )
}

fn open_journal(path: &Path) -> Arc<BlockJournal> {
    let (journal, _) = BlockJournal::open(path.with_file_name("blocks.journal")).unwrap();
    journal.set_persisted_chain(Arc::new(FixedPersisted(std::sync::Mutex::new(vec![
        GENESIS,
    ]))));
    Arc::new(journal)
}

fn stage(journal: &BlockJournal, name: &str) {
    let (parent, number, view) = match name {
        "P" => (GENESIS, 1, 25),
        "X" | "V" => (block("P"), 2, 26),
        "Z" => (GENESIS, 1, 24),
        other => panic!("no lineage of {other}"),
    };
    journal.stage_execution(
        block(name),
        view,
        number,
        &execution(parent, block(name), number, 1),
    );
}

/// The files that `member_0_record` describes.
fn write_record(path: &Path, record: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let journal = open_journal(path);
    for name in record["has_blocks"].as_array().into_iter().flatten() {
        stage(&journal, name.as_str().unwrap());
        journal
            .ensure_durable(block(name.as_str().unwrap()))
            .unwrap();
    }
    let log = FileVoteLog::open(path.to_path_buf()).unwrap();
    let entry = match &record["timeout"] {
        Value::Null => EntryCertificate::Qc(named(&record["highest"])),
        tc => EntryCertificate::Tc(Box::new(quorum_tc(
            tc["view"].as_u64().unwrap(),
            [0, 1, 2],
            named(&tc["high_qc"]),
        ))),
    };
    log.record_view_entry(&entry).unwrap();
    if record["abstains"] == true {
        return;
    }
    if let Some(floor) = record["floor"].as_u64() {
        log.record_vote_floor(floor).unwrap();
    }
    if record["lock"].is_object() {
        log.record_lock(&named(&record["lock"])).unwrap();
        log.record_commit_vote(record["last_commit_vote"].as_u64().unwrap())
            .unwrap();
    }
    log.record_timeout(record["gave_up"].as_u64().unwrap())
        .unwrap();
}

/// Member 0 started from its files, as `bin/n42-node` does on Profile 1.
fn start(path: &Path, base_ms: u64) -> (Node, Arc<BlockJournal>) {
    let journal_state = classify_journal(path).unwrap();
    let checked = floor_check(path, None).unwrap();
    let journal = open_journal(path);
    let log = Arc::new(
        FileVoteLog::open(path.to_path_buf())
            .unwrap()
            .with_block_journal(Arc::clone(&journal)),
    );
    let (output_tx, output_rx) = mpsc::channel(64);
    let record = load_vote_log(path).unwrap();
    let lock = load_durable_lock(path).unwrap();
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        0,
        test_key(0),
        EpochManager::new(validator_set()),
        base_ms,
        120_000,
        output_tx,
        1,
        lock.unwrap_or_else(QuorumCertificate::genesis),
        QuorumCertificate::genesis(),
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        log.clone(),
    );
    engine.set_timeout_floor(record.last_timeout_view);
    match checked.hold(plan_vote_floor(checked.journal, None, true)) {
        VoteFloorPlan::Abstain => {
            begin_abstention(&mut engine, log.as_ref(), path, 0, 0).unwrap();
        }
        VoteFloorPlan::Floor(floor) => engine.set_vote_floor(floor),
        VoteFloorPlan::None => {}
    }
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    engine.set_leader_schedule(tenure8());
    let mut member = node(engine, output_rx);
    member.orch = member.orch.with_view_cert();
    crate::view_entry::restore_view_entry(&mut member.orch.engine, path, journal_state);
    member.orch.restore_restart_view().unwrap();
    (member, journal)
}

/// A member in view 26 by PrepareQC(25).
fn in_view_26(index: u8) -> Node {
    let mut member = responder(index, 26, qc(25));
    member.orch.engine.set_leader_schedule(tenure8());
    member
}

fn timeout(sender: u8, view: u64, high_qc: QuorumCertificate) -> TimeoutMessage {
    TimeoutMessage {
        view,
        high_qc,
        sender: u32::from(sender),
        signature: test_key(sender).sign_h2_v4(&h2_v4_timeout_signing_message(identity(), view)),
    }
}

/// The Timeouts that `node` has sent since the last call.
fn sent(node: &mut Node) -> Vec<TimeoutMessage> {
    std::iter::from_fn(|| node.orch.output_rx.try_recv().ok())
        .filter_map(|output| match output {
            EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(timeout)) => Some(timeout),
            _ => None,
        })
        .collect()
}

fn give(node: &mut Node, timeout: TimeoutMessage) {
    node.orch
        .engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
        .unwrap();
}

/// Hands over `member_0_gets` and returns what the member sent.
fn give_all(node: &mut Node, gets: &Value) -> Vec<TimeoutMessage> {
    sent(node);
    for step in gets.as_array().unwrap() {
        let high_qc = qc(step["high_qc_view"].as_u64().unwrap());
        let sender = step["timeout_of"].as_u64().unwrap() as u8;
        give(
            node,
            timeout(sender, step["view"].as_u64().unwrap(), high_qc),
        );
    }
    sent(node)
}

async fn reports(node: &mut Node) -> bool {
    answer(node, PeerId::random(), B256::repeat_byte(7))
        .await
        .is_some()
}

/// Whether the member gives a certificate that enters above view 26.
fn serves_a_certificate(node: &mut Node) -> bool {
    matches!(
        node.orch.build_view_cert_response(26),
        ViewCertResponse::Cert(_)
    )
}

fn assert_answer(sent: &[TimeoutMessage], expected: &Value, at: &str) {
    assert_eq!(
        sent.len() as u64,
        expected["times"].as_u64().unwrap(),
        "{at}"
    );
    assert_eq!(sent[0].view, expected["view"], "{at}");
    let allowed = expected["high_qc_view_one_of"].as_array().unwrap();
    assert!(allowed.contains(&sent[0].high_qc.view.into()), "{at}");
    let message = h2_v4_timeout_signing_message(identity(), sent[0].view);
    let signed = test_key(0).sign_h2_v4(&message);
    assert_eq!(sent[0].signature, signed, "{at}");
}

#[tokio::test]
async fn r52_the_others_go_on_with_the_timeouts_of_a_withholding_member() {
    let file = vectors();
    for vector in file["vectors"].as_array().unwrap() {
        let at = vector["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(&dir, 0);
        write_record(&path, &vector["member_0_record"]);
        let (mut member, _) = start(&path, LONG);
        let expected = &vector["member_0_after_start"];
        assert_eq!(member.orch.engine.current_view(), expected["view"], "{at}");
        assert!(member.orch.engine.withholds_certificate(), "{at}");
        member.orch.engine.on_timeout().unwrap();
        let own = sent(&mut member);
        let views: Vec<u64> = own.iter().map(|timeout| timeout.view).collect();
        assert_eq!(json_views(&expected["sends_timeouts_for"]), views, "{at}");
        assert_eq!(own[0].high_qc.view, expected["high_qc_view"], "{at}");
        assert_eq!(expected["sends_timeout_certificate"], false);
        assert!(!serves_a_certificate(&mut member), "{at}");
        assert_eq!(reports(&mut member).await, expected["sends_report"], "{at}");

        let answers = give_all(&mut member, &vector["member_0_gets"]);
        assert_answer(&answers, &vector["member_0_sends_timeout"], at);
        assert!(member.orch.engine.withholds_certificate(), "{at}");

        let formed = &vector["member_2_forms_timeout_certificate"];
        for order in vector["member_2_gets"].as_array().unwrap() {
            let mut other = in_view_26(2);
            other.orch.engine.on_timeout().unwrap();
            for step in order.as_array().unwrap() {
                let view = step["view"].as_u64().unwrap();
                assert_eq!(other.orch.engine.current_view(), 26, "{at}: {order}");
                let message = match step["timeout_of"].as_u64().unwrap() {
                    0 if view == 26 => answers[0].clone(),
                    0 => own[0].clone(),
                    from => timeout(from as u8, view, qc(25)),
                };
                assert_eq!(message.view, view);
                give(&mut other, message);
            }
            assert_eq!(
                other.orch.engine.current_view(),
                formed["enters"],
                "{at}: {order}"
            );
            let tc = other.orch.engine.highest_verified_tc().unwrap();
            assert_eq!(tc.view, formed["view"], "{at}: {order}");
        }
    }
}

fn json_views(value: &Value) -> Vec<u64> {
    let views = value.as_array().unwrap().iter();
    views.map(|view| view.as_u64().unwrap()).collect()
}

#[tokio::test]
async fn r52_no_answer_where_the_member_may_have_voted_or_is_too_far_ahead() {
    let file = vectors();
    let cases = file["without_an_answer"].as_array().unwrap();
    assert_eq!(cases.len(), 4);
    for case in cases {
        let at = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(&dir, 0);
        write_record(&path, &case["member_0_record"]);
        let (mut member, _) = start(&path, LONG);
        let view = case["member_0_record"]["view"].as_u64().unwrap();
        assert_eq!(member.orch.engine.current_view(), view, "{at}");
        assert!(member.orch.engine.withholds_certificate(), "{at}");
        assert_eq!(member.orch.engine.is_abstaining(), at == "abstains");
        assert_eq!(case["member_0_sends_timeout_for_26"], false);
        let answers = give_all(&mut member, &case["member_0_gets"]);
        assert!(answers.is_empty(), "{at}");
        if let Some(gets) = case.get("then_member_0_gets") {
            let answers = give_all(&mut member, gets);
            assert_answer(&answers, &case["member_0_sends_timeout"], at);
        }
    }
}

fn withholding(dir: &tempfile::TempDir, base_ms: u64) -> (Node, Arc<BlockJournal>) {
    let path = log_of(dir, 0);
    write_record(&path, &vectors()["vectors"][0]["member_0_record"]);
    let (member, journal) = start(&path, base_ms);
    assert!(member.orch.engine.withholds_certificate());
    (member, journal)
}

/// The same Timeout again after an interval; none for a forged one.
#[tokio::test]
async fn r52_an_answer_is_repeated_once_per_interval() {
    let dir = tempfile::tempdir().unwrap();
    let (mut member, _) = withholding(&dir, 300);
    let mut forged = timeout(1, 26, qc(25));
    forged.signature = test_key(3).sign_h2_v4(b"other");
    give(&mut member, forged);
    assert!(sent(&mut member).is_empty());
    let asked = timeout(1, 26, qc(25));
    give(&mut member, asked.clone());
    assert_eq!(sent(&mut member).len(), 1);
    give(&mut member, asked.clone());
    assert!(sent(&mut member).is_empty());
    std::thread::sleep(Duration::from_millis(350));
    give(&mut member, asked);
    let again = sent(&mut member);
    assert_eq!((again.len(), again[0].view), (1, 26));
}

/// The block arrives, is executed and becomes durable: the certificate is let go.
/// Its data alone isn't enough.
#[tokio::test]
async fn r52_a_durable_block_lets_the_certificate_go() {
    let dir = tempfile::tempdir().unwrap();
    let (mut member, journal) = withholding(&dir, LONG);
    assert_eq!(member.orch.engine.withheld_block(), Some((block("X"), 26)));
    stage(&journal, "P");
    stage(&journal, "X");
    member.orch.engine.on_timeout().unwrap();
    assert!(member.orch.engine.withholds_certificate());
    member
        .orch
        .engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: block("X"),
            parent_hash: block("P"),
        })
        .unwrap();
    assert!(!member.orch.engine.withholds_certificate());
    assert!(journal.is_durable(&block("X")) && journal.is_durable(&block("P")));
    assert!(serves_a_certificate(&mut member));
    assert!(reports(&mut member).await);
    sent(&mut member);
    give(&mut member, timeout(1, 26, qc(25)));
    assert!(sent(&mut member).is_empty(), "nothing withheld, no answer");

    drop((member, journal));
    let (mut member, _) = start(&log_of(&dir, 0), LONG);
    assert!(!member.orch.engine.withholds_certificate(), "restarted");
    assert!(serves_a_certificate(&mut member));
}

/// Another member sends the withheld QC (it has the block, or withholds nothing): it
/// is adopted like any verified QC.
#[tokio::test]
async fn r52_a_certificate_that_another_member_sends_is_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let (mut member, _) = withholding(&dir, LONG);
    sent(&mut member);
    give(&mut member, timeout(1, 26, qc(26)));
    assert_eq!(member.orch.engine.locked_qc().view, 26);
    assert!(!member.orch.engine.withholds_certificate());
    assert!(sent(&mut member).is_empty());
    assert!(serves_a_certificate(&mut member));
}

/// The TC of the others leads on; the withheld QC is behind the member then.
#[tokio::test]
async fn r52_a_newer_entry_ends_the_withholding() {
    let dir = tempfile::tempdir().unwrap();
    let (mut member, _) = withholding(&dir, LONG);
    let tc = quorum_tc(26, [0, 1, 2], qc(25));
    member.orch.engine.process_view_cert_tc(tc).unwrap();
    assert_eq!(member.orch.engine.current_view(), 32);
    assert!(!member.orch.engine.withholds_certificate());
    assert_eq!(member.orch.engine.locked_qc().view, 25);
    assert!(reports(&mut member).await);
}

/// The blocks that `node` asked `from` for since the last call.
fn asked_for(node: &mut Node, from: PeerId) -> Vec<B256> {
    drain(&mut node.priority)
        .into_iter()
        .filter_map(|command| match command {
            NetworkCommand::RequestGov5BlockByHash { peer, block_hash } if peer == from => {
                Some(block_hash)
            }
            _ => None,
        })
        .collect()
}

/// The member asks for the block when a peer connects, and again with its Timeouts.
#[tokio::test]
async fn r52_the_block_is_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let (mut member, _) = withholding(&dir, LONG);
    let peer = PeerId::random();
    connect(&mut member, &[peer]).await;
    assert_eq!(asked_for(&mut member, peer), [block("X")]);
    let own = || EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(timeout(0, 27, qc(0))));
    member.orch.handle_engine_output(own()).await;
    assert!(
        asked_for(&mut member, peer).is_empty(),
        "already on its way"
    );
    member.orch.h2_v4_fetch_requested_at.clear();
    member.orch.handle_engine_output(own()).await;
    assert_eq!(asked_for(&mut member, peer), [block("X")]);
}

/// A member locked on nothing yet: its Timeout counts for the join of f + 1 also at
/// a member whose lock is above genesis. Another QC of view 0 is refused.
#[tokio::test]
async fn r52_a_timeout_with_the_genesis_qc_counts() {
    let mut other = in_view_26(2);
    let mut forged = QuorumCertificate::genesis();
    forged.block_hash = block("X");
    let refused =
        other
            .orch
            .engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout(
                0, 27, forged,
            ))));
    assert!(refused.is_err());
    give(&mut other, timeout(0, 27, qc(0)));
    assert_eq!(other.orch.engine.current_view(), 26);
    give(&mut other, timeout(1, 27, qc(0)));
    // It joins, and with its own Timeout the quorum of view 27 is there.
    assert_eq!(other.orch.engine.current_view(), 32);
    assert_eq!(other.orch.engine.locked_qc().view, 25);
}

/// A member of seven in view 26, locked on PrepareQC(25).
fn one_of_seven(index: u8) -> Node {
    let validators: Vec<_> = (0..7)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i),
            bls_public_key: test_key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    let (output_tx, output_rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state(
        u32::from(index),
        test_key(index),
        EpochManager::new(ValidatorSet::new(&validators, 2)),
        LONG,
        120_000,
        output_tx,
        26,
        qc(25),
        QuorumCertificate::genesis(),
        0,
        0,
    );
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    engine.set_leader_schedule(tenure8());
    node(engine, output_rx)
}

/// `with_seven_members`: 0, 5 and 6 withhold and are in 27. Member 1 joins them by their
/// three Timeouts, and 5 and 6 go away. Member 1 withholds nothing, but nobody enters by
/// its join. Its answer completes TC(26) for those who are still there.
#[tokio::test]
async fn r52_a_member_that_joined_answers_too() {
    let vector = &vectors()["with_seven_members"][0];
    assert_eq!(vector["name"], "who_joined_helps_too");
    let mut joined = one_of_seven(1);
    joined.orch.engine.on_timeout().unwrap();
    for sender in [0, 5, 6] {
        give(&mut joined, timeout(sender, 27, qc(25)));
    }
    let engine = &joined.orch.engine;
    let record = &vector["member_1_record"];
    assert_eq!(record["view"], engine.current_view());
    assert_eq!(record["lock"]["view"], engine.locked_qc().view);
    assert!(!engine.withholds_certificate());
    assert!(matches!(
        engine.best_entry_certificate(),
        Some(EntryCertificate::Jc(_))
    ));
    sent(&mut joined);
    let asked = &vector["member_1_gets"][0];
    assert_eq!(json_views(&serde_json::json!([asked["view"]])), [26]);
    let from = asked["timeout_of"].as_u64().unwrap() as u8;
    let high_qc = qc(asked["high_qc_view"].as_u64().unwrap());
    give(&mut joined, timeout(from, 26, high_qc));
    let answers = sent(&mut joined);
    let expected = &vector["member_1_sends_timeout"];
    assert_eq!(expected["times"], answers.len());
    assert_eq!(expected["view"], answers[0].view);
    let allowed = expected["high_qc_view_one_of"].as_array().unwrap();
    assert!(allowed.contains(&answers[0].high_qc.view.into()));
    // In its lock's view it may have voted: no answer.
    give(&mut joined, timeout(from, 25, qc(24)));
    assert!(sent(&mut joined).is_empty());

    let mut behind = one_of_seven(2);
    behind.orch.engine.on_timeout().unwrap();
    for sender in json_views(&vector["timeouts_for_26_from"]) {
        assert_eq!(behind.orch.engine.current_view(), 26);
        match sender {
            1 => give(&mut behind, answers[0].clone()),
            2 => {}
            other => give(&mut behind, timeout(other as u8, 26, qc(25))),
        }
    }
    assert_eq!(vector["enters"], behind.orch.engine.current_view());
}

/// A member with a TC that leads past the view gives that instead of an answer.
#[tokio::test]
async fn r52_no_answer_where_a_certificate_leads_past_the_view() {
    let mut member = in_view_26(1);
    member
        .orch
        .engine
        .set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    member.orch.engine.on_timeout().unwrap();
    let tc = quorum_tc(26, [0, 1, 3], qc(25));
    member.orch.engine.process_view_cert_tc(tc).unwrap();
    assert_eq!(member.orch.engine.current_view(), 32);
    sent(&mut member);
    give(&mut member, timeout(2, 26, qc(25)));
    assert!(sent(&mut member).is_empty());
}

fn lock_on_25(record: &mut Value) {
    record["lock"] = serde_json::json!({"view": 25, "block": "P"});
    record["last_commit_vote"] = 25.into();
}

/// A Timeout is answered only below a view that the member gave up, and only once the
/// vote log says so.
#[tokio::test]
async fn r52_no_answer_before_the_view_is_given_up_on_the_disk() {
    // In 27 by the QC of a record, and 26 not given up: it may still vote there.
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 0);
    let mut record = vectors()["vectors"][0]["member_0_record"].clone();
    record["gave_up"] = 25.into();
    lock_on_25(&mut record);
    write_record(&path, &record);
    let (mut member, _) = start(&path, LONG);
    assert!(member.orch.engine.withholds_certificate());
    assert!(!member.orch.engine.is_abstaining());
    // Its lock enters 26 and backs all that it signed, but it has been in 27: a report
    // now would understate that (52 (f)).
    assert!(!reports(&mut member).await);
    give(&mut member, timeout(1, 26, qc(25)));
    assert!(sent(&mut member).is_empty(), "26 isn't given up");
    member.orch.engine.on_timeout().unwrap();
    sent(&mut member);
    give(&mut member, timeout(1, 26, qc(25)));
    assert_eq!(sent(&mut member).len(), 1);
}

/// No withholding where the record's block is durable, or the record's QC is the lock.
#[tokio::test]
async fn r52_nothing_is_withheld_with_the_block_or_the_lock() {
    for with_block in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(&dir, 0);
        let mut record = vectors()["vectors"][0]["member_0_record"].clone();
        lock_on_25(&mut record);
        if with_block {
            record["has_blocks"] = serde_json::json!(["P", "X"]);
        } else {
            record["highest"] = record["lock"].clone();
            record["has_blocks"] = Value::Null;
            record["gave_up"] = 25.into();
        }
        write_record(&path, &record);
        let (mut member, _) = start(&path, LONG);
        let engine = &member.orch.engine;
        // With its block here the record's QC is the lock again.
        let lock = if with_block { 26 } else { 25 };
        assert_eq!(engine.locked_qc().view, lock, "{with_block}");
        assert!(!engine.withholds_certificate(), "{with_block}");
        assert!(reports(&mut member).await, "{with_block}");
    }
}

/// An abstaining member doesn't know what it signed before: it answers nothing, and
/// its own timer signs nothing either (ruling 52 (h)).
#[tokio::test]
async fn r52_an_abstaining_member_answers_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 0);
    let mut record = vectors()["vectors"][0]["member_0_record"].clone();
    record["abstains"] = true.into();
    write_record(&path, &record);
    let (mut member, _) = start(&path, LONG);
    assert!(member.orch.engine.is_abstaining());
    assert!(member.orch.engine.withholds_certificate());
    member.orch.engine.on_timeout().unwrap();
    assert!(sent(&mut member).is_empty());
    give(&mut member, timeout(1, 26, qc(25)));
    assert!(sent(&mut member).is_empty());
}

/// Ruling 49 (b): the block of a CommitQC can always be fetched. The restored QC is the
/// member's lock, goes out with its next Timeout, and nothing is withheld.
#[tokio::test]
async fn r49_a_restored_commit_qc_is_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 0);
    write_record(&path, &vectors()["vectors"][0]["member_0_record"]);
    let mut commit = qc(26);
    let message = n42_primitives::consensus::h2_v4_commit_signing_message(
        identity(),
        26,
        block("X"),
        B256::ZERO,
    );
    let signatures: Vec<_> = (1..N).map(|i| test_key(i).sign_h2_v4(&message)).collect();
    commit.aggregate_signature =
        n42_primitives::bls::AggregateSignature::aggregate(&signatures.iter().collect::<Vec<_>>())
            .unwrap();
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.record_view_entry(&EntryCertificate::Qc(commit.clone()))
        .unwrap();
    drop(log);
    let (mut member, _) = start(&path, LONG);
    assert!(!member.orch.engine.withholds_certificate());
    assert_eq!(member.orch.engine.locked_qc(), &commit);
    member.orch.engine.on_timeout().unwrap();
    assert_eq!(sent(&mut member)[0].high_qc, commit);
}

/// The lock enters above the record, so the start writes the lock as the new record.
/// Nothing of the old one is withheld, and reports go out.
#[tokio::test]
async fn r52_a_replaced_record_is_not_withheld() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 0);
    let mut record = vectors()["vectors"][0]["member_0_record"].clone();
    record["highest"] = serde_json::json!({"view": 25, "block": "P"});
    record["lock"] = serde_json::json!({"view": 26, "block": "V"});
    record["last_commit_vote"] = 26.into();
    record["gave_up"] = 26.into();
    record["has_blocks"] = Value::Null;
    write_record(&path, &record);
    let (mut member, _) = start(&path, LONG);
    assert_eq!(member.orch.engine.current_view(), 27);
    assert!(!member.orch.engine.withholds_certificate());
    assert!(reports(&mut member).await);
}
