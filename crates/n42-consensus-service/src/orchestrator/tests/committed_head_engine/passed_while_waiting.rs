//! Commits are finalized in the order of their views. A catch-up may make later blocks
//! canonical while an earlier commit still waits: the execution layer refuses the
//! forkchoice update to its block then, and the later commits must not wait behind it.

use super::evidence::Member;
use super::restored_lock::start_on;
use super::*;

/// Block 45 is the committed head and executed; its update has come back.
async fn member(dir: &std::path::Path) -> (Member, Vec<B256>, Store, mpsc::Receiver<(B256, u64)>) {
    let (store, main, _) = chain_with_a_fork();
    let mut member = Member::new(start_on(dir, 59, || links_of(&store)), main[44]);
    let (packets_tx, packets) = mpsc::channel(64);
    let links = store.clone();
    let orch = &mut member.orch;
    orch.async_finalize_fcu = true;
    orch.mobile_packet_tx = Some(packets_tx);
    orch.fcu_tags = Some(crate::fcu_tags::ForkchoiceTags::new(
        move |hash: &B256| {
            let raw = links.lock().unwrap().get(hash).cloned()?;
            let header = n42_consensus::Gov5NativeHeader::decode(&raw).ok()?;
            Some((header.header.number, header.header.parent_hash))
        },
        || None,
    ));
    commit(&mut orch.engine, 60, main[45]);
    member.deliver().await;
    settle(&mut member.orch).await;
    assert_eq!(member.orch.head_block_hash, main[45]);
    (member, main, store, packets)
}

/// Handles what the execution layer answers until nothing more comes.
async fn settle(orch: &mut ConsensusService) {
    let wait = std::time::Duration::from_millis(100);
    loop {
        tokio::select! {
            Some((view, hash, qc, done)) = orch.finalize_done_rx.recv() => {
                orch.handle_finalize_done(view, hash, qc, done).await;
            }
            Some((hash, view, outcome, timestamp)) = orch.import_done_rx.recv() => {
                orch.handle_import_done(hash, view, outcome, timestamp).await;
            }
            () = tokio::time::sleep(wait) => return,
        }
        orch.drive_async_commits().await;
    }
}

fn stage(orch: &ConsensusService, view: u64) -> AsyncCommitStage {
    orch.async_commit_states[&view].stage
}

/// Commits 46, 47 and 48 are told; the update to 46 is on its way and 47 waits for it.
/// The catch-up makes 48 canonical. With `late` the update to 46 is refused as well.
/// All of them are final, each has its one packet, and commit 49 goes on: head and tags
/// follow, for a build on it too.
#[tokio::test]
async fn a_commit_that_the_head_passed_holds_up_nothing() {
    for late in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut member, main, _, mut packets) = member(dir.path()).await;
        for (view, height) in [(61, 46), (62, 47), (63, 48)] {
            commit(&mut member.orch.engine, view, main[height]);
        }
        member.deliver().await;
        let mut below = HashSet::from([main[47]]);
        below.extend(late.then_some(main[46]));
        *member.el.below_finalized.lock().unwrap() = below;
        assert_eq!(stage(&member.orch, 62), AsyncCommitStage::ExecutionReady);
        member.orch.advance_catchup_head(main[48], 48, 0, 63).await;
        settle(&mut member.orch).await;
        for view in 60..=63 {
            assert_eq!(
                stage(&member.orch, view),
                AsyncCommitStage::Finalized,
                "{late} {view}"
            );
        }
        assert_eq!(member.orch.head_block_hash, main[48], "{late}");
        let told = member.el.fcu_heads();
        assert!(!told.contains(&main[47]), "{late}");
        // Nothing is imported again or put off for it.
        assert!(member.el.new_payload_hashes().is_empty(), "{late}");
        assert!(member.orch.pending_finalization.is_none(), "{late}");

        commit(&mut member.orch.engine, 64, main[49]);
        member.deliver().await;
        settle(&mut member.orch).await;
        assert_eq!(
            stage(&member.orch, 64),
            AsyncCommitStage::Finalized,
            "{late}"
        );
        assert_eq!(member.orch.head_block_hash, main[49], "{late}");
        let (head, safe, _) = *member.el.fcu_states().last().unwrap();
        assert_eq!((head, safe), (main[49], main[48]), "{late}");
        // What a build on the head names.
        let tags = member.orch.fcu_state(main[49], main[49]);
        assert_eq!(tags.safe_block_hash, main[48], "{late}");
        let mut sent = Vec::new();
        while let Ok((block, _)) = packets.try_recv() {
            sent.push(block);
        }
        for height in [46, 47, 49] {
            let times = sent.iter().filter(|block| **block == main[height]).count();
            assert_eq!(times, 1, "{late} {height}");
        }
    }
}

