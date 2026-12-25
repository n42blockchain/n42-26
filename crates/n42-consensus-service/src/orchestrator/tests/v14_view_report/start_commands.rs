//! The shared vectors for the commands of a start: a floor that an operator gives or works
//! out, the flag for a floor from view reports, the only validator, and what comes in while
//! the member waits. The files are byte-exact copies.
//!
//! A client may refuse a floor on a lost record and name the way out, a new directory with
//! that floor. This one does, and the case goes on there. It has no command for a handover.

use super::*;
use crate::given_floor::{
    check_only_validator, check_only_validator_followed_nothing, given_floor_of_a_start,
};
use crate::persistence::{self as p, VoteFloorPlan};
use crate::wait_record::load_wait;

const FIRST: &str = include_str!(
    "../../../../../n42-network/tests/fixtures/v14-lost-records/start-commands-1.json"
);
const SECOND: &str = include_str!(
    "../../../../../n42-network/tests/fixtures/v14-lost-records/start-commands-2.json"
);
const THIRD: &str = include_str!(
    "../../../../../n42-network/tests/fixtures/v14-lost-records/start-commands-3.json"
);

/// The cases of a vector of the three files.
fn cases(name: &str) -> Vec<Value> {
    let files = [
        (
            FIRST,
            "bc3b56eca1814ed74776dc93b8015b85711002f8023bc5a06e40d4167c7e64bb",
        ),
        (
            SECOND,
            "dc7db0e9a49c4b2cef36cbd0d5c2f56d032ed397afff6186866b4ed5b06ba579",
        ),
        (
            THIRD,
            "bd6be9c5f3f6fd610847f1758395a24a6eb4f4994fa100a4a8720d36e5e53537",
        ),
    ];
    let vectors = files.iter().flat_map(|(file, sha256)| {
        let digest = Sha256::digest(file.as_bytes());
        assert_eq!(alloy_primitives::hex::encode(digest), *sha256);
        let file: Value = serde_json::from_str(file).unwrap();
        assert_eq!(file["setup"]["leader_tenure"], tenure8().tenure);
        file["vectors"].as_array().unwrap().clone()
    });
    let mut found: Vec<_> = vectors.filter(|vector| vector["name"] == name).collect();
    assert_eq!(found.len(), 1, "{name}");
    found.remove(0)["cases"].as_array().unwrap().clone()
}

/// The Timeouts of `view` of `senders` come: with this node's own they would be a TC.
fn others_time_out(node: &mut Node, view: u64, senders: [u8; 3]) {
    for sender in senders {
        let message = h2_v4_timeout_signing_message(identity(), view);
        let timeout = n42_primitives::consensus::TimeoutMessage {
            view,
            high_qc: vote_qc(8),
            sender: u32::from(sender),
            signature: test_key(sender).sign_h2_v4(&message),
        };
        let _ = node
            .orch
            .engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)));
    }
}

/// Whether anything that this node signs has left it.
fn has_signed(node: &mut Node) -> bool {
    std::iter::from_fn(|| node.orch.output_rx.try_recv().ok()).any(|output| {
        use ConsensusMessage as M;
        matches!(
            output,
            EngineOutput::BroadcastMessage(M::NewView(_) | M::Timeout(_) | M::Proposal(_))
                | EngineOutput::SendToValidator(
                    _,
                    M::Vote(_) | M::CommitVote(_) | M::Timeout(_) | M::NewView(_)
                )
        )
    })
}

/// A new directory with the floor, after the refusal of a used one.
fn in_a_new_directory(dir: &tempfile::TempDir, member: u8, floor: u64) -> std::path::PathBuf {
    let used = log_of(dir, member);
    std::fs::create_dir_all(used.parent().unwrap()).unwrap();
    drop(tenure8_member(member, &used, None));
    let journal = classify_journal(&used).unwrap();
    let refused = given_floor_of_a_start(&used, journal, Some(floor)).unwrap_err();
    assert!(refused.to_string().contains("new data directory"));
    log_of(dir, member + 10)
}

