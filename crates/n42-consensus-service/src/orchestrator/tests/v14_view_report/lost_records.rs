//! The shared vectors for members that start without a vote record, schema
//! `n42-v14-lost-records-7`; the file is a byte-exact copy of
//! `lost-records-7.json` of the shared set. Every step runs against this node's
//! engine, its responder and its requester. `lost-records-view-1-2.json` holds the two
//! cases of rule 5b, a vote and a Timeout in view 1, and
//! `lost-records-late-floor-6.json` those of rule 5e, a floor that comes after a
//! certificate, or while the member enters its view.
//!
//! Where a vector gives an operator's floor on a lost record, this client refuses it with
//! the way out, a new directory with that floor, and the vector goes on there. The views
//! that the member had reached before are not known in it.

#[path = "start_commands.rs"]
mod start_commands;

use super::*;
use crate::block_journal::BlockJournal;
use crate::block_journal::tests::{FixedPersisted, execution};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const VECTORS: &str =
    include_str!("../../../../../n42-network/tests/fixtures/v14-lost-records/lost-records.json");
const VECTORS_SHA256: &str = "f1964ea84b107506414637eb70cf71d387bc7d618f84f9eafc22a0e0706a41d3";
const VIEW_1: &str = include_str!(
    "../../../../../n42-network/tests/fixtures/v14-lost-records/lost-records-view-1-2.json"
);
const VIEW_1_SHA256: &str = "fa693fd06c3d841d2d664fc8d8edd12c195fd3cf9f94ac48e3baf9215cea1b03";
const LATE_FLOOR: &str = include_str!(
    "../../../../../n42-network/tests/fixtures/v14-lost-records/lost-records-late-floor-6.json"
);
const LATE_FLOOR_SHA256: &str = "285d32cb4ef851e2dbdbf563f9f601b3237c1cea509f4614f9d75cd567ebf342";

fn block(name: &str) -> B256 {
    match name {
        // The block of PrepareQC(8).
        "P" => vote_qc(8).block_hash,
        "A" => B256::repeat_byte(0xA1),
        "B" => B256::repeat_byte(0xB2),
        "C" => B256::repeat_byte(0xC3),
        "D" => B256::repeat_byte(0xD4),
        "E" => B256::repeat_byte(0xE5),
        "F" => B256::repeat_byte(0xF6),
        "L" => B256::repeat_byte(0x17),
        other => panic!("unknown block {other}"),
    }
}

/// A report as the vectors write it: `v_m`, the certificate, its view (none
/// for the genesis QC) and `enter()`; checked as the requester checks it.
fn described(node: &Node, body: &[u8], nonce: B256) -> Value {
    let rule = EnterRule {
        schedule: tenure8(),
        epoch_length: 0,
    };
    let set = node.orch.engine.epoch_manager().current_validator_set();
    let index = node.orch.engine.my_index();
    let report = check_report(identity(), set, Some(index), nonce, body, rule).unwrap();
    match (report.kind, report.cert_view) {
        (ReportCertKind::VoteQc, 0) => {
            json!({"v_m": report.v_m, "cert": "genesis QC", "enter": report.enter})
        }
        (ReportCertKind::VoteQc, view) => {
            json!({"v_m": report.v_m, "cert": "PrepareQC", "view": view, "enter": report.enter})
        }
        (ReportCertKind::Tc, view) => {
            json!({"v_m": report.v_m, "cert": "TC", "view": view, "enter": report.enter})
        }
        other => panic!("not in the vectors: {other:?}"),
    }
}

/// One round of `asker`: every other member's answer as the vectors write it
/// (null: none), and how many came.
async fn round(asker: &mut Node, others: &mut [(u8, &mut Node)]) -> (Value, u64) {
    let peers: Vec<PeerId> = others.iter().map(|(_, node)| node.peer).collect();
    connect(asker, &peers).await;
    if !asker.orch.view_report_collecting() {
        asker.orch.init_view_report_requester();
    }
    asker.orch.start_view_report_round();
    let nonce = requests(asker)[0].1;
    let mut answers = serde_json::Map::new();
    let mut counted = 0;
    for (index, node) in others {
        let body = answer(node, asker.peer, nonce).await;
        let shown = match &body {
            Some(body) => described(asker, body, nonce),
            None => Value::Null,
        };
        answers.insert(index.to_string(), shown);
        if let Some(body) = body {
            deliver(asker, node.peer, nonce, body).await;
            counted += 1;
        }
    }
    (Value::Object(answers), counted)
}

/// The floor the member has: the one it signs by, or the one collected from the
/// reports. Null for an abstaining member without one.
fn floor(node: &Node) -> Value {
    match node.orch.engine.is_abstaining() {
        true => json!(node.orch.engine.collected_floor()),
        false => json!(node.orch.engine.vote_floor()),
    }
}

/// A restart of member 1 with its block journal, as `bin/n42-node` does it.
fn with_journal(path: &std::path::Path, operator_floor: Option<u64>) -> (Node, Arc<BlockJournal>) {
    let (journal, _) = BlockJournal::open(path.with_file_name("blocks.journal")).unwrap();
    journal.set_persisted_chain(Arc::new(FixedPersisted(std::sync::Mutex::new(vec![
        identity().genesis_hash,
    ]))));
    let journal = Arc::new(journal);
    let mut node = tenure8_member_with(1, path, operator_floor, Some(Arc::clone(&journal)));
    node.orch.restore_restart_view().unwrap();
    (node, journal)
}

