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
use crate::persistence::{self as p, JournalState, VoteFloorPlan};
use crate::wait_record::load_wait;

#[path = "own_key.rs"]
mod own_key;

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
    let high_qc = by_others(node, &vote_qc(8));
    for sender in senders {
        let message = h2_v4_timeout_signing_message(identity(), view);
        let timeout = n42_primitives::consensus::TimeoutMessage {
            view,
            high_qc: high_qc.clone(),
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
    let refused = given_floor_of_a_start(&used, journal, Some(floor), None).unwrap_err();
    assert!(refused.to_string().contains("new data directory"));
    log_of(dir, member + 10)
}

/// A start whose command has the floor and the flag of a first start; `import` is the least
/// floor of the import, or why it is not the named one.
fn first_start(
    member: u8,
    path: &std::path::Path,
    floor: Option<u64>,
    import: Result<u64, String>,
) -> Result<Node, String> {
    let text = |error: std::io::Error| error.to_string();
    let journal = classify_journal(path).map_err(text)?;
    let given = given_floor_of_a_start(path, journal, floor, Some(import)).map_err(text)?;
    given.record(path).map_err(text)?;
    if !given.first_start {
        return Ok(tenure8_member(member, path, floor));
    }
    let log = FileVoteLog::open(path.to_path_buf()).map_err(text)?;
    assert_eq!(log.begin_first_start().map_err(text)?, floor.unwrap());
    drop(log);
    Ok(tenure8_member(member, path, None))
}

/// The flag of a first start changes nothing here, whatever the import says.
fn assert_the_flag_is_left_out(path: &std::path::Path, floor: Option<u64>) {
    let journal = classify_journal(path).unwrap();
    let without = given_floor_of_a_start(path, journal, floor, None).unwrap();
    for import in [Ok(2), Err("another head".to_owned())] {
        let with = given_floor_of_a_start(path, journal, floor, Some(import)).unwrap();
        assert_eq!(with, without);
        assert!(!with.first_start);
    }
}

#[test]
fn a_floor_left_in_the_command() {
    let mut all = cases("a_floor_left_in_the_command");
    assert_eq!(all.len(), 3);
    let flagged = cases("a_first_start_flag_left_beside_a_floor");
    assert_eq!(flagged.len(), 2);
    all.extend(flagged);
    let cases = all;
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
            if case["first_start_flag"] == true {
                assert_eq!(case["first_start_flag_left_out_with_a_warning"], true);
                assert_the_flag_is_left_out(&path, floor);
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

#[test]
fn timeouts_below_the_floor() {
    let cases = cases("timeouts_below_the_floor");
    assert_eq!(cases.len(), 3);
    for case in cases {
        let dir = tempfile::tempdir().unwrap();
        let floor = case["operator_floor"].as_u64();
        let flag = case["start"].as_str().unwrap().contains("with its flag");
        let mut member = match flag {
            true => {
                std::fs::create_dir_all(log_of(&dir, 3).parent().unwrap()).unwrap();
                first_start(3, &log_of(&dir, 3), floor, Ok(10)).unwrap()
            }
            false => tenure8_member(3, &log_of(&dir, 3), floor),
        };
        assert_eq!(json!(member.orch.engine.is_abstaining()), case["abstains"]);
        assert_eq!(member.orch.engine.given_floor(), floor.filter(|_| !flag));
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
    let mut all = cases("a_floor_left_in_the_command_of_an_abstaining_member");
    assert_eq!(all.len(), 2);
    let flagged = cases("a_first_start_flag_at_an_abstaining_member");
    assert_eq!(flagged.len(), 1);
    all.extend(flagged);
    let cases = all;
    for case in cases {
        for starts in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let path = in_a_new_directory(&dir, 1, 17);
            let mut member = tenure8_member(1, &path, Some(17));
            enter(&mut member, 9);
            enter(&mut member, 24);
            drop(member);
            let floor = case["operator_floor"].as_u64();
            if case["first_start_flag_left_out_with_a_warning"] == true {
                // Its floor was held against what is stored at the first start.
                crate::given_floor::prove_given_floor(&path, || Ok(0)).unwrap();
                assert_the_flag_is_left_out(&path, floor);
            }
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
                    assert!(member.orch.engine.lose_unchecked_message(true));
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
            "complete record" => started_by(dir.path(), Some(0), false).unwrap(),
            other => panic!("{other}"),
        };
        let own = case["own_message_heard_of_view"].as_u64().unwrap();
        member.orch.engine.note_own_signed_view(own);
        assert!(member.orch.engine.is_abstaining(), "{at}");
        let lost = case["then_a_message_is_lost_unchecked"] == true;
        if lost {
            // Under a floor of the operator only one that names the own key counts.
            commit(&mut member, own + 1);
            let asked = ticket(&mut member).unwrap();
            for data in [false, true] {
                member
                    .orch
                    .note_arrivals_handed_up(asked, data, false, false);
            }
            member.orch.drive_abstention_end();
            assert!(member.orch.engine.is_abstaining(), "{at}");
        }
        drop(member);
        let floor = case["floor_in_the_command_of_the_next_start"].as_u64();
        let mut member = started_by(dir.path(), floor, true).unwrap_or_else(|_| {
            assert_eq!(case["that_start_may_be_refused"], true, "{at}");
            started_by(dir.path(), None, true).unwrap()
        });
        if !lost {
            ends_above(&mut member, case["commit_must_be_above"].as_u64(), &at);
            continue;
        }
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
                member.orch.engine.note_own_signed_view(80);
            } else {
                assert!(message.starts_with("false ones"), "{message}");
            }
        }
        let ends = case["a_commit_above_this_view_ends_the_wait"].as_u64();
        ends_above(&mut member, ends, &case.to_string());
    }
    assert_eq!(run, 5);
}

/// Every member sends a Timeout and gets those of the others. Returns how many did.
fn time_out_together(nodes: &mut [Node]) -> usize {
    let mut timeouts = Vec::new();
    for node in nodes.iter_mut() {
        while node.orch.output_rx.try_recv().is_ok() {}
        node.orch.engine.on_timeout().unwrap();
        while let Ok(output) = node.orch.output_rx.try_recv() {
            if let EngineOutput::BroadcastMessage(message @ ConsensusMessage::Timeout(_)) = output {
                timeouts.push((node.orch.engine.my_index(), message));
            }
        }
    }
    for node in nodes {
        for (sender, message) in &timeouts {
            if *sender != node.orch.engine.my_index() {
                // The fourth comes after the TC.
                let _ = node
                    .orch
                    .engine
                    .process_event(ConsensusEvent::Message(message.clone()));
            }
        }
    }
    timeouts.len()
}

/// All members start from one import with one floor. With the flag the chain goes on: the
/// views up to the floor pass by Timeouts, and the first one above it has votes. A restart
/// in between needs no flag. With the floor alone nobody signs.
#[test]
fn a_whole_chain_starts_from_one_head_with_the_flag() {
    const F: u64 = 17;
    for flag in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let start = |i: u8| {
            let path = log_of(&dir, i);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            match flag {
                true => first_start(i, &path, Some(F), Ok(F)).unwrap(),
                false => tenure8_member(i, &path, Some(F)),
            }
        };
        let mut nodes: Vec<Node> = (0..N).map(start).collect();
        if !flag {
            assert!(nodes.iter().all(|node| node.orch.engine.is_abstaining()));
            assert_eq!(time_out_together(&mut nodes), 0);
            assert!(!nodes.iter_mut().any(has_signed));
            continue;
        }
        for round in 0..8 {
            if nodes[0].orch.engine.current_view() > F {
                break;
            }
            for node in &mut nodes {
                let view = node.orch.engine.current_view();
                assert!(!node.orch.engine.is_abstaining());
                assert_eq!(
                    node.orch.engine.vote_floor(),
                    F,
                    "round {round}, view {view}"
                );
            }
            assert_eq!(time_out_together(&mut nodes), usize::from(N));
            if round == 0 {
                drop(nodes.remove(1));
                nodes.insert(1, tenure8_member(1, &log_of(&dir, 1), None));
            }
        }
        let view = nodes[0].orch.engine.current_view();
        assert!(view > F);
        let leader = (view / 8 % u64::from(N)) as u32;
        for node in &mut nodes {
            assert_eq!(node.orch.engine.current_view(), view);
            if node.orch.engine.my_index() != leader {
                let on = QuorumCertificate::genesis();
                assert_eq!(offer(node, view, &on, block("A")).len(), 1);
            }
        }
    }
}