#[test]
fn a_floor_left_in_the_command() {
    let cases = cases("a_floor_left_in_the_command");
    assert_eq!(cases.len(), 3);
    for case in cases {
        for starts in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let path = log_of(&dir, 1);
            let mut member = tenure8_member(1, &path, Some(0));
            enter(&mut member, 9);
            assert_eq!(offer(&mut member, 16, &vote_qc(8), block("A")).len(), 1);
            drop(member);
            let floor = case["operator_floor"].as_u64();
            if floor_check(&path, floor).is_err() {
                assert_eq!(case["may_be_refused"], true, "{case}");
                continue;
            }
            for _ in 1..starts {
                drop(tenure8_member(1, &path, floor));
            }
            let mut member = tenure8_member(1, &path, floor);
            enter(&mut member, 16);
            let votes = offer(&mut member, 24, &vote_qc(8), block("C")).len();
            assert_eq!(json!(votes), case["votes_in_view_24"], "{case}");
            let timeout = timer_expires(&mut member).contains(&(24, 8));
            assert_eq!(json!(timeout), case["timeout_in_view_24"], "{case}");
            enter(&mut member, 40);
            let votes = offer(&mut member, 48, &vote_qc(8), block("F")).len();
            assert_eq!(json!(votes), case["votes_in_view_48"], "{case}");
        }
    }
}

/// The start with a flag for the first start from a head is not here.
#[test]
fn timeouts_below_the_floor() {
    let cases = cases("timeouts_below_the_floor");
    assert_eq!(cases.len(), 3);
    for case in cases {
        if case["start"].as_str().unwrap().contains("with its flag") {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let floor = case["operator_floor"].as_u64();
        let mut member = tenure8_member(3, &log_of(&dir, 3), floor);
        assert_eq!(json!(member.orch.engine.is_abstaining()), case["abstains"]);
        assert_eq!(member.orch.engine.given_floor(), floor);
        enter(&mut member, 9);
        let votes = offer(&mut member, 16, &vote_qc(8), block("A")).len();
        assert_eq!(json!(votes), case["votes_in_view_16"], "{case}");
        let timeout = !timer_expires(&mut member).is_empty();
        assert_eq!(json!(timeout), case["timeout_in_view_16"], "{case}");
        others_time_out(&mut member, 16, [0, 1, 2]);
        assert_eq!(member.orch.engine.current_view(), 24, "it follows");
        assert_eq!(
            json!(has_signed(&mut member)),
            case["new_view_24"],
            "{case}"
        );
    }
}

#[test]
fn nothing_before_the_block_of_the_lock() {
    let cases = cases("nothing_before_the_block_of_the_lock");
    assert_eq!(cases.len(), 2);
    for case in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = in_a_new_directory(&dir, 1, 17);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // The floor is given before the block journal is opened.
        drop(tenure8_member(1, &path, Some(17)));
        let (mut member, journal) = with_journal(&path, Some(17));
        decide(&mut member, 32, block("L"));
        let here = case["block_of_the_lock_is_here"] == true;
        if here {
            has_block(&mut member, &journal, "P");
            has_block(&mut member, &journal, "L");
            assert!(!member.orch.engine.is_abstaining());
            enter(&mut member, 33);
        } else {
            let on_l = vote_qc_for(32, block("L"));
            assert_eq!(offer(&mut member, 33, &on_l, block("D")), []);
        }
        assert_eq!(json!(member.orch.engine.is_abstaining()), case["abstains"]);
        let timeout = !timer_expires(&mut member).is_empty();
        assert_eq!(json!(timeout), case["timeout"], "{case}");
        if !here {
            others_time_out(&mut member, 33, [0, 2, 3]);
            assert_eq!(member.orch.engine.current_view(), 40);
            assert_eq!(json!(has_signed(&mut member)), case["new_view"], "{case}");
        }
    }
}