/// The block's data is here and executed. The engine learns of an import whether the
/// blocks before it are here or not; that is the journal's to say.
fn has_block(node: &mut Node, journal: &BlockJournal, name: &str) {
    let (parent, number, view) = match name {
        "P" => (identity().genesis_hash, 1, 8),
        "C" => (block("P"), 2, 32),
        "D" => (block("C"), 3, 33),
        "E" => (block("D"), 4, 41),
        "L" => (block("P"), 2, 32),
        other => panic!("no lineage of {other}"),
    };
    let data = execution(parent, block(name), number, 1);
    journal.stage_execution(block(name), view, number, &data);
    node.orch
        .engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: block(name),
            parent_hash: parent,
        })
        .unwrap();
}

/// The Timeouts that a timer expiry sends: `(view, view of the high QC)`.
fn timer_expires(node: &mut Node) -> Vec<(u64, u64)> {
    while node.orch.output_rx.try_recv().is_ok() {}
    node.orch.engine.on_timeout().unwrap();
    std::iter::from_fn(|| node.orch.output_rx.try_recv().ok())
        .filter_map(|output| match output {
            EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(timeout)) => {
                Some((timeout.view, timeout.high_qc.view))
            }
            _ => None,
        })
        .collect()
}

/// Runs one vector, every step as written.
async fn run(vector: &Value) {
    let name = vector["name"].as_str().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut nodes: Vec<Option<Node>> = (0..N)
        .map(|i| match i {
            // Members 0 and 1 have a journal; the other two hold the genesis
            // QC only and answer with it.
            0 | 1 => Some(tenure8_member(i, &log_of(&dir, i), Some(0))),
            _ => {
                let mut node = responder(i, 1, QuorumCertificate::genesis());
                node.orch.engine.set_leader_schedule(tenure8());
                Some(node)
            }
        })
        .collect();
    let given = |path: &std::path::Path, floor| {
        let journal = classify_journal(path).unwrap();
        crate::given_floor::given_floor_of_a_start(path, journal, Some(floor), None)
            .map_err(|error| error.to_string())
    };
    let steps = vector["steps"].as_array().unwrap();
    // The vectors on the end of the abstention: member 1 keeps its blocks.
    let keeps_blocks = steps.iter().any(|step| step["has_block"].is_string());
    let mut journal = None;
    let mut held: Vec<&str> = Vec::new();
    let mut paths: Vec<_> = (0..N).map(|i| log_of(&dir, i)).collect();
    // The members whose floor was refused, and who went on in a new directory.
    let mut moved = [false; N as usize];

    for (number, step) in vector["steps"].as_array().unwrap().iter().enumerate() {
        let at = format!("{name}, step {number}: {step}");
        let view = step["view"].as_u64();
        if let Some(asker) = step["asks"].as_u64() {
            let mut asking = nodes[asker as usize].take().unwrap();
            let mut others: Vec<(u8, &mut Node)> = nodes
                .iter_mut()
                .enumerate()
                .filter_map(|(i, node)| node.as_mut().map(|node| (i as u8, node)))
                .collect();
            let (answers, counted) = round(&mut asking, &mut others).await;
            assert_eq!(answers, step["answers"], "{at}");
            assert_eq!(json!(counted), step["counted"], "{at}");
            assert_eq!(floor(&asking), step["floor"], "{at}");
            nodes[asker as usize] = Some(asking);
            continue;
        }

        let member = step["member"].as_u64().unwrap() as usize;
        if let Some(floor) = step["operator_floor"].as_u64()
            && let Err(refused) = given(&paths[member], floor)
        {
            assert_eq!(step["may_be_refused"], true, "{at}: {refused}");
            assert!(refused.contains("new data directory"), "{at}: {refused}");
            drop(nodes[member].take());
            drop(journal.take());
            paths[member] = log_of(&dir, member as u8 + 10);
            moved[member] = true;
            held.clear();
        }
        let path = paths[member].clone();
        let starts = step["loses_record"] == true
            || step["restarts"] == true
            || step["operator_floor"].is_u64();
        if keeps_blocks && starts {
            let node = nodes[member].take();
            drop(journal.take());
            if step["loses_record"] == true {
                lose_record(node.unwrap(), &path);
            } else {
                drop(node);
            }
            if step["operator_floor"].is_u64() {
                // The floor is given before the block journal is opened.
                let floor = step["operator_floor"].as_u64();
                drop(tenure8_member(member as u8, &path, floor));
            }
            let (mut node, blocks) = with_journal(&path, step["operator_floor"].as_u64());
            // The vector goes on without giving the blocks again: the start
            // replays the stored ones, which verifies the restored certificate.
            if step["operator_floor"].is_u64() {
                for name in &held {
                    has_block(&mut node, &blocks, name);
                }
            } else {
                held.clear();
            }
            nodes[member] = Some(node);
            journal = Some(blocks);
        } else if let Some(name) = step["has_block"].as_str() {
            let journal = journal.as_ref().unwrap();
            has_block(nodes[member].as_mut().unwrap(), journal, name);
            held.push(name);
        } else if let Some(given) = step["collected_floor"].as_u64() {
            let engine = &mut nodes[member].as_mut().unwrap().orch.engine;
            engine.allow_floor_from_reports();
            engine.adopt_view_report_floor(given).unwrap();
        } else if let Some(start) = step["restarts_with"].as_object() {
            // A start with a vote record, in a view above its certificate.
            drop(nodes[member].take());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_vote(start["voted"].as_u64().unwrap()).unwrap();
            drop(log);
            let lock = vote_qc(start["lock"].as_u64().unwrap());
            let view = start["view"].as_u64().unwrap();
            nodes[member] = Some(restarted_member(member as u8, &path, view, lock));
        } else if step["is_asked"] == true {
            let mut asked = nodes[member].take().unwrap();
            let asker = nodes[0].as_ref().unwrap();
            let nonce = B256::repeat_byte(number as u8 + 1);
            let shown = match answer(&mut asked, asker.peer, nonce).await {
                Some(body) => described(asker, &body, nonce),
                None => Value::Null,
            };
            assert_eq!(shown, step["answer"], "{at}");
            nodes[member] = Some(asked);
        } else if step["loses_vote_record"] == true {
            // Only the vote log is lost. Every start of the step is tried on
            // the same disk; one of them comes as the next step.
            drop(nodes[member].take());
            std::fs::remove_file(&path).unwrap();
            for start in step["starts"].as_array().unwrap() {
                let floor = start["floor"].as_u64().unwrap();
                if let Err(refused) = given(&path, floor) {
                    let allowed = start["accepted"] == false || start["may_be_refused"] == true;
                    assert!(
                        allowed && refused.contains("new data directory"),
                        "{refused}"
                    );
                    continue;
                }
                let checked = floor_check(&path, Some(floor));
                assert_eq!(json!(checked.is_ok()), start["accepted"], "{at}: {start}");
                if let Err(error) = checked {
                    let least = step["disk_shows_view"].as_u64().unwrap() + 1;
                    let least = format!("least accepted floor is {least}");
                    assert!(error.to_string().contains(&least), "{at}: {error}");
                }
            }
        } else if step["loses_record"] == true {
            lose_record(nodes[member].take().unwrap(), &path);
            nodes[member] = Some(tenure8_member(member as u8, &path, None));
        } else if let Some(floor) = step["operator_floor"].as_u64() {
            drop(nodes[member].take());
            nodes[member] = Some(tenure8_member(member as u8, &path, Some(floor)));
            let engine = &nodes[member].as_ref().unwrap().orch.engine;
            match engine.is_abstaining() {
                true => assert_eq!(engine.given_floor(), Some(floor), "{at}"),
                false => assert_eq!(engine.vote_floor(), floor, "{at}"),
            }
        } else if let Some(offered) = step["offered"].as_str() {
            // Blocks A and B are offered in view 1, or in the view TC(9) enters.
            let node = nodes[member].as_mut().unwrap();
            let view = view.unwrap();
            let votes = if view == 1 {
                offer(node, 1, &QuorumCertificate::genesis(), block(offered))
            } else {
                assert_eq!(view, 16, "{at}");
                let tc = quorum_tc(9, [0, 1, 2], vote_qc(8));
                offer_after_tc(node, &tc, block(offered))
            };
            let expected = match step["votes"].as_bool().unwrap() {
                true => vec![(view, block(offered))],
                false => vec![],
            };
            assert_eq!(votes, expected, "{at}");
        } else if let Some(signs) = step.get("signs") {
            let node = nodes[member].as_mut().unwrap();
            if !(signs.is_null() && moved[member]) {
                assert_eq!(Some(node.orch.engine.current_view()), view, "{at}");
            }
            let before = node.orch.engine.signed_watermark();
            let sent = timer_expires(node);
            let after = node.orch.engine.signed_watermark();
            if signs.is_null() {
                assert!(sent.is_empty() && after == before, "{at}: {sent:?}");
            } else {
                assert_eq!((sent.len(), Some(sent[0].0)), (1, view), "{at}");
                assert_eq!(Some(after), view, "{at}");
                if let Some(high_qc) = step["high_qc_view"].as_u64() {
                    assert_eq!(sent[0].1, high_qc, "{at}");
                }
            }
        } else if step["receives"] == "CommitQC" {
            let node = nodes[member].as_mut().unwrap();
            decide(node, view.unwrap(), block(step["block"].as_str().unwrap()));
            assert_eq!(
                json!(node.orch.engine.current_view()),
                step["enters"],
                "{at}"
            );
        } else {
            let node = nodes[member].as_mut().unwrap();
            let view = view.unwrap();
            let qc = by_others(node, &vote_qc(view));
            let tc = tc_by_others(node, &quorum_tc(view, [0, 1, 2], vote_qc(8)));
            let engine = &mut node.orch.engine;
            match step["receives"].as_str().unwrap() {
                "PrepareQC" => {
                    engine
                        .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                            n42_primitives::consensus::PrepareQC {
                                view,
                                block_hash: qc.block_hash,
                                qc,
                            },
                        )))
                        .unwrap();
                }
                "TC" => {
                    engine.process_view_cert_tc(tc).unwrap();
                }
                other => panic!("{at}: {other}"),
            }
            assert_eq!(json!(engine.current_view()), step["enters"], "{at}");
        }
        let Some(node) = nodes[member].as_ref() else {
            continue;
        };
        let engine = &node.orch.engine;
        if let Some(abstains) = step["abstains"].as_bool() {
            assert_eq!(engine.is_abstaining(), abstains, "{at}");
        }
        if let Some(lock) = step["lock_at_least"].as_u64() {
            assert!(engine.locked_qc().view >= lock, "{at}");
        }
        if let Some(least) = step["floor_at_least"].as_u64() {
            assert!(engine.vote_floor() >= least, "{at}");
            assert!(load_vote_log(&path).unwrap().vote_floor >= least, "{at}");
        }
    }
}

