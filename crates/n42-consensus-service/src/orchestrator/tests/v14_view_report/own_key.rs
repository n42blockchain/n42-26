//! A member that hears its own key: what counts, and what follows. The two files of shared
//! vectors are byte-exact copies.

use super::*;
use crate::halt::{FINAL_HALT_FILE, HALT_FILE, Halt, HaltReason};
use crate::wait_record::{WaitReason, load_signer_state};
use n42_consensus::OwnKeyHalt;

const FIRST: &str =
    include_str!("../../../../../n42-network/tests/fixtures/v14-lost-records/own-messages-1.json");
const SECOND: &str =
    include_str!("../../../../../n42-network/tests/fixtures/v14-lost-records/own-messages-2.json");

const KINDS: [&str; 5] = ["proposal", "vote", "commit_vote", "timeout", "new_view"];

/// A message of `kind` that this member's key signed.
fn own_message(member: &Node, kind: &str, view: u64, block_hash: B256) -> ConsensusMessage {
    let engine = &member.orch.engine;
    let (me, profile) = (engine.my_index(), engine.signing_profile());
    let sign = |message: &[u8]| profile.sign(&test_key(me as u8), message);
    match kind {
        "proposal" => ConsensusMessage::Proposal(n42_primitives::consensus::Proposal {
            view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: me,
            signature: sign(&profile.proposal_message(view, block_hash, &None)),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        }),
        "vote" => ConsensusMessage::Vote(n42_primitives::consensus::Vote {
            view,
            block_hash,
            voter: me,
            signature: sign(&profile.vote_message(view, block_hash)),
        }),
        "commit_vote" => ConsensusMessage::CommitVote(n42_primitives::consensus::CommitVote {
            view,
            block_hash,
            voter: me,
            signature: sign(&profile.commit_message(view, block_hash, B256::ZERO)),
        }),
        "timeout" => ConsensusMessage::Timeout(n42_primitives::consensus::TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: me,
            signature: sign(&profile.timeout_message(view)),
        }),
        "new_view" => ConsensusMessage::NewView(n42_primitives::consensus::NewView {
            view,
            timeout_cert: quorum_tc(view - 1, [1, 2, 3], QuorumCertificate::genesis()),
            leader: me,
            signature: sign(&profile.new_view_message(view)),
        }),
        other => panic!("{other}"),
    }
}

fn hear(member: &mut Node, kind: &str, view: u64) {
    let message = own_message(member, kind, view, block("A"));
    let _ = member
        .orch
        .engine
        .process_event(ConsensusEvent::Message(message));
}

/// A member that signs, in view 11.
fn signing(dir: &std::path::Path) -> Node {
    let mut member = started_by(dir, Some(0), false).unwrap();
    commit_comes(&mut member, 10, true);
    assert!(!member.orch.engine.is_abstaining());
    assert_eq!(member.orch.engine.current_view(), 11);
    member
}

/// A member that waited with a given floor of 22 and signs again, in view 24.
fn returned(dir: &std::path::Path) -> Node {
    let mut member = started_by(dir, Some(22), false).unwrap();
    ends_above(&mut member, Some(22), "given");
    assert_eq!(member.orch.engine.current_view(), 24);
    member
}

/// The member sends nothing: no Timeout when its timer ends, no other message.
fn is_silent(member: &mut Node) -> bool {
    while member.orch.output_rx.try_recv().is_ok() {}
    member.orch.engine.on_timeout().unwrap();
    !has_signed(member)
}

