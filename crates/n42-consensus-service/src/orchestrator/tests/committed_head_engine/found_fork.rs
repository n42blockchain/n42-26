//! Two verified commits on two chains are found: the member signs nothing from then
//! on, before and after a restart on its own files, and follows the others.

use super::restored_lock::{ErrorLines, start};
use super::*;
use crate::committed_head_resolver::{
    DIVERGENCE_FLAG_FILE, FORK_EVIDENCE_FILE, load_divergence_flag,
};
use n42_primitives::consensus::{PrepareQC, TimeoutMessage};

use crate::stop_lines::FOUND_FORK as HALTED;

fn flag_tmp(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(format!("{DIVERGENCE_FLAG_FILE}.tmp"))
}

/// What the member finds before the probes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    /// One chain only.
    Nothing,
    /// The commit of view 61 is on another chain than that of view 60.
    Fork,
    /// The same, then a commit of the first chain.
    ForkThenCommit,
    /// The same as `Fork`, and the first write of the flag fails.
    ForkNotWritten,
    /// The same as `Fork`, and the stop comes during the write of the flag.
    ForkHalfWritten,
}

const EVENTS: [&str; 10] = [
    "timer at once",
    "rejoin announce",
    "proposal",
    "PrepareQC",
    "timer twice",
    "others' Timeouts",
    "TC, next leader",
    "leader",
    "view report",
    "view cert",
];