fn vectors(file: &str, sha256: &str, schema: &str) -> Vec<Value> {
    let digest = Sha256::digest(file.as_bytes());
    assert_eq!(alloy_primitives::hex::encode(digest), sha256);
    let file: Value = serde_json::from_str(file).unwrap();
    assert_eq!(file["schema"], schema);
    assert_eq!(file["setup"]["members"], N);
    assert_eq!(file["setup"]["leader_tenure"], tenure8().tenure);
    file["vectors"].as_array().unwrap().clone()
}

/// The lock can't be written when the commit comes, and the execution layer persists
/// the block before the next try, so the journal has dropped it.
#[tokio::test]
async fn r52_a_block_persisted_between_two_tries_ends_the_abstention() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 1);
    lose_record(tenure8_member(1, &path, Some(0)), &path);
    let (mut node, journal) = with_journal(&path, None);
    node.orch.engine.allow_floor_from_reports();
    node.orch.engine.adopt_view_report_floor(2).unwrap();
    has_block(&mut node, &journal, "P");
    journal.ensure_durable(block("P")).unwrap();

    let lock = path.with_file_name("locked_qc.bin.tmp");
    std::fs::create_dir(&lock).unwrap();
    decide(&mut node, 8, block("P"));
    assert!(node.orch.engine.is_abstaining());
    std::fs::remove_dir(&lock).unwrap();
    journal.set_persisted_chain(Arc::new(FixedPersisted(std::sync::Mutex::new(vec![
        identity().genesis_hash,
        block("P"),
    ]))));
    assert!(timer_expires(&mut node).is_empty(), "silent in this view");
    assert!(!node.orch.engine.is_abstaining());
}