#[test]
fn a_floor_left_in_the_command_of_an_abstaining_member() {
    let cases = cases("a_floor_left_in_the_command_of_an_abstaining_member");
    assert_eq!(cases.len(), 2);
    for case in cases {
        for starts in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let path = in_a_new_directory(&dir, 1, 17);
            let mut member = tenure8_member(1, &path, Some(17));
            enter(&mut member, 9);
            enter(&mut member, 24);
            drop(member);
            let floor = case["operator_floor"].as_u64();
            for _ in 1..starts {
                drop(tenure8_member(1, &path, floor));
            }
            let (mut member, journal) = with_journal(&path, floor);
            assert_eq!(json!(member.orch.engine.is_abstaining()), case["abstains"]);
            enter(&mut member, 24);
            let votes = offer(&mut member, 32, &vote_qc(8), block("L")).len();
            assert_eq!(json!(votes), case["votes_in_view_32"]);
            let timeout = !timer_expires(&mut member).is_empty();
            assert_eq!(json!(timeout), case["timeout_in_view_32"]);
            others_time_out(&mut member, 32, [0, 2, 3]);
            assert_eq!(member.orch.engine.current_view(), 40);
            assert_eq!(json!(has_signed(&mut member)), case["new_view_40"]);
            has_block(&mut member, &journal, "P");
            let data = execution(block("P"), block("E"), 2, 1);
            journal.stage_execution(block("E"), 41, 2, &data);
            let event = ConsensusEvent::BlockImportedWithParent {
                block_hash: block("E"),
                parent_hash: block("P"),
            };
            member.orch.engine.process_event(event).unwrap();
            decide(&mut member, 41, block("E"));
            let abstains = member.orch.engine.is_abstaining();
            assert_eq!(json!(abstains), case["abstains_after_the_commit"]);
            let timeout = timer_expires(&mut member).contains(&(42, 41));
            assert_eq!(json!(timeout), case["timeout_in_view_42"]);
        }
    }
}

/// The floor of a round of reports is above all that the lost member may have signed.
#[test]
fn a_collected_floor_covers_the_key() {
    use n42_network::view_report::{RecordOutcome, ViewReportRounds};
    let cases = cases("a_collected_floor_covers_the_key");
    assert_eq!(cases.len(), 8);
    let rule = EnterRule {
        schedule: tenure8(),
        epoch_length: 0,
    };
    for case in cases {
        let mut rounds = ViewReportRounds::new(1, 7, 2, rule);
        let nonce = B256::repeat_byte(7);
        rounds
            .start_round(nonce, std::time::Instant::now())
            .unwrap();
        let mut floor = None;
        for report in case["others_that_are_asked"].as_array().unwrap() {
            let member = report["member"].as_u64().unwrap() as u32;
            if let Some(enter) = report["report_enters"].as_u64()
                && let RecordOutcome::Completed(of) = rounds.record(nonce, member, 0, enter)
            {
                floor = floor.or(Some(of.floor));
            }
        }
        assert_eq!(json!(floor), case["collected_floor"], "{case}");
        assert!(floor.is_none_or(|floor| json!(floor).as_u64() >= case["in_view"].as_u64()));
    }
}

/// The numbers of the help text, taken as it says, give the least floor of every case.
#[test]
fn a_floor_that_an_operator_works_out() {
    let help = n42_consensus::NEW_DIRECTORY_HELP;
    for part in [
        "stop the old process for good",
        "at least 2f+1 OTHER members",
        "the higher one of its present view and the view that its highest certificate enters",
        "N is the highest single value of all",
        "the view after a timeout of N",
        "N + one leader tenure",
        "one above every view found for this key",
        "every floor ever given to this key",
        "the view of an entry without a certificate",
        "there is no floor: wait",
    ] {
        assert!(help.contains(part), "{part}");
    }
    let cases = cases("a_floor_that_an_operator_works_out");
    assert_eq!(cases.len(), 8);
    for case in cases {
        let of = |value: &Value| value.as_u64().unwrap();
        let read = case["other_members_read"].as_array().unwrap();
        let one = |member: &Value| {
            of(&member["present_view"]).max(of(&member["highest_certificate_enters"]))
        };
        let highest = read.iter().map(one).max().unwrap();
        let found = of(&case["highest_view_found_for_the_key"]);
        let floor = [
            tenure8().view_after_tc(highest, 0),
            highest + tenure8().tenure,
            if found > 0 { found + 1 } else { 0 },
            of(&case["highest_floor_ever_given_to_the_key"]),
            of(&case["view_entered_without_a_certificate"]),
        ]
        .into_iter()
        .max()
        .unwrap();
        let enough = read.len() >= 5;
        let least = case["least_floor"].as_u64();
        assert_eq!(enough.then_some(floor), least, "{case}");
        for low in case["too_low"].as_array().into_iter().flatten() {
            assert!(of(low) < floor, "{case}");
        }
    }
}