/// A member that found `found`; with `restart` it was stopped and started again
/// with no header left when a fork was found. Finding and start give one line each.
fn member(
    found: Found,
    restart: bool,
    dir: &std::path::Path,
    (store, main, fork44): &(Store, Vec<B256>, B256),
) -> (ConsensusService, Lanes) {
    let flag = dir.join(DIVERGENCE_FLAG_FILE);
    let fork = found != Found::Nothing;
    use crate::first_start::{self, FirstStart};
    first_start::begin(dir, B256::ZERO, &[7; 48], FirstStart::New {}, "test").unwrap();
    let (mut orch, lanes) = start(dir, 59, store);
    orch.engine.on_timeout().unwrap();
    commit(&mut orch.engine, 60, main[45]);
    if found == Found::ForkNotWritten {
        std::fs::create_dir(flag_tmp(dir)).unwrap();
    }
    let ((), lines) = ErrorLines::count(HALTED, || {
        let second = if fork { *fork44 } else { main[46] };
        commit(&mut orch.engine, 61, second);
        if found == Found::ForkThenCommit {
            commit(&mut orch.engine, 62, main[46]);
        }
    });
    assert_eq!(lines, usize::from(fork));
    assert_eq!(orch.engine.committed_head_diverged(), fork);
    let halts = first_start::load(dir).unwrap().unwrap().halts;
    assert_eq!(halts.len(), usize::from(fork), "{halts:?}");
    assert!(halts.iter().all(|halt| halt.what.starts_with("found fork: ")));
    assert_eq!(flag.exists(), fork && found != Found::ForkNotWritten);
    if !restart {
        return (orch, lanes);
    }
    match found {
        Found::ForkNotWritten => {
            std::fs::remove_dir(flag_tmp(dir)).unwrap();
            // The evidence file is on disk since the fork; the flag is tried once a second.
            assert!(dir.join(FORK_EVIDENCE_FILE).exists());
            for _ in 0..30 {
                orch.engine.recheck_committed_head().unwrap();
                if flag.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            assert!(flag.exists(), "written on a tick");
        }
        Found::ForkHalfWritten => {
            std::fs::remove_file(&flag).unwrap();
            std::fs::write(flag_tmp(dir), b"{").unwrap();
        }
        _ => {}
    }
    let view = orch.engine.current_view();
    drop(orch);
    let left = if fork {
        Store::default()
    } else {
        store.clone()
    };
    let ((orch, lanes), lines) = ErrorLines::count(HALTED, || start(dir, view, &left));
    assert_eq!(lines, usize::from(fork));
    assert_eq!(orch.engine.committed_head_diverged(), fork);
    (orch, lanes)
}

fn timeout(
    engine: &ConsensusEngine,
    sender: u8,
    view: u64,
    high_qc: &QuorumCertificate,
) -> TimeoutMessage {
    let profile = engine.signing_profile();
    TimeoutMessage {
        view,
        sender: u32::from(sender),
        signature: profile.sign(&test_key(sender), &profile.timeout_message(view)),
        high_qc: high_qc.clone(),
    }
}

/// Everything this member's key signed since the last call.
pub(super) fn signed(orch: &mut ConsensusService) -> Vec<String> {
    let me = u32::from(ME);
    std::iter::from_fn(|| orch.output_rx.try_recv().ok())
        .filter_map(|output| match output {
            EngineOutput::SendToValidator(_, message) | EngineOutput::BroadcastMessage(message) => {
                match message {
                    ConsensusMessage::Vote(m) if m.voter == me => Some(format!("Vote({})", m.view)),
                    ConsensusMessage::CommitVote(m) if m.voter == me => {
                        Some(format!("CommitVote({})", m.view))
                    }
                    ConsensusMessage::Proposal(m) if m.proposer == me => {
                        Some(format!("Proposal({})", m.view))
                    }
                    ConsensusMessage::Timeout(m) if m.sender == me => {
                        Some(format!("Timeout({})", m.view))
                    }
                    ConsensusMessage::NewView(m) if m.leader == me => {
                        Some(format!("NewView({})", m.view))
                    }
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

/// Gives `event`, which the member takes without an error, and returns what it signed
/// for it. The other members have gone on, on the marker's chain.
fn probe(event: &str, member: &mut (ConsensusService, Lanes), main: &[B256]) -> Vec<String> {
    let (orch, lanes) = member;
    let at = match event {
        "TC, next leader" => 72,
        "leader" => 73,
        _ => 71,
    };
    signed(orch);
    if event == "timer at once" {
        orch.engine.on_timeout().unwrap();
        return signed(orch);
    }
    let high = qc(&orch.engine, at - 1, main[46], false);
    orch.engine.adopt_verified_qc(&high).unwrap();
    assert_eq!(orch.engine.current_view(), at, "{event}");
    signed(orch);
    let engine = &mut orch.engine;
    let imported = ConsensusEvent::BlockImportedWithParent {
        block_hash: main[47],
        parent_hash: main[46],
    };
    match event {
        "proposal" => {
            let message = proposal(engine, at, main[47], high);
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
                .unwrap();
            engine.process_event(imported).unwrap();
        }
        "PrepareQC" => {
            engine.process_event(imported).unwrap();
            let message = PrepareQC {
                view: at,
                block_hash: main[47],
                qc: qc(engine, at, main[47], false),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                    message,
                )))
                .unwrap();
        }
        "rejoin announce" => {
            engine.announce_timeout().unwrap();
        }
        "timer twice" => {
            engine.on_timeout().unwrap();
            engine.on_timeout().unwrap();
        }
        "others' Timeouts" => {
            for sender in [0, 1, 2] {
                let message = timeout(engine, sender, at, &high);
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(message)))
                    .unwrap();
            }
        }
        "TC, next leader" => {
            for sender in [0, 1, 2, 4, 5] {
                let message = timeout(engine, sender, at, &high);
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(message)))
                    .unwrap();
            }
            assert_eq!(engine.current_view(), 73);
        }
        "leader" => {
            engine
                .process_event(ConsensusEvent::BlockReady(main[47], None))
                .unwrap();
        }
        "view report" => {
            if answers(orch, &mut lanes.0).0 {
                return vec!["report".into()];
            }
        }
        "view cert" => {
            if answers(orch, &mut lanes.0).1 {
                return vec!["view cert".into()];
            }
        }
        other => panic!("{other}"),
    }
    signed(orch)
}