#[tokio::test]
async fn v14_1_lost_records_vectors() {
    let vectors = vectors(VECTORS, VECTORS_SHA256, "n42-v14-lost-records-7");
    assert_eq!(vectors.len(), 12);
    for vector in vectors {
        run(&vector).await;
    }
}

#[tokio::test]
async fn v14_1_lost_records_in_view_1_vectors() {
    let vectors = vectors(VIEW_1, VIEW_1_SHA256, "n42-v14-lost-records-view-1-2");
    assert_eq!(vectors.len(), 2);
    for vector in vectors {
        run(&vector).await;
    }
}

/// A block of view 1 is imported and a quorum's PrepareQC for it arrives.
fn prepare_view_1(member: &mut Node) {
    let qc = by_others(member, &vote_qc(1));
    let engine = &mut member.orch.engine;
    let block_hash = qc.block_hash;
    engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash,
            parent_hash: identity().genesis_hash,
        })
        .unwrap();
    engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
            n42_primitives::consensus::PrepareQC {
                view: 1,
                block_hash,
                qc,
            },
        )))
        .unwrap();
}

/// Rule 5b through the accepted starts: a member that voted, or timed out, in view
/// 1 and lost only its vote log votes, commit-votes and proposes there no more. A
/// Timeout stays allowed, and it sends no view report until a certificate covers
/// its floor. Member 0 leads view 1.
#[tokio::test]
async fn v14_1_a_floor_above_view_1_is_a_way_out() {
    let genesis = QuorumCertificate::genesis();
    let new = tempfile::tempdir().unwrap();
    let mut new = tenure8_member(1, &log_of(&new, 1), Some(0));
    prepare_view_1(&mut new);
    assert_eq!(new.orch.engine.last_commit_voted_view(), 1, "a new member");
    for (index, timed_out, floor) in [
        (1, false, 2),
        (1, true, 2),
        (1, false, 9),
        (1, true, 9),
        (0, true, 2),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(&dir, index);
        let mut member = tenure8_member(index, &path, Some(0));
        if timed_out {
            member.orch.engine.on_timeout().unwrap();
        } else {
            assert_eq!(
                offer(&mut member, 1, &genesis, block("A")),
                [(1, block("A"))]
            );
        }
        drop(member);
        std::fs::remove_file(&path).unwrap();
        for refused in [0, 1] {
            let error = floor_check(&path, Some(refused)).unwrap_err().to_string();
            assert!(error.contains("least accepted floor is 2"), "{error}");
        }

        // Nor is a higher one taken here. In a new directory the member waits with it.
        let journal = classify_journal(&path).unwrap();
        assert!(
            crate::given_floor::given_floor_of_a_start(&path, journal, Some(floor), None).is_err()
        );
        let path = log_of(&dir, index + 10);
        let mut member = tenure8_member(index, &path, Some(floor));
        assert_eq!(member.orch.engine.current_view(), 1);
        if index == 0 {
            assert!(member.orch.engine.may_propose(1).is_err());
        } else {
            assert_eq!(offer(&mut member, 1, &genesis, block("B")), []);
        }
        prepare_view_1(&mut member);
        assert_eq!(member.orch.engine.last_commit_voted_view(), 0);
        assert!(timer_expires(&mut member).is_empty(), "no Timeout either");
        let tc = quorum_tc(9, [0, 1, 2], vote_qc(1));
        assert_eq!(offer_after_tc(&mut member, &tc, block("B")), []);
        let (asker, nonce) = (PeerId::random(), B256::repeat_byte(7));
        assert_eq!(answer(&mut member, asker, nonce).await, None);
        // A commit above the floor ends the wait.
        commit(&mut member, 17);
        assert!(!member.orch.engine.is_abstaining());
        assert!(!timer_expires(&mut member).is_empty());
    }
}

/// In the view it is in, `node` is offered `name` on QC(8) and gets the block's
/// PrepareQC. Returns how many votes of both rounds it sends.
fn votes_for(node: &mut Node, name: &str) -> u64 {
    let view = node.orch.engine.current_view();
    let round1 = offer(node, view, &vote_qc(8), block(name)).len() as u64;
    let (late, round2) = votes_on_the_prepare_qc(node, name);
    round1 + late + round2
}

/// `node` gets the PrepareQC for `name` of the view it is in. Returns how many votes
/// of Round 1 and how many CommitVotes for that block it sends.
fn votes_on_the_prepare_qc(node: &mut Node, name: &str) -> (u64, u64) {
    let view = node.orch.engine.current_view();
    let qc = by_others(node, &vote_qc_for(view, block(name)));
    node.orch
        .engine
        .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
            n42_primitives::consensus::PrepareQC {
                view,
                block_hash: block(name),
                qc,
            },
        )))
        .unwrap();
    let (mut round1, mut round2) = (0, 0);
    while let Ok(output) = node.orch.output_rx.try_recv() {
        match output {
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_)) => round1 += 1,
            EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(vote)) => {
                assert_eq!((vote.view, vote.block_hash), (view, block(name)));
                round2 += 1;
            }
            _ => {}
        }
    }
    (round1, round2)
}