/// A chain that stands: one member goes on in its old directory, two begin anew from the
/// head where it stands, one is off. With the flag the three go on together, with the
/// floor alone the new ones sign nothing.
#[test]
fn members_that_begin_anew_beside_one_that_goes_on() {
    const F: u64 = 17;
    for flag in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let start = |i: u8| {
            let path = log_of(&dir, i);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            match (i, flag) {
                (0, _) => tenure8_member(i, &path, Some(0)),
                (_, true) => first_start(i, &path, Some(F), Ok(F)).unwrap(),
                (_, false) => tenure8_member(i, &path, Some(F)),
            }
        };
        let mut nodes: Vec<Node> = (0..3).map(start).collect();
        for _ in 0..8 {
            if nodes[0].orch.engine.current_view() > F {
                break;
            }
            let sent = time_out_together(&mut nodes);
            assert_eq!(sent, if flag { 3 } else { 1 });
        }
        if !flag {
            assert!(!nodes[1..].iter_mut().any(has_signed));
            assert!(nodes[1..].iter().all(|n| n.orch.engine.is_abstaining()));
            continue;
        }
        let view = nodes[0].orch.engine.current_view();
        assert!(view > F);
        let leader = (view / 8 % u64::from(N)) as u32;
        let mut votes = 0;
        for node in &mut nodes {
            assert_eq!(node.orch.engine.current_view(), view);
            if node.orch.engine.my_index() != leader {
                let on = QuorumCertificate::genesis();
                votes += offer(node, view, &on, block("A")).len();
                // One block for one view.
                assert_eq!(offer(node, view, &on, block("B")), []);
            }
        }
        assert!(votes >= 2);
    }
}