/// Any message above all that the member may have signed sends it back to waiting, on disk
/// first, and only a commit above that message ends the wait. What it entered counts as its
/// own. The next one is counted on.
#[test]
fn a_member_that_signs_and_hears_its_key_above_all_it_signed_waits() {
    for (round, kind) in KINDS.into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let mut member = signing(dir.path());
        hear(&mut member, kind, 11);
        assert!(!member.orch.engine.is_abstaining(), "{kind} of its view");

        hear(&mut member, kind, 30);
        assert!(member.orch.engine.is_abstaining(), "{kind}");
        assert!(is_silent(&mut member), "{kind}");
        let wait = load_wait(&path).unwrap().unwrap();
        assert_eq!(
            (wait.reason, wait.given, wait.own_view, wait.count),
            (WaitReason::OwnMessage, 30, 30, 1)
        );
        // A floor in the command does nothing, a restart neither.
        for floor in [None, Some(0), Some(7), Some(90)].into_iter().take(round) {
            drop(member);
            member = started_by(dir.path(), floor, false).unwrap();
            assert!(is_silent(&mut member), "{kind}, {floor:?}");
        }
        // A further one raises the view and is not counted.
        hear(&mut member, kind, 35);
        assert_eq!(load_wait(&path).unwrap().unwrap().count, 1);
        ends_above(&mut member, Some(35), kind);

        let state = load_signer_state(&path).unwrap().unwrap();
        assert_eq!((state.base, state.count), (37, 1));
        drop(member);
        let mut member = started_by(dir.path(), None, false).unwrap();
        hear(&mut member, kind, 37);
        assert!(!member.orch.engine.is_abstaining(), "{kind}: from before");
        assert_eq!(member.orch.engine.own_key_count(), 1);
    }
}

/// What the member may have signed itself, and what it does not write down before it
/// signs, shows nothing.
#[test]
fn own_messages_handed_back() {
    let read = |file: &str, sha256: &str| {
        let digest = Sha256::digest(file.as_bytes());
        assert_eq!(alloy_primitives::hex::encode(digest), sha256);
        let file: Value = serde_json::from_str(file).unwrap();
        file["vectors"].as_array().unwrap().clone()
    };
    let mut vectors = read(
        FIRST,
        "616cbeb42b3be464116eeb33c61d33f5c3d05e24361b138c01b3743b01d17f37",
    );
    vectors.extend(read(
        SECOND,
        "e72261b7b3aafc4fece767e0f44ceb25371e3e526c30207e99e6cca1f0e4128b",
    ));
    let mut run = 0;
    for vector in vectors {
        let name = vector["name"].as_str().unwrap();
        // A report goes to the member that asked, and the check of it knows no own one; a
        // header is looked at only while the member waits. Two blocks for one view: in
        // `two_blocks_for_one_view_halt_at_any_time`.
        if ["view_report", "header"].contains(&vector["message"].as_str().unwrap_or(""))
            || name.starts_with("own_message_for_another_block")
        {
            continue;
        }
        let kinds = match vector["messages"].as_array() {
            Some(kinds) => kinds.clone(),
            None => vec![vector["message"].clone()],
        };
        let above = name == "own_timeout_above_the_record";
        for when in vector["handed_back"].as_array().unwrap() {
            for kind in &kinds {
                run += 1;
                let dir = tempfile::tempdir().unwrap();
                let mut member = match when.as_str().unwrap() {
                    "during_the_wait" => {
                        let mut member = started_by(dir.path(), Some(22), false).unwrap();
                        commit_comes(&mut member, 10, true);
                        member
                    }
                    _ => returned(dir.path()),
                };
                if when == "after_a_restart" {
                    drop(member);
                    member = started_by(dir.path(), None, false).unwrap();
                }
                let waits = member.orch.engine.is_abstaining();
                let entered = member.orch.engine.current_view();
                let view = entered + if above { 20 } else { 0 };
                hear(&mut member, kind.as_str().unwrap(), view);
                let follows = match (waits, member.orch.engine.is_abstaining()) {
                    (false, true) => "waits",
                    _ => "nothing",
                };
                let allowed = vector["follows_one_of"]
                    .as_array()
                    .cloned()
                    .unwrap_or_else(|| vec![vector["follows"].clone()]);
                assert!(allowed.contains(&json!(follows)), "{name}, {when}, {kind}");
                assert_eq!(follows == "waits", above, "{name}, {when}, {kind}");
                if waits {
                    ends_above(&mut member, Some(22), name);
                }
            }
        }
    }
    assert_eq!(run, 3 + 2 + 8 + 2);
}