#[test]
fn the_only_validator() {
    let cases = cases("the_only_validator");
    assert_eq!(cases.len(), 10);
    for case in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        match case["record"].as_str().unwrap() {
            "lost" => {}
            "moved, without a signature and without an own mark" => {
                std::fs::write(&path, [0; 32]).unwrap();
            }
            "after a first start with its own mark, stopped before the first signature" => {
                let log = FileVoteLog::open(path.clone()).unwrap();
                log.mark_new_key().unwrap();
            }
            "complete" => {
                let log = FileVoteLog::open(path.clone()).unwrap();
                log.record_vote(9).unwrap();
            }
            other => panic!("{other}"),
        }
        let beside = case["beside_it"].as_str().unwrap();
        let block = if beside == "a block of view 16" {
            16
        } else {
            0
        };
        let floor = case["operator_floor"].as_u64();
        let journal = classify_journal(&path).unwrap();
        let starts =
            check_only_validator(&path, journal, floor, beside == "a snapshot").and_then(|lost| {
                match lost {
                    true => check_only_validator_followed_nothing(Ok(block)),
                    false => Ok(()),
                }
            });
        assert_eq!(json!(starts.is_ok()), case["starts"], "{case}: {starts:?}");
        if starts.is_ok() {
            let plan = p::plan_vote_floor(journal, floor, false);
            assert_ne!(plan, VoteFloorPlan::Abstain, "{case}");
        }
    }
    assert!(check_only_validator_followed_nothing(Err("unreadable".to_owned())).is_err());
}

/// A commit of `view` with everything before it, and what had arrived.
fn commit_comes(member: &mut Node, view: u64, checked: bool) {
    commit(member, view);
    if let Some(asked) = ticket(member) {
        for data in [false, true] {
            member
                .orch
                .note_arrivals_handed_up(asked, data, checked, true);
        }
        member.orch.drive_abstention_end();
    }
}

/// A commit above `view` ends the wait, one of `view` does not; with `None` none does.
fn ends_above(member: &mut Node, view: Option<u64>, at: &str) {
    assert!(member.orch.engine.is_abstaining(), "{at}");
    commit_comes(member, view.unwrap_or(500), true);
    assert!(member.orch.engine.is_abstaining(), "{at}");
    if let Some(view) = view {
        commit_comes(member, view + 1, true);
        assert!(!member.orch.engine.is_abstaining(), "{at}");
        assert!(member.orch.engine.vote_floor() >= view, "{at}");
    }
}

#[test]
fn a_floor_from_reports_only_where_the_start_allows_it() {
    let cases = cases("a_floor_from_reports_only_where_the_start_allows_it");
    assert_eq!(cases.len(), 16);
    for case in cases {
        let at = case.to_string();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let record = case["record"].as_str().unwrap();
        match record {
            "lost" => {}
            "there, with 0 bytes" => std::fs::write(&path, []).unwrap(),
            "there, with 32 zero bytes" => std::fs::write(&path, [0; 32]).unwrap(),
            "waits, a floor of 30 from the operator is on disk" => {
                drop(started_by(dir.path(), Some(30), false).unwrap());
            }
            waits if waits.starts_with("waits") => {
                let collected = waits.contains("a collected floor of 24 is on disk");
                let mut member = started_by(dir.path(), None, collected).unwrap();
                if collected {
                    let engine = &mut member.orch.engine;
                    assert_eq!(engine.adopt_view_report_floor(24).unwrap(), Some(24));
                }
                if waits.contains("a message was lost unchecked") {
                    assert!(member.orch.engine.lose_unchecked_message());
                }
            }
            other => panic!("{other}"),
        }
        let allowed = case["floor_from_reports_allowed"].as_bool().unwrap_or(true);
        let started = started_by(dir.path(), case["operator_floor"].as_u64(), allowed);
        if case["start_is_refused"] == true {
            assert!(started.is_err(), "{at}");
            assert_eq!(load_wait(&path).unwrap().unwrap().least, 24, "{at}");
            continue;
        }
        let mut member = match started {
            Ok(member) => member,
            Err(_) if case["that_start_may_be_refused"] == true => continue,
            Err(error) => panic!("{at}: {error}"),
        };
        let collects = member.orch.view_report_collecting();
        assert_eq!(json!(collects), case["collects_a_floor"], "{at}");
        if collects {
            let engine = &mut member.orch.engine;
            assert_eq!(engine.adopt_view_report_floor(24).unwrap(), Some(24));
        }
        let wait = load_wait(&path).unwrap().unwrap();
        let on_disk = match wait.given {
            0 if wait.collected => wait.least,
            given => given,
        };
        assert_eq!(
            json!(on_disk),
            case["floor_on_disk_before_a_commit"],
            "{at}"
        );
        let ends = case["a_commit_above_this_view_ends_the_wait"].as_u64();
        ends_above(&mut member, ends, &at);
    }
}

