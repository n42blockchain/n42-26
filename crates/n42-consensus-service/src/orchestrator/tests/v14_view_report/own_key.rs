//! A member that hears its own key: what counts, and what follows. The two files of shared
//! vectors are byte-exact copies.

use super::*;
use crate::wait_record::{WaitReason, load_signer_state};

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
        // header is looked at only while the member waits. Two blocks for one view: below.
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
