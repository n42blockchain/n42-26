//! A member that can find a fork, with the free-space guard on its vote log.

use super::found_fork::signed;
use super::restored_lock::start;
use super::*;
use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, FORK_EVIDENCE_FILE};
use crate::disk_guard::{REASON_FILE, tests::guard_on};
use n42_primitives::consensus::{PrepareQC, TimeoutMessage};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

const EVENTS: [&str; 6] = [
    "timer",
    "announce",
    "proposal",
    "PrepareQC",
    "TC, next leader",
    "leader",
];

/// Gives `event` in a view this member has just entered; `then` runs before it. An error is
/// what a closed vote log answers.
fn give(event: &str, orch: &mut ConsensusService, main: &[B256], then: impl FnOnce()) {
    let engine = &mut orch.engine;
    let at = match event {
        "TC, next leader" => 72,
        "leader" => 73,
        _ => 71,
    };
    let high = qc(engine, at - 1, main[46], false);
    engine.adopt_verified_qc(&high).unwrap();
    then();
    let imported = ConsensusEvent::BlockImportedWithParent {
        block_hash: main[47],
        parent_hash: main[46],
    };
    let mut messages = Vec::new();
    match event {
        "timer" => drop(engine.on_timeout()),
        "announce" => drop(engine.announce_timeout()),
        "proposal" => {
            messages.push(ConsensusMessage::Proposal(proposal(
                engine, at, main[47], high,
            )));
        }
        "PrepareQC" => messages.push(ConsensusMessage::PrepareQC(PrepareQC {
            view: at,
            block_hash: main[47],
            qc: qc(engine, at, main[47], false),
        })),
        "TC, next leader" => {
            let profile = engine.signing_profile();
            messages.extend([0u8, 1, 2, 4, 5].map(|sender| {
                ConsensusMessage::Timeout(TimeoutMessage {
                    view: at,
                    sender: u32::from(sender),
                    signature: profile.sign(&test_key(sender), &profile.timeout_message(at)),
                    high_qc: high.clone(),
                })
            }));
        }
        "leader" => drop(engine.process_event(ConsensusEvent::BlockReady(main[47], None))),
        other => panic!("{other}"),
    }
    for message in messages {
        let _ = engine.process_event(ConsensusEvent::Message(message));
    }
    let _ = engine.process_event(imported);
}

fn guarded(
    dir: &std::path::Path,
    store: &Store,
    main: &[B256],
) -> (ConsensusService, Arc<std::sync::atomic::AtomicBool>) {
    let (mut orch, _lanes) = start(dir, 59, store);
    commit(&mut orch.engine, 60, main[45]);
    let no_records = Arc::<std::sync::atomic::AtomicBool>::default();
    let log = FileVoteLog::open(dir.join("vote_log.bin")).unwrap();
    orch.engine
        .set_vote_log(Arc::new(log.with_no_records(no_records.clone())));
    (orch, no_records)
}

/// Vote, CommitVote, Timeout, NewView and Proposal: each rests on a record, and none is
/// signed once the guard has closed the log.
#[test]
fn a_closed_vote_log_ends_every_signature() {
    let (store, main, _) = chain_with_a_fork();
    for event in EVENTS {
        for closed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut orch, no_records) = guarded(dir.path(), &store, &main);
            signed(&mut orch);
            give(event, &mut orch, &main, || no_records.store(closed, SeqCst));
            let signed = signed(&mut orch);
            assert_eq!(signed.is_empty(), closed, "{event} {closed}: {signed:?}");
        }
    }
}

/// The view was reserved, so the record of the Proposal and of the leader's own vote is on
/// disk, before the guard closed the log: neither is signed any more, nor is the block sealed.
#[test]
fn a_closed_vote_log_ends_a_reserved_proposal() {
    let (store, main, _) = chain_with_a_fork();
    for closed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, no_records) = guarded(dir.path(), &store, &main);
        let high = qc(&orch.engine, 72, main[46], false);
        orch.engine.adopt_verified_qc(&high).unwrap();
        assert_eq!(orch.engine.reserve_proposal(73).unwrap(), Ok(()));
        signed(&mut orch);
        no_records.store(closed, SeqCst);
        assert_eq!(orch.engine.grant_seal(73, main[47]).is_err(), closed);
        let _ = (orch.engine).process_event(ConsensusEvent::BlockReady(main[47], None));
        let signed = signed(&mut orch);
        assert_eq!(signed.is_empty(), closed, "{signed:?}");
    }
}