/// A member with a lost record. The one with a complete record hears no own message yet.
#[test]
fn a_loss_while_it_waits_above_an_own_message() {
    let cases = cases("a_loss_while_it_waits_above_an_own_message");
    assert_eq!(cases.len(), 6);
    let mut run = 0;
    for case in cases {
        let at = case.to_string();
        let dir = tempfile::tempdir().unwrap();
        let mut member = match case["member_before"].as_str().unwrap() {
            "lost record, given floor" => started_by(dir.path(), Some(22), false).unwrap(),
            "lost record, collected floor" => {
                let mut member = started_by(dir.path(), None, true).unwrap();
                member.orch.engine.adopt_view_report_floor(22).unwrap();
                member
            }
            "complete record" => continue,
            other => panic!("{other}"),
        };
        run += 1;
        let own = case["own_message_heard_of_view"].as_u64().unwrap();
        member.orch.engine.note_own_signed_view(own, true);
        assert_eq!(case["then_a_message_is_lost_unchecked"], true);
        commit_comes(&mut member, own + 1, false);
        assert!(member.orch.engine.is_abstaining(), "{at}");
        drop(member);
        let floor = case["floor_in_the_command_of_the_next_start"].as_u64();
        let mut member = started_by(dir.path(), floor, true).unwrap_or_else(|_| {
            assert_eq!(case["that_start_may_be_refused"], true, "{at}");
            started_by(dir.path(), None, true).unwrap()
        });
        commit_comes(&mut member, own + 5, true);
        assert!(member.orch.engine.is_abstaining(), "{at}: the bar stands");
        let collected = case["floor_collected_after_that"].as_u64().unwrap();
        let engine = &mut member.orch.engine;
        engine.adopt_view_report_floor(collected).unwrap();
        if collected > own {
            ends_above(&mut member, case["commit_must_be_above"].as_u64(), &at);
        } else {
            // The member is above both by now, and so is its floor.
            commit_comes(&mut member, own + 110, true);
            assert!(!member.orch.engine.is_abstaining(), "{at}");
        }
    }
    assert_eq!(run, 3);
}

/// The engine's part: what the network hands up of these messages. That a true one is handed
/// up whatever else its peer brought, and a false one is not, is tested over real gossip
/// (`own_key_tests.rs`). No road here loses a message whose copies stay away.
#[test]
fn messages_that_give_way_in_the_wait() {
    let cases = cases("messages_that_give_way_in_the_wait");
    assert_eq!(cases.len(), 9);
    let mut run = 0;
    for case in cases {
        if case["no_copy_can_come_any_more"] == true {
            continue;
        }
        run += 1;
        assert_eq!(case["floor"], "22, from the operator");
        let dir = tempfile::tempdir().unwrap();
        let mut member = started_by(dir.path(), Some(22), false).unwrap();
        for brought in case["brings"].as_array().unwrap() {
            let message = brought["messages"].as_str().unwrap();
            if message == "the true one of the own key in view 80" {
                member.orch.engine.note_own_signed_view(80, true);
            } else {
                assert!(message.starts_with("false ones"), "{message}");
            }
        }
        let ends = case["a_commit_above_this_view_ends_the_wait"].as_u64();
        ends_above(&mut member, ends, &case.to_string());
    }
    assert_eq!(run, 5);
}