/// `node` comes to the view after TC(`timed_out`), which carries QC(8).
fn enter(node: &mut Node, timed_out: u64) {
    let tc = tc_by_others(node, &quorum_tc(timed_out, [0, 2, 3], vote_qc(8)));
    node.orch.engine.process_view_cert_tc(tc).unwrap();
    assert_eq!(
        node.orch.engine.current_view(),
        tenure8().view_after_tc(timed_out, 0)
    );
}

/// The step of the file that differs here: in view 24, C on QC(8) with the lock on B
/// of view 16. The proposal is refused, so there is no Round-1 vote.
fn assert_c_is_refused_by_the_lock(member: &mut Node, at: &str) {
    enter(member, 16);
    let engine = &mut member.orch.engine;
    let message = engine
        .signing_profile()
        .proposal_message(24, block("C"), &None);
    let signature = engine.signing_profile().sign(&test_key(3), &message);
    let refused = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
        n42_primitives::consensus::Proposal {
            view: 24,
            block_hash: block("C"),
            justify_qc: vote_qc(8),
            proposer: 3,
            signature,
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        },
    )));
    assert!(
        matches!(
            refused,
            Err(n42_consensus::error::ConsensusError::SafetyViolation {
                qc_view: 8,
                locked_view: 16
            })
        ),
        "{at}: {refused:?}"
    );
    let voted = std::iter::from_fn(|| member.orch.output_rx.try_recv().ok()).any(|output| {
        matches!(
            output,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
        )
    });
    assert!(!voted, "{at}");
}

/// Every file of the member's directory with its content.
fn files_beside(vote_log_path: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(vote_log_path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .map(|path| (path.clone(), std::fs::read(path).unwrap()))
        .collect();
    files.sort();
    files
}

/// Rule 5e on the two roads a floor can take here after the certificate: a start
/// with an operator floor on what the abstaining member wrote (refused, and the floor
/// taken in a new directory), and the floor of the view reports in the running engine
/// (raised to that view).
///
/// In the second vector the floor comes while the view is being entered. The engine
/// writes the entry record and moves in one call, so that moment exists here only when
/// the write fails; the certificate is offered again after the floor. An operator floor
/// cannot come then: it needs a start, and the write that failed left no trace for it.
///
/// One step differs from the file. This engine locks on every PrepareQC it receives,
/// also without a CommitVote of its own, so after PrepareQC(16) for B it refuses C,
/// which stands on QC(8): no Round-1 vote. The votes in view 24 are counted once more after
/// a restart: the lock on B was never backed by a vote and is not on the disk.
#[tokio::test]
async fn v14_1_a_late_floor_covers_the_members_view_vectors() {
    let vectors = vectors(
        LATE_FLOOR,
        LATE_FLOOR_SHA256,
        "n42-v14-lost-records-late-floor-6",
    );
    assert_eq!(vectors.len(), 7);
    assert_eq!(vectors[0]["steps"][3]["enters"], 16);
    assert_eq!(vectors[1]["steps"][3]["is_entering"], 16);
    for (vector, entering, by_reports) in [(0, false, false), (0, false, true), (1, true, true)] {
        let steps = vectors[vector]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 5);
        let floors = steps[4]["floors"].as_array().unwrap();
        assert_eq!(floors.len(), 4);
        for case in floors {
            let given = case["operator_floor"].as_u64().unwrap();
            let at = format!("floor {given}, by reports: {by_reports}, entering: {entering}");
            let dir = tempfile::tempdir().unwrap();
            let path = log_of(&dir, 1);
            let mut member = tenure8_member(1, &path, Some(0));
            enter(&mut member, 9);
            assert_eq!(
                offer(&mut member, 16, &vote_qc(8), block("A")),
                [(16, block("A"))]
            );
            lose_record(member, &path);
            let mut member = tenure8_member(1, &path, None);
            let entry_record = path.with_file_name("view_entry.bin");
            if entering {
                // A directory in the file's place makes its write fail.
                std::fs::create_dir(&entry_record).unwrap();
                let tc = tc_by_others(&member, &quorum_tc(9, [0, 2, 3], vote_qc(8)));
                let engine = &mut member.orch.engine;
                assert!(engine.process_view_cert_tc(tc).is_err(), "{at}");
                assert_eq!(engine.current_view(), 1, "{at}");
            } else {
                enter(&mut member, 9);
            }
            assert!(member.orch.engine.is_abstaining(), "{at}");

            if by_reports {
                let engine = &mut member.orch.engine;
                engine.allow_floor_from_reports();
                let floor = engine.adopt_view_report_floor(given).unwrap();
                assert_eq!(floor, Some(given.max(16)), "{at}");
                if entering {
                    std::fs::remove_dir(&entry_record).unwrap();
                    enter(&mut member, 9);
                }
            } else {
                drop(member);
                let before = files_beside(&path);
                let journal = classify_journal(&path).unwrap();
                let refused =
                    crate::given_floor::given_floor_of_a_start(&path, journal, Some(given), None)
                        .is_err()
                        || floor_check(&path, Some(given)).is_err();
                assert!(refused && case["may_be_refused"] == true, "{at}");
                assert_eq!(files_beside(&path), before, "{at}: nothing is written");
                member = tenure8_member(1, &path, None);
                enter(&mut member, 9);
                // The way out: a new directory with the floor.
                let new = tempfile::tempdir().unwrap();
                let mut in_new = tenure8_member(1, &log_of(&new, 1), Some(given.max(1)));
                enter(&mut in_new, 9);
                assert_eq!(votes_for(&mut in_new, "B"), 0, "{at}, new directory");
                let new = tempfile::tempdir().unwrap();
                let mut in_new = tenure8_member(1, &log_of(&new, 1), Some(given.max(1)));
                enter(&mut in_new, 16);
                assert_eq!(votes_for(&mut in_new, "C"), 0, "{at}, new directory");
            }
            assert_eq!(case["abstains"], true);
            assert!(member.orch.engine.is_abstaining(), "{at}");

            let in_16 = votes_of(&case["votes_in_view_16"]);
            assert_eq!(votes_for(&mut member, "B"), in_16, "{at}");
            drop(member);
            let mut member = tenure8_member(1, &path, None);
            assert!(member.orch.engine.is_abstaining(), "{at}");
            enter(&mut member, 9);
            assert_eq!(votes_for(&mut member, "B"), in_16, "{at}, restarted");
            assert_eq!(member.orch.engine.locked_qc().view, 16, "{at}");
            assert_c_is_refused_by_the_lock(&mut member, &at);
            // The restart below goes on with the files as they are now.
            let copy = tempfile::tempdir().unwrap();
            let path = log_of(&copy, 1);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            for (file, content) in files_beside(&log_of(&dir, 1)) {
                std::fs::write(path.with_file_name(file.file_name().unwrap()), content).unwrap();
            }
            let engine = &mut member.orch.engine;
            engine
                .process_event(ConsensusEvent::BlockImportedWithParent {
                    block_hash: block("C"),
                    parent_hash: block("P"),
                })
                .unwrap();
            assert_eq!(engine.locked_qc().view, 16, "{at}");
            for _ in 0..2 {
                let votes = votes_on_the_prepare_qc(&mut member, "C");
                let expected = votes_of(&case["votes_in_view_24"]["running"]);
                assert_eq!(votes.0 + votes.1, expected, "{at}, running");
                assert_eq!(member.orch.engine.locked_qc().view, 24, "{at}");
            }

            drop(member);
            let mut member = tenure8_member(1, &path, None);
            enter(&mut member, 16);
            let in_24 = votes_of(&case["votes_in_view_24"]["restarted"]);
            assert_eq!(votes_for(&mut member, "C"), in_24, "{at}");
        }
    }
}