/// A Timeout or NewView may stand beside a vote that did not come back: above a collected
/// floor too it asks for a commit above it. Such a message is not counted; above a given
/// floor it is, once.
#[test]
fn an_own_timeout_during_a_wait_asks_for_a_commit_above_it() {
    for (given, count) in [(true, 1), (false, 0)] {
        for kind in ["timeout", "new_view"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            let mut member = match given {
                true => started_by(dir.path(), Some(22), false).unwrap(),
                false => {
                    let mut member = started_by(dir.path(), None, true).unwrap();
                    member.orch.engine.adopt_view_report_floor(22).unwrap();
                    member
                }
            };
            for view in [12, 40, 45] {
                hear(&mut member, kind, view);
            }
            assert_eq!(load_wait(&path).unwrap().unwrap().count, count);
            ends_above(&mut member, Some(45), kind);
            assert_eq!(load_signer_state(&path).unwrap().unwrap().count, count);
        }
    }
}

/// The write fails: the member is silent all the same, no commit ends that, and the write
/// is tried again.
#[test]
fn a_wait_that_cannot_be_written_is_a_wait() {
    // Without a floor nothing looks for the end, and the write is tried again all the same.
    for (signs, committed) in [(true, false), (true, true), (false, false)] {
        let dir = tempfile::tempdir().unwrap();
        let (here, away) = (dir.path().join("here"), dir.path().join("away"));
        std::fs::create_dir(&here).unwrap();
        let mut member = match signs {
            true => signing(&here),
            false => started_by(&here, None, false).unwrap(),
        };
        std::fs::rename(&here, &away).unwrap();
        hear(&mut member, "vote", 30);
        assert!(is_silent(&mut member));
        if committed {
            commit_comes(&mut member, 31, true);
            assert!(member.orch.engine.is_abstaining());
        }
        let before = load_wait(&away.join("vote_log.bin")).unwrap();
        assert_eq!(before.map(|wait| wait.own_view), (!signs).then_some(0));
        std::fs::rename(&away, &here).unwrap();
        member.orch.engine.recheck_abstention_end();
        let wait = load_wait(&here.join("vote_log.bin")).unwrap().unwrap();
        assert_eq!((wait.own_view, wait.count), (30, u32::from(signs)));
    }
}

/// A block that came before the own message gets no vote after it.
#[test]
fn a_proposal_in_hand_gets_no_vote_after_an_own_message() {
    let dir = tempfile::tempdir().unwrap();
    let mut member = tenure8_member(3, &log_of(&dir, 3), Some(0));
    enter(&mut member, 9);
    hear(&mut member, "vote", 40);
    assert_eq!(offer(&mut member, 16, &vote_qc(8), block("A")), []);
    assert!(is_silent(&mut member));
}

/// The network may show a view that the member has signed in meanwhile.
#[test]
fn a_view_shown_late_is_held_against_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let mut member = returned(dir.path());
    let base = member.orch.engine.own_key_base();
    member.orch.engine.note_own_signed_view(base);
    assert!(!member.orch.engine.is_abstaining());
    member.orch.engine.note_own_signed_view(base + 1);
    assert!(member.orch.engine.is_abstaining());
}

/// What a member does that hears its key: `waits`, `halts` or `nothing`.
fn follows(member: &Node) -> &'static str {
    let engine = &member.orch.engine;
    match (engine.own_key_halt().is_some(), engine.is_abstaining()) {
        (true, _) => "halts",
        (false, true) => "waits",
        (false, false) => "nothing",
    }
}

/// A plain start after people have ended a halt.
fn again(dir: &std::path::Path, member: Node) -> Node {
    drop(member);
    started_by(dir, None, true).unwrap()
}

/// Hears the key 10 views above all before; in a wait that is no halt.
fn hear_higher(member: &mut Node, view: &mut u64) {
    *view = member.orch.engine.own_key_base().max(*view) + 10;
    hear(member, "vote", *view);
}