/// The flag needs a floor above the import, the named head and a directory without a trace
/// of a node. A refusal writes nothing.
#[test]
fn a_first_start_is_refused_beside_anything_else() {
    let other = || Err("the import ends at another block".to_owned());
    for (floor, import) in [
        (None, Ok(12)),
        (Some(0), Ok(12)),
        (Some(11), Ok(12)),
        (Some(20), other()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let error = first_start(1, &path, floor, import).err().unwrap();
        assert!(error.contains("--consensus.first-start-head"), "{error}");
        assert!(error.contains("ONE and the same import"), "{error}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
    // A used directory, and one whose record is lost.
    for file in [
        "locked_qc.bin",
        "consensus_state.json",
        "vote_record_loss.bin",
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), b"").unwrap();
        let path = dir.path().join("vote_log.bin");
        let journal = JournalState::Missing;
        assert!(given_floor_of_a_start(&path, journal, Some(20), Some(Ok(12))).is_err());
        assert!(!path.exists(), "{file}");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = log_of(&dir, 1);
    drop(tenure8_member(1, &path, None));
    assert!(first_start(1, &path, Some(20), Ok(12)).is_err());
    assert!(tenure8_member(1, &path, None).orch.engine.is_abstaining());
}

/// Stopped between its two writes, the member waits; the flag may be given again until its
/// floor was held against what is stored, and no more after that or after an own message.
#[test]
fn a_first_start_that_was_cut_short_waits() {
    let begun = |dir: &tempfile::TempDir| {
        let path = dir.path().join("vote_log.bin");
        given_floor_of_a_start(&path, JournalState::Missing, Some(20), Some(Ok(12)))
            .unwrap()
            .record(&path)
            .unwrap();
        path
    };
    let dir = tempfile::tempdir().unwrap();
    let path = begun(&dir);
    assert!(tenure8_member(1, &path, None).orch.engine.is_abstaining());
    let member = first_start(1, &path, Some(20), Ok(12)).unwrap();
    assert!(!member.orch.engine.is_abstaining());
    assert_eq!(member.orch.engine.vote_floor(), 20);
    drop(member);
    // It is an ordinary record now, and its floor needs no other explanation.
    assert_the_flag_is_left_out(&path, Some(20));
    let member = started_by(dir.path(), None, false).unwrap();
    assert!(!member.orch.engine.is_abstaining());
    assert_eq!(member.orch.engine.vote_floor(), 20);

    let dir = tempfile::tempdir().unwrap();
    let path = begun(&dir);
    crate::given_floor::prove_given_floor(&path, || Ok(12)).unwrap();
    assert_the_flag_is_left_out(&path, Some(20));
    let log = FileVoteLog::open(path.clone()).unwrap();
    assert!(log.begin_first_start().is_err());
    drop(log);
    assert!(tenure8_member(1, &path, None).orch.engine.is_abstaining());
}

#[test]
fn the_flag_of_a_first_start_names_a_head() {
    use crate::given_floor::take_first_start_flag;
    let hash = format!("{:#x}", B256::repeat_byte(7));
    let take = |args: &[&str]| take_first_start_flag(args.iter().map(std::ffi::OsString::from));
    let head = format!("41:{hash}");
    let joined = format!("--consensus.first-start-head={head}");
    for args in [
        vec!["node", "--consensus.first-start-head", &head, "--full"],
        vec!["node", &joined, "--full"],
    ] {
        let (rest, named) = take(&args).unwrap();
        assert_eq!(rest, ["node", "--full"]);
        assert_eq!(named, Some((41, B256::repeat_byte(7))));
    }
    assert_eq!(take(&["node"]).unwrap().1, None);
    for args in [
        vec!["--consensus.first-start-head"],
        vec!["--consensus.first-start-head", "41"],
        vec!["--consensus.first-start-head", "41:0x07"],
        vec![&joined, &joined],
    ] {
        assert!(take(&args).is_err(), "{args:?}");
    }
}