/// The votes of both rounds, as the file has them: apart, or as one number.
fn votes_of(votes: &Value) -> u64 {
    votes.as_u64().unwrap_or_else(|| {
        votes["first_round"].as_u64().unwrap() + votes["second_round"].as_u64().unwrap()
    })
}

/// Seventh case: a member that runs on with the lock of PrepareQC(16) casts no Round-1 vote
/// on a lower one, whether or not it voted for that block or has it.
#[tokio::test]
async fn v14_1_a_running_member_with_a_lock_keeps_it() {
    let vectors = vectors(
        LATE_FLOOR,
        LATE_FLOOR_SHA256,
        "n42-v14-lost-records-late-floor-6",
    );
    let vector = &vectors[6];
    assert_eq!(vector["name"], "a_running_member_with_a_lock_keeps_it");
    let cases = vector["steps"][3]["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut member = tenure8_member(1, &log_of(&dir, 1), Some(0));
        let imported = |member: &mut Node, name: &str| {
            let event = ConsensusEvent::BlockImportedWithParent {
                block_hash: block(name),
                parent_hash: block("P"),
            };
            member.orch.engine.process_event(event).unwrap();
        };
        enter(&mut member, 9);
        if case["votes_for_B"] == true {
            let votes = offer(&mut member, 16, &vote_qc(8), block("B"));
            assert_eq!(votes, [(16, block("B"))]);
        } else if case["has_block_B"] == true {
            imported(&mut member, "B");
        }
        votes_on_the_prepare_qc(&mut member, "B");
        assert_eq!(member.orch.engine.locked_qc().view, 16, "{case}");
        imported(&mut member, "C");
        enter(&mut member, 16);
        assert_c_is_refused_by_the_lock(&mut member, "running");
        let (round1, round2) = votes_on_the_prepare_qc(&mut member, "C");
        let allowed = &case["votes_in_view_24"];
        assert_eq!(json!(round1), allowed["first_round"], "{case}");
        let one_of = allowed["second_round_one_of"].as_array().unwrap();
        assert!(one_of.contains(&json!(round2)), "{case}: {round2}");
        let lock = member.orch.engine.locked_qc().view;
        assert_eq!(json!(lock), case["lock_at_the_end"], "{case}");
    }
}

/// The floors of case `name` in the late-floor file: `(floor, votes, may be refused)`.
fn late_floors(name: &str, votes: &str) -> Vec<(u64, u64, bool)> {
    let vectors = vectors(
        LATE_FLOOR,
        LATE_FLOOR_SHA256,
        "n42-v14-lost-records-late-floor-6",
    );
    let vector = vectors
        .iter()
        .find(|vector| vector["name"] == name)
        .unwrap();
    let floors = vector["steps"].as_array().unwrap().last().unwrap()["floors"]
        .as_array()
        .unwrap();
    floors
        .iter()
        .map(|case| {
            (
                case["operator_floor"].as_u64().unwrap(),
                votes_of(&case[votes]),
                case["may_be_refused"].as_bool().unwrap(),
            )
        })
        .collect()
}

