//! The shared vectors for members that lose their vote record, schema
//! `n42-v14-lost-records-3`; the file is a byte-exact copy of
//! `vectors-next/lost-records-3.json`. Every step runs against this node's
//! engine, its responder and its requester.

use super::*;
use n42_network::view_report::{EnterRule, check_report};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const VECTORS: &str =
    include_str!("../../../../../n42-network/tests/fixtures/v14-lost-records/lost-records.json");
const VECTORS_SHA256: &str = "25ca59c4bda5d04d2abe97847f309902d3ec282f68bc417b643b8b9328760c97";

fn block(name: &str) -> B256 {
    match name {
        // The block of PrepareQC(8).
        "P" => vote_qc(8).block_hash,
        "A" => B256::repeat_byte(0xA1),
        "B" => B256::repeat_byte(0xB2),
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

/// The floor the member took from the reports, null while it abstains.
fn floor(node: &Node) -> Value {
    match node.orch.engine.is_abstaining() {
        true => Value::Null,
        false => json!(node.orch.engine.vote_floor()),
    }
}

/// Runs one vector, every step as written (its `without_the_rule` part is the
/// code before the rule and is not run).
async fn run(vector: &Value) {
    let name = vector["name"].as_str().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut nodes: Vec<Option<Node>> = (0..N)
        .map(|i| match i {
            // Members 0 and 1 have a journal; the other two hold the genesis
            // QC only and answer with it (member 2 lies).
            0 | 1 => Some(tenure8_member(i, &log_of(&dir, i), Some(0))),
            _ => {
                let mut node = responder(i, 1, QuorumCertificate::genesis());
                node.orch.engine.set_leader_schedule(tenure8());
                Some(node)
            }
        })
        .collect();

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
        let path = log_of(&dir, member as u8);
        if let Some(start) = step["restarts_with"].as_object() {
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
                let checked = floor_check(&path, start["floor"].as_u64());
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
            assert_eq!(
                (engine.is_abstaining(), engine.vote_floor()),
                (false, floor),
                "{at}"
            );
        } else if let Some(offered) = step["offered"].as_str() {
            // Blocks A and B are offered in the view TC(9) enters.
            assert_eq!(view, Some(16), "{at}");
            let tc = quorum_tc(9, [0, 1, 2], vote_qc(8));
            let votes = offer_after_tc(nodes[member].as_mut().unwrap(), &tc, block(offered));
            let expected = match step["votes"].as_bool().unwrap() {
                true => vec![(16, block(offered))],
                false => vec![],
            };
            assert_eq!(votes, expected, "{at}");
        } else if step["signs"] == "Timeout" {
            let engine = &mut nodes[member].as_mut().unwrap().orch.engine;
            assert_eq!(Some(engine.current_view()), view, "{at}");
            engine.on_timeout().unwrap();
            assert_eq!(Some(engine.signed_watermark()), view, "{at}");
        } else {
            let engine = &mut nodes[member].as_mut().unwrap().orch.engine;
            let view = view.unwrap();
            match step["receives"].as_str().unwrap() {
                "PrepareQC" => {
                    let qc = vote_qc(view);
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
                    let tc = quorum_tc(view, [0, 1, 2], vote_qc(8));
                    engine.process_view_cert_tc(tc).unwrap();
                }
                other => panic!("{at}: {other}"),
            }
            assert_eq!(json!(engine.current_view()), step["enters"], "{at}");
        }
    }
}

fn vectors() -> Vec<Value> {
    let digest = Sha256::digest(VECTORS.as_bytes());
    assert_eq!(alloy_primitives::hex::encode(digest), VECTORS_SHA256);
    let file: Value = serde_json::from_str(VECTORS).unwrap();
    assert_eq!(file["schema"], "n42-v14-lost-records-3");
    assert_eq!(file["setup"]["members"], N);
    assert_eq!(file["setup"]["leader_tenure"], tenure8().tenure);
    let vectors = file["vectors"].as_array().unwrap().clone();
    assert_eq!(vectors.len(), 4);
    vectors
}

#[tokio::test]
async fn v14_1_lost_records_vectors() {
    for vector in vectors() {
        run(&vector).await;
    }
}