#[test]
fn own_messages_and_the_count() {
    let cases = cases("own_messages_and_the_count");
    assert_eq!(cases.len(), 8);
    for case in cases {
        for restarts in [false, true] {
            let at = format!("{case}, {restarts}");
            let dir = tempfile::tempdir().unwrap();
            let mut view = match case["start"].as_str().unwrap().starts_with("lost record") {
                true => 22,
                false => 0,
            };
            let mut member = match case["start"].as_str().unwrap() {
                "lost record, collected floor" => started_by(dir.path(), None, true).unwrap(),
                "lost record, given floor" => started_by(dir.path(), Some(22), false).unwrap(),
                "complete record" => signing(dir.path()),
                "second signer halt that people have ended" => {
                    let mut member = signing(dir.path());
                    hear_higher(&mut member, &mut view);
                    ends_above(&mut member, Some(view), &at);
                    hear_higher(&mut member, &mut view);
                    assert_eq!(follows(&member), "halts", "{at}");
                    commit_comes(&mut member, view + 1, true);
                    assert!(is_silent(&mut member), "{at}: no commit ends it");
                    let mut member = again(dir.path(), member);
                    assert_eq!(follows(&member), "waits", "{at}");
                    assert!(is_silent(&mut member), "{at}");
                    member
                }
                other => panic!("{other}"),
            };
            let collected = case["start"] == "lost record, collected floor";
            let collect = |member: &mut Node| {
                if collected {
                    let engine = &mut member.orch.engine;
                    engine.adopt_view_report_floor(22).unwrap();
                }
            };
            collect(&mut member);
            for _ in 0..case["own_messages_above_the_floor_in_the_wait"]
                .as_u64()
                .unwrap()
            {
                hear_higher(&mut member, &mut view);
                assert_eq!(follows(&member), "waits", "{at}");
                if restarts {
                    member = again(dir.path(), member);
                    collect(&mut member);
                }
            }
            for step in [
                "first_one_above_the_base_after_the_return",
                "first_one_after_the_next_return",
            ] {
                let expected = case[step].as_str().unwrap();
                if expected.is_empty() {
                    break;
                }
                if member.orch.engine.is_abstaining() {
                    commit_comes(&mut member, view.max(22) + 1, true);
                    assert_eq!(follows(&member), "nothing", "{at}: the return");
                }
                if restarts {
                    member = again(dir.path(), member);
                }
                hear_higher(&mut member, &mut view);
                assert_eq!(follows(&member), expected, "{at}, {step}");
            }
        }
    }
}

/// Another block for a view and kind that this process signed for: at any time, below every
/// base, and after the return as in a wait. After a restart the blocks are not known.
#[test]
fn two_blocks_for_one_view_halt_at_any_time() {
    let file: Value = serde_json::from_str(SECOND).unwrap();
    let mut run = 0;
    for vector in file["vectors"].as_array().unwrap() {
        if !vector["name"]
            .as_str()
            .unwrap()
            .starts_with("own_message_for_another_block")
        {
            continue;
        }
        for when in vector["handed_back"].as_array().unwrap() {
            run += 1;
            let dir = tempfile::tempdir().unwrap();
            let path = log_of(&dir, 3);
            // It votes for A in view 16.
            let mut member = tenure8_member(3, &path, Some(0));
            enter(&mut member, 9);
            assert_eq!(offer(&mut member, 16, &vote_qc(8), block("A")).len(), 1);
            let mut expected = "halts";
            if when == "during_the_wait" {
                hear(&mut member, "vote", 40);
                assert_eq!(follows(&member), "waits");
            } else if when == "after_a_restart" {
                drop(member);
                member = tenure8_member(3, &path, None);
                expected = "nothing";
            }
            let before = follows(&member);
            hear(&mut member, "vote", 16);
            assert_eq!(follows(&member), before, "its own vote");
            let other = own_message(&member, "vote", 16, block("B"));
            let _ = member
                .orch
                .engine
                .process_event(ConsensusEvent::Message(other));
            assert_eq!(follows(&member), expected, "{when}");
            if expected == "halts" {
                assert!(is_silent(&mut member), "{when}");
            }
            let allowed = vector["follows_one_of"].as_array().unwrap();
            assert!(allowed.contains(&json!(expected)));
        }
    }
    assert_eq!(run, 3);
}

/// What this process signed for before a wait is known after it.
#[test]
fn a_second_block_is_noticed_after_a_wait_too() {
    let dir = tempfile::tempdir().unwrap();
    let mut member = tenure8_member(3, &log_of(&dir, 3), Some(0));
    enter(&mut member, 9);
    assert_eq!(offer(&mut member, 16, &vote_qc(8), block("A")).len(), 1);
    hear(&mut member, "vote", 40);
    ends_above(&mut member, Some(40), "own message");
    let other = own_message(&member, "vote", 16, block("B"));
    receive_own(&mut member, other);
    assert_eq!(follows(&member), "halts");
    assert!(is_silent(&mut member));
}