/// Only an ancestor of a committed head counts, by its hash: not another block of that
/// height, not a block below a head that is not committed, and not the head itself.
#[tokio::test]
async fn another_block_at_that_height_is_never_final() {
    let dir = tempfile::tempdir().unwrap();
    let (mut member, main, store, _packets) = member(dir.path()).await;
    let beside = put(&store, main[45], 46, 9);
    for (view, height) in [(61, 46), (62, 47), (63, 48)] {
        commit(&mut member.orch.engine, view, main[height]);
    }
    let rule = member.orch.engine.committed_head_resolver();
    assert!(rule.committed_below(main[46], main[48]));
    assert!(rule.committed_below(main[46], main[47]));
    assert!(!rule.committed_below(beside, main[48]));
    assert!(!rule.committed_below(main[46], beside));
    assert!(
        !rule.committed_below(main[46], main[49]),
        "a head above the committed one"
    );
    assert!(!rule.committed_below(main[48], main[48]));
    assert!(!rule.committed_below(main[48], main[47]));
    member.deliver().await;
    settle(&mut member.orch).await;
    assert_eq!(member.orch.head_block_hash, main[48]);

    let orch = &mut member.orch;
    let qc = qc(&orch.engine, 59, beside, true);
    let entry = AsyncCommitState {
        view: 59,
        block_hash: beside,
        commit_qc: qc.clone(),
        stage: AsyncCommitStage::ExecutionReady,
        finalize_in_flight: true,
        committed_at: Instant::now(),
    };
    orch.async_commit_states.insert(59, entry);
    member.el.below_finalized.lock().unwrap().insert(beside);
    let orch = &mut member.orch;
    orch.handle_finalize_done(59, beside, qc, false).await;
    orch.drive_async_commits().await;
    settle(orch).await;
    assert_ne!(stage(orch, 59), AsyncCommitStage::Finalized);
    assert_eq!(orch.head_block_hash, main[48]);
}

/// The first commit of the queue waits for its block: told after a minute, and once a
/// minute only.
#[tokio::test]
async fn a_long_wait_of_the_first_commit_is_told_once_a_minute() {
    let dir = tempfile::tempdir().unwrap();
    let (mut member, main, _, _packets) = member(dir.path()).await;
    let orch = &mut member.orch;
    let qc = qc(&orch.engine, 61, main[46], true);
    let entry = |ago| AsyncCommitState {
        view: 61,
        block_hash: main[46],
        commit_qc: qc.clone(),
        stage: AsyncCommitStage::Committed,
        finalize_in_flight: false,
        committed_at: Instant::now() - std::time::Duration::from_secs(ago),
    };
    orch.async_commit_states.insert(61, entry(50));
    orch.drive_async_commits().await;
    assert!(orch.long_wait_told.is_none());
    orch.async_commit_states.insert(61, entry(70));
    orch.drive_async_commits().await;
    let told = orch.long_wait_told.expect("told");
    orch.drive_async_commits().await;
    assert_eq!(orch.long_wait_told, Some(told));
}