/// A found fork whose evidence cannot be written, on a disk without a free byte: the member
/// signs nothing, says each minute why it is still there, and leaves the end to a SIGTERM.
/// Once the evidence is written it stops by itself.
#[test]
fn a_fork_on_a_full_disk_keeps_the_member_up_and_silent() {
    let (store, main, fork44) = chain_with_a_fork();
    for event in EVENTS {
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, _) = guarded(dir.path(), &store, &main);
        let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
        let marker = Marker::Committed {
            hash: main[45],
            view: 60,
        };
        let resolver = Arc::new(
            MarkerResolver::new(marker, links_of(&store))
                .with_reseed(identity(), vset())
                .with_divergence_flag(flag),
        );
        orch.engine.set_committed_head_resolver(resolver.clone());
        let (guard, mut look) = guard_on(dir.path(), &Arc::new(AtomicU64::new(0)));
        guard.wait_for_evidence(&resolver, |resolver| resolver.evidence_unwritten());
        let log = FileVoteLog::open(dir.path().join("vote_log.bin")).unwrap();
        orch.engine
            .set_vote_log(Arc::new(log.with_no_records(guard.no_records())));

        // No file can be made any more.
        let blocked = [DIVERGENCE_FLAG_FILE, FORK_EVIDENCE_FILE]
            .map(|name| dir.path().join(format!("{name}.tmp")));
        blocked
            .iter()
            .for_each(|path| std::fs::create_dir(path).unwrap());
        commit(&mut orch.engine, 61, fork44);
        assert!(orch.engine.committed_head_diverged() && resolver.evidence_unwritten());
        signed(&mut orch);

        let (begin, mut out) = (Instant::now(), Vec::new());
        let mut minute =
            |from: u64| (0..12).any(|i| look(begin + Duration::from_secs(from + i * 5), &mut out));
        give(event, &mut orch, &main, || {
            assert!(!minute(0) && !minute(60))
        });
        assert!(!minute(120) && !minute(180));
        assert_eq!(signed(&mut orch), Vec::<String>::new(), "{event}");
        assert!(guard.no_records().load(SeqCst));
        // What `main` asks after the end by a SIGTERM: this was no stop.
        guard.end_if_stopped();
        let reason = std::fs::read_to_string(dir.path().join(REASON_FILE)).unwrap();
        assert!(reason.starts_with("running since"));
        let said = String::from_utf8(out).unwrap();
        assert_eq!(
            said.matches("NOT STOPPED: disk space: ").count(),
            4,
            "{said}"
        );

        blocked
            .iter()
            .for_each(|path| std::fs::remove_dir(path).unwrap());
        assert!(resolver.divergence_durable() && !resolver.evidence_unwritten());
        assert!(look(begin, &mut Vec::new()));
    }
}

/// A verified commit without a place yet, whose file cannot be written, counts as evidence
/// that a restart would lose, and no longer once the file is written.
#[test]
fn a_waiting_commit_that_is_not_on_disk_counts_as_evidence() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (mut orch, _) = guarded(dir.path(), &store, &main);
    let marker = Marker::Committed {
        hash: main[45],
        view: 60,
    };
    let resolver = Arc::new(
        MarkerResolver::new(marker, links_of(&store))
            .with_reseed(identity(), vset())
            .with_divergence_flag(dir.path().join(DIVERGENCE_FLAG_FILE)),
    );
    orch.engine.set_committed_head_resolver(resolver.clone());
    let blocker = dir.path().join("waiting_commits.bin.tmp");
    std::fs::create_dir(&blocker).unwrap();
    assert!(!resolver.evidence_unwritten());
    commit(&mut orch.engine, 61, B256::repeat_byte(0x71));
    assert!(!orch.engine.committed_head_diverged() && resolver.evidence_unwritten());
    std::fs::remove_dir(&blocker).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    resolver.keep_waiting();
    assert!(!resolver.evidence_unwritten());
}