fn receive_own(member: &mut Node, message: ConsensusMessage) {
    let _ = member
        .orch
        .engine
        .process_event(ConsensusEvent::Message(message));
}

/// The kinds that this engine signs are noted before they leave, a leader's too.
#[test]
fn every_block_signed_for_is_noted() {
    use n42_consensus::OwnKind;
    let dir = tempfile::tempdir().unwrap();
    let mut member = tenure8_member(3, &log_of(&dir, 3), Some(0));
    enter(&mut member, 9);
    offer(&mut member, 16, &vote_qc(8), block("A"));
    let blocks = member.orch.engine.own_blocks();
    let other = |kind| blocks.other_than(16, kind, block("B"));
    assert_eq!(other(OwnKind::Vote), Some(block("A")));
    assert_eq!(other(OwnKind::CommitVote), None);
    // Every signature for a block has its note beside it.
    for (file, count) in [
        (
            include_str!("../../../../../n42-consensus/src/protocol/proposal.rs"),
            4,
        ),
        (
            include_str!("../../../../../n42-consensus/src/protocol/voting.rs"),
            1,
        ),
    ] {
        let code: String = file.split_whitespace().collect();
        let noted = code
            .split("self.sign_consensus_message(")
            .skip(1)
            .filter(|rest| {
                let line = rest.split_once(")?;").unwrap().1;
                line.starts_with("self.note_signed_for(")
            })
            .count();
        assert_eq!(noted, count);
        assert_eq!(code.matches("self.sign_consensus_message(").count(), count);
    }
}

/// The halt of a second signer: with its file gone the member waits above the message. A
/// double signature stands without its file, and the file comes back.
#[test]
fn what_is_left_of_a_halt_without_its_file() {
    for double in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut member = signing(dir.path());
        member.orch = member
            .orch
            .with_halt(Arc::new(Halt::open(dir.path()).unwrap()));
        member.orch.halt_for_the_own_key();
        assert!(!member.orch.halted());
        hear(&mut member, "vote", 30);
        ends_above(&mut member, Some(30), "first");
        if double {
            let engine = &mut member.orch.engine;
            engine
                .own_blocks()
                .note(12, n42_consensus::OwnKind::Vote, block("A"));
            let profile = engine.signing_profile();
            engine.note_own_other_block(n42_consensus::OwnSigned {
                view: 12,
                kind: n42_consensus::OwnKind::Vote,
                block: block("B"),
                signature: profile.sign(&test_key(0), &profile.vote_message(12, block("B"))),
            });
        } else {
            hear(&mut member, "vote", 50);
        }
        member.orch.halt_for_the_own_key();
        assert!(member.orch.halted());
        let evidence = Halt::open(dir.path()).unwrap().evidence().unwrap();
        assert_eq!(
            matches!(evidence.reason, HaltReason::OwnDoubleSignature { .. }),
            double
        );
        std::fs::remove_file(dir.path().join(HALT_FILE)).unwrap();
        assert_eq!(dir.path().join(FINAL_HALT_FILE).exists(), double);
        assert_eq!(Halt::open(dir.path()).unwrap().is_halted(), double);
        assert_eq!(dir.path().join(HALT_FILE).exists(), double);
        if !double {
            let mut member = again(dir.path(), member);
            ends_above(&mut member, Some(50), "after the halt");
        }
    }
}

/// The view could not be written before the halt: then the halt is final.
#[test]
fn a_second_signer_that_the_vote_log_does_not_know_halts_for_good() {
    let dir = tempfile::tempdir().unwrap();
    let (here, away) = (dir.path().join("here"), dir.path().join("away"));
    std::fs::create_dir(&here).unwrap();
    let mut member = signing(&here);
    hear(&mut member, "vote", 30);
    ends_above(&mut member, Some(30), "first");
    std::fs::rename(&here, &away).unwrap();
    hear(&mut member, "vote", 50);
    let Some(OwnKeyHalt::SecondSigner { written, .. }) = member.orch.engine.own_key_halt() else {
        panic!("no halt");
    };
    assert!(!written);
    let reason = |written| HaltReason::SecondSigner {
        view: 50,
        count: 2,
        written,
    };
    assert!(reason(false).is_final() && !reason(true).is_final());
}