/// Rule 5e, third case: the PrepareQC of the member's own view is held without a
/// move and leads to view 17. The reports' floor covers 17; an operator floor comes
/// with a restart, which finds the QC in the entry record.
#[tokio::test]
async fn v14_1_a_late_floor_covers_the_view_after_the_certificate_of_its_own() {
    let name = "a_floor_that_comes_after_the_certificate_of_its_own_view";
    let floors = late_floors(name, "votes_in_view_17");
    assert_eq!(
        floors.iter().map(|case| case.0).collect::<Vec<_>>(),
        [0, 15, 16]
    );
    for (given, votes, may_be_refused) in floors {
        for by_reports in [true, false] {
            let at = format!("floor {given}, by reports: {by_reports}");
            let dir = tempfile::tempdir().unwrap();
            let path = log_of(&dir, 1);
            let mut member = tenure8_member(1, &path, None);
            enter(&mut member, 9);
            assert_eq!(votes_for(&mut member, "A"), 0, "{at}");
            assert_eq!(member.orch.engine.current_view(), 16, "{at}");
            if by_reports {
                member.orch.engine.allow_floor_from_reports();
                let floor = member.orch.engine.adopt_view_report_floor(given).unwrap();
                assert_eq!(floor, Some(17), "{at}");
            } else {
                drop(member);
                assert!(
                    floor_check(&path, Some(given)).is_err() && may_be_refused,
                    "{at}"
                );
                member = tenure8_member(1, &path, None);
                assert!(member.orch.engine.is_abstaining(), "{at}");
                enter(&mut member, 9);
            }
            let sent = offer(&mut member, 17, &vote_qc_for(16, block("A")), block("C"));
            assert_eq!(member.orch.engine.current_view(), 17, "{at}");
            assert_eq!(sent.len() as u64, votes, "{at}");
        }
    }
}

/// Rule 5e, fourth case: a stored block names view 16, and the member has not been
/// there since the loss. The check of an operator floor against stored headers is
/// tested with the real files in `bin/n42-node` (`stored_view.rs`).
#[tokio::test]
async fn v14_1_a_reports_floor_covers_the_view_of_a_stored_block() {
    let name = "a_floor_that_a_block_on_the_disk_contradicts";
    for (given, votes, _) in late_floors(name, "votes_in_view_16") {
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(&dir, 1);
        let mut member = tenure8_member(1, &path, None);
        member.orch.engine.note_stored_view(16);
        member.orch.engine.allow_floor_from_reports();
        let floor = member.orch.engine.adopt_view_report_floor(given).unwrap();
        assert_eq!(floor, Some(16), "floor {given}");
        assert_eq!(member.orch.engine.current_view(), 1);
        enter(&mut member, 9);
        assert_eq!(votes_for(&mut member, "B"), votes, "floor {given}");
        drop(member);
        let mut member = tenure8_member(1, &path, None);
        enter(&mut member, 9);
        assert_eq!(
            votes_for(&mut member, "B"),
            votes,
            "floor {given}, restarted"
        );
    }
}

/// Rule 5e, fifth case: a higher floor stops a vote that is recorded and not sent.
/// The engine records and sends in one call and takes a higher operator floor only at
/// a start, so the moment exists here only as a stop between the two: the record names
/// view 16, no vote left.
#[tokio::test]
async fn v14_1_a_higher_floor_stops_a_recorded_vote_that_was_not_sent() {
    for (given, votes, _) in late_floors(
        "a_higher_floor_stops_what_is_on_its_way",
        "votes_in_view_16",
    ) {
        for commit_vote in [false, true] {
            let at = format!("floor {given}, commit vote: {commit_vote}");
            let dir = tempfile::tempdir().unwrap();
            let path = log_of(&dir, 1);
            let mut member = tenure8_member(1, &path, Some(0));
            enter(&mut member, 9);
            drop(member);
            let log = FileVoteLog::open(path.clone()).unwrap();
            match commit_vote {
                true => log.record_commit_vote(16).unwrap(),
                false => log.record_vote(16).unwrap(),
            }
            drop(log);
            let mut member = tenure8_member(1, &path, Some(given));
            assert_eq!(member.orch.engine.vote_floor(), given, "{at}");
            enter(&mut member, 9);
            assert_eq!(votes_for(&mut member, "B"), votes, "{at}");
        }
    }
}

/// The same case for a proposal: the record names view 16 for a block of the member's
/// own that was not sent. Member 2 leads that view.
#[tokio::test]
async fn v14_1_a_higher_floor_stops_a_recorded_proposal_that_was_not_sent() {
    let proposals = |member: &mut Node| {
        enter(member, 9);
        while member.orch.output_rx.try_recv().is_ok() {}
        let _ = member
            .orch
            .engine
            .process_event(ConsensusEvent::BlockReady(block("B"), None));
        std::iter::from_fn(|| member.orch.output_rx.try_recv().ok())
            .filter(|output| {
                matches!(
                    output,
                    EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
                )
            })
            .count() as u64
    };
    let dir = tempfile::tempdir().unwrap();
    let free = tenure8_member(2, &log_of(&dir, 2), Some(0));
    drop(free);
    let mut free = tenure8_member(2, &log_of(&dir, 2), Some(15));
    assert_eq!(proposals(&mut free), 1, "a floor below the view");
    for (given, votes, _) in late_floors(
        "a_higher_floor_stops_what_is_on_its_way",
        "votes_in_view_16",
    ) {
        for recorded in [false, true] {
            let at = format!("floor {given}, recorded: {recorded}");
            let dir = tempfile::tempdir().unwrap();
            let path = log_of(&dir, 2);
            drop(tenure8_member(2, &path, Some(0)));
            if recorded {
                let log = FileVoteLog::open(path.clone()).unwrap();
                log.record_vote(16).unwrap();
            }
            let mut member = tenure8_member(2, &path, Some(given));
            assert_eq!(proposals(&mut member), votes, "{at}");
            assert!(member.orch.engine.may_propose(16).is_err(), "{at}");
        }
    }
}