fn probed(found: Found, restart: bool, event: &str) -> Vec<String> {
    let chain = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let mut member = member(found, restart, dir.path(), &chain);
    let (signed, lines) = ErrorLines::count(HALTED, || probe(event, &mut member, &chain.1));
    assert_eq!(lines, 0, "told once: {found:?} {restart} {event}");
    signed
}

/// Without a fork each event gets this member's signature; after a found fork none
/// does, in the run that found it and in the next one. The member takes every event
/// and follows the others' certificates.
#[test]
fn a_found_fork_stops_every_signature_before_and_after_a_restart() {
    for restart in [false, true] {
        for event in EVENTS {
            let control = probed(Found::Nothing, restart, event);
            assert!(!control.is_empty(), "{restart} {event}");
            for found in [
                Found::Fork,
                Found::ForkThenCommit,
                Found::ForkNotWritten,
                Found::ForkHalfWritten,
            ] {
                let signed = probed(found, restart, event);
                assert!(signed.is_empty(), "{found:?} {restart} {event}: {signed:?}");
            }
        }
    }
}

/// A flag that names no fork halts as long as it is there. Without the flag of a found one
/// the next start halts by the evidence, which names the same two certificates.
#[test]
fn moving_the_flag_file_does_not_end_a_found_fork() {
    let chain = chain_with_a_fork();
    for half in [false, true] {
        for event in ["timer twice", "proposal"] {
            let dir = tempfile::tempdir().unwrap();
            let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
            drop(member(Found::Nothing, false, dir.path(), &chain));
            let file = if half { flag_tmp(dir.path()) } else { flag };
            std::fs::write(&file, b"{").unwrap();
            let halted = start(dir.path(), 62, &chain.0);
            assert!(halted.0.engine.committed_head_diverged());
            drop(halted);
            std::fs::remove_file(&file).unwrap();
            let mut member = start(dir.path(), 62, &chain.0);
            assert!(!member.0.engine.committed_head_diverged());
            assert!(!probe(event, &mut member, &chain.1).is_empty(), "{event}");
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
    drop(member(Found::Fork, true, dir.path(), &chain));
    let named = |file| {
        let flag = load_divergence_flag(file).unwrap().unwrap().1.unwrap();
        [flag.head_qc_bincode_hex, flag.commit_qc_bincode_hex]
    };
    let before = named(&flag);
    assert!(before.iter().all(|qc| !qc.is_empty()));
    std::fs::remove_file(&flag).unwrap();
    let mut member = start(dir.path(), 62, &chain.0);
    assert!(member.0.engine.committed_head_diverged());
    assert!(probe("proposal", &mut member, &chain.1).is_empty());
    assert_eq!(named(&flag), before);
    assert_eq!(lock_on_disk(dir.path()), Some((60, chain.1[45])));
}

/// The HighQC of a Timeout or a TC, a commit above the view: the rule is asked before
/// the view moves. The Timeouts that wait for the new view and one more are joined
/// there, and on another chain nothing is signed.
#[test]
fn a_commit_in_a_high_qc_is_judged_before_the_view_moves() {
    use n42_primitives::consensus::NewView;
    for road in ["timeout", "new view", "tc"] {
        for fork in [false, true] {
            let (store, main, fork44) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            let (mut orch, _lanes) = start(dir.path(), 60, &store);
            commit(&mut orch.engine, 60, main[45]);
            let engine = &mut orch.engine;
            assert_eq!(engine.current_view(), 61);
            let low = qc(engine, 60, main[45], false);
            for sender in [0, 1] {
                let message = ConsensusMessage::Timeout(timeout(engine, sender, 66, &low));
                engine
                    .process_event(ConsensusEvent::Message(message))
                    .unwrap();
            }
            assert_eq!(engine.current_view(), 61);
            let block = if fork { fork44 } else { main[46] };
            let high = qc(engine, 65, block, true);
            let message = match road {
                "timeout" => ConsensusMessage::Timeout(timeout(engine, 4, 66, &high)),
                _ => {
                    let tc = sources::tc(engine, 61, high);
                    let leader = 62 % N;
                    let profile = engine.signing_profile();
                    let message = profile.new_view_message(62);
                    ConsensusMessage::NewView(NewView {
                        view: 62,
                        timeout_cert: tc,
                        leader: u32::from(leader),
                        signature: profile.sign(&test_key(leader), &message),
                    })
                }
            };
            match message {
                ConsensusMessage::NewView(new_view) if road == "tc" => {
                    engine.process_view_cert_tc(new_view.timeout_cert).unwrap();
                }
                message => {
                    let event = ConsensusEvent::Message(message);
                    engine.process_event(event).unwrap();
                }
            }
            assert_eq!(engine.current_view(), 66, "{road} {fork}");
            if road != "timeout" {
                let third = ConsensusMessage::Timeout(timeout(engine, 4, 66, &low));
                engine
                    .process_event(ConsensusEvent::Message(third))
                    .unwrap();
            }
            assert_eq!(engine.committed_head_diverged(), fork, "{road}");
            let expected = if fork { vec![] } else { vec!["Timeout(66)"] };
            assert_eq!(signed(&mut orch), expected, "{road}");
        }
    }
}

/// The fork is seen from fetched headers alone: a commit in the header of a block that is
/// staged and never checked, whose chain does not go through C. The walk ends at the first
/// header above C, whose parent is another block of C's height.
#[tokio::test(flavor = "current_thread")]
async fn a_fork_in_the_headers_of_staged_blocks_halts() {
    const C: u64 = 100;
    for (other_chain, view) in [(true, 66), (true, 166), (false, 166)] {
        let dir = tempfile::tempdir().unwrap();
        let engine = |resolver| engine_at(150, dir.path().join("vote_log.bin"), resolver);
        let head = B256::repeat_byte(0xAA);
        let base = if other_chain {
            B256::repeat_byte(0xAB)
        } else {
            head
        };
        // Blocks C + 1 to C + 6; the last carries the commit of the one before.
        let (mut blocks, mut parent) = (Vec::new(), base);
        for number in C + 1..=C + 6 {
            let (hash, rlp) = test_gov5_block_rlp(parent, number, view + number - C - 5);
            blocks.push((number, hash, rlp, parent));
            parent = hash;
        }
        let known: Arc<Mutex<HashMap<B256, Link>>> = Default::default();
        known.lock().unwrap().insert(
            head,
            Link {
                parent: B256::ZERO,
                height: C,
            },
        );
        let signer = engine(Arc::new(n42_consensus::committed_head::AllowAll)).0;
        let commit = qc(&signer, view, blocks[4].1, true);
        drop(signer);
        let links = {
            let known = known.clone();
            move |hash: B256| known.lock().unwrap().get(&hash).copied()
        };
        let resolver = resolver_at(
            Marker::Committed {
                hash: head,
                view: 140,
            },
            Carrying {
                links: Headers(links),
                qcs: HashMap::from([(blocks[5].1, wire(commit))]),
            },
            head,
            C,
        );
        let (engine, output_rx) = engine(Arc::new(resolver));
        let (mut orch, _lanes, _events) = participant(engine, output_rx);
        (orch.head_block_hash, orch.head_block_number) = (head, C);
        let peer = n42_network::PeerId::random();
        for (number, hash, rlp, parent) in blocks.iter().rev() {
            assert!(!orch.engine.committed_head_diverged(), "before {number}");
            known.lock().unwrap().insert(
                *hash,
                Link {
                    parent: *parent,
                    height: *number,
                },
            );
            assert!(orch.stage_h2_v4_catchup_block(peer, rlp.clone(), *number, view, true));
        }
        orch.engine.recheck_committed_head().unwrap();
        assert_eq!(
            orch.engine.committed_head_diverged(),
            other_chain,
            "view {view}"
        );
    }
}

struct Headers<F>(F);

impl<F: Fn(B256) -> Option<Link>> n42_consensus::committed_head::ChainView for Headers<F> {
    fn link(&self, block: B256) -> Option<Link> {
        (self.0)(block)
    }
}