/// Rule 5e across a restart: the member got PrepareQC(16) in view 16, stops while it
/// still abstains, and takes a floor from the reports after the start. The QC is in
/// the entry record, so the floor covers view 17.
#[tokio::test]
async fn v14_1_a_certificate_got_while_abstaining_counts_after_a_restart() {
    for given in [0, 15, 16] {
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(&dir, 1);
        let mut member = tenure8_member(1, &path, None);
        enter(&mut member, 9);
        assert_eq!(votes_for(&mut member, "A"), 0);
        assert_eq!(member.orch.engine.current_view(), 16);
        drop(member);
        let mut member = tenure8_member(1, &path, None);
        assert!(member.orch.engine.is_abstaining());
        assert_eq!(member.orch.engine.durable_entry_enter(), 17);
        member.orch.engine.allow_floor_from_reports();
        let floor = member.orch.engine.adopt_view_report_floor(given).unwrap();
        assert_eq!(floor, Some(17), "floor {given}");
        let sent = offer(&mut member, 17, &vote_qc_for(16, block("A")), block("C"));
        assert_eq!(member.orch.engine.current_view(), 17);
        assert_eq!(sent, [], "floor {given}");
    }
}

/// The record was lost twice: the loss file names a higher view than anything else
/// here. A floor from the reports covers it, and the next start takes the log.
#[tokio::test]
async fn v14_1_a_reports_floor_covers_the_view_in_the_loss_record() {
    use crate::persistence::{
        VoteRecordLoss, load_vote_record_loss, refuse_older_vote_log, store_vote_record_loss,
    };
    for loss in [VoteRecordLoss::Floor(88), VoteRecordLoss::Abstaining(88)] {
        let dir = tempfile::tempdir().unwrap();
        let path = log_of(&dir, 1);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        store_vote_record_loss(&path, loss).unwrap();
        let mut member = tenure8_member(1, &path, None);
        assert_eq!(
            load_vote_record_loss(&path).unwrap(),
            Some(VoteRecordLoss::Abstaining(88))
        );
        member.orch.engine.allow_floor_from_reports();
        let floor = member.orch.engine.adopt_view_report_floor(70).unwrap();
        assert_eq!(floor, Some(88), "{loss:?}");
        assert_eq!(
            load_vote_record_loss(&path).unwrap(),
            Some(VoteRecordLoss::Abstaining(88))
        );
        commit(&mut member, 89);
        assert_eq!(
            load_vote_record_loss(&path).unwrap(),
            Some(VoteRecordLoss::Floor(90))
        );
        drop(member);
        refuse_older_vote_log(&path, None).unwrap();
    }
}

/// Rule 5e at a restart with a snapshot written after TC(9): beside a snapshot every
/// operator floor is refused (F6), 17 as well, and nothing is written. The start
/// without one abstains in view 16 and casts no vote there or in view 24.
#[tokio::test]
async fn v14_1_a_late_operator_floor_beside_a_snapshot_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 1);
    let mut member = tenure8_member(1, &path, Some(0));
    enter(&mut member, 9);
    assert_eq!(
        offer(&mut member, 16, &vote_qc(8), block("A")),
        [(16, block("A"))]
    );
    lose_record(member, &path);
    let mut member = tenure8_member(1, &path, None);
    enter(&mut member, 9);
    let engine = &member.orch.engine;
    let snapshot = crate::persistence::ConsensusSnapshot {
        version: 5,
        current_view: engine.current_view(),
        locked_qc: engine.locked_qc().clone(),
        last_committed_qc: QuorumCertificate::genesis(),
        consecutive_timeouts: 0,
        timeout_count_view: 0,
        scheduled_epoch_transition: None,
        authorized_verifiers: Vec::new(),
        committed_block_count: 0,
        last_voted_view: engine.last_voted_view(),
        last_commit_voted_view: engine.last_commit_voted_view(),
        current_epoch_validators: None,
        execution_validated_head_view: 0,
        execution_validated_head_hash: B256::ZERO,
    };
    drop(member);
    assert_eq!((snapshot.current_view, snapshot.last_voted_view), (16, 0));
    let before = files_beside(&path);
    for floor in [0, 15, 16, 17] {
        let refused = refuse_floor_for_lost_vote_log(&path, Some(floor), Some(&snapshot));
        assert!(refused.is_err(), "floor {floor}");
        assert_eq!(files_beside(&path), before, "floor {floor}");
    }
    refuse_floor_for_lost_vote_log(&path, None, Some(&snapshot)).unwrap();
    let mut member = restarted_member(1, &path, 16, snapshot.locked_qc.clone());
    assert!(member.orch.engine.is_abstaining());
    assert_eq!(votes_for(&mut member, "B"), 0);
    drop(member);
    let mut member = restarted_member(1, &path, 16, snapshot.locked_qc);
    assert!(member.orch.engine.is_abstaining());
    enter(&mut member, 16);
    assert_eq!(votes_for(&mut member, "C"), 0);
}

/// A real round with the certificate in the middle: two members answered from
/// genesis, then TC(9) brings the asker to view 16, then the third answer completes
/// the round. The reports' own floor is 8.
#[tokio::test]
async fn v14_1_a_certificate_inside_a_report_round_raises_its_floor() {
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 1);
    let mut asker = tenure8_member(1, &path, None);
    let mut others: Vec<Node> = [0, 2, 3]
        .into_iter()
        .map(|index| {
            let mut node = responder(index, 1, QuorumCertificate::genesis());
            node.orch.engine.set_leader_schedule(tenure8());
            node
        })
        .collect();
    let peers: Vec<PeerId> = others.iter().map(|node| node.peer).collect();
    connect(&mut asker, &peers).await;
    asker.orch.init_view_report_requester();
    asker.orch.start_view_report_round();
    let nonce = requests(&mut asker)[0].1;
    for (number, node) in others.iter_mut().enumerate() {
        if number == 2 {
            assert!(asker.orch.engine.is_abstaining());
            enter(&mut asker, 9);
        }
        let body = answer(node, asker.peer, nonce).await.unwrap();
        deliver(&mut asker, node.peer, nonce, body).await;
    }
    assert_eq!(collected(&asker), Some(16));
    assert_eq!(votes_for(&mut asker, "B"), 0);
}
