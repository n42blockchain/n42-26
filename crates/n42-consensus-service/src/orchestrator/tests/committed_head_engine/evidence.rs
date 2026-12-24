//! A verified commit on another chain than the committed head is evidence: the halt is
//! recorded and nothing but the view moves for it. One whose header is missing is
//! compared again when its block is here, before the execution head follows it.

use super::restored_lock::{ErrorLines, start, start_with};
use super::*;
use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, FORK_EVIDENCE_FILE};
use crate::orchestrator::tests::am35_block_journal::{journal_blocks, persisted_chain};
use n42_primitives::consensus::{CommitVote, Vote};

const ROADS: [&str; 2] = ["Decide", "own CommitQC"];
/// The view of the commit under test: this member leads it.
pub(super) const VIEW: u64 = 66;

pub(super) struct Member {
    pub(super) orch: ConsensusService,
    pub(super) lanes: Lanes,
    pub(super) el: Arc<MockExecutionLayer>,
}

impl Member {
    pub(super) fn new((mut orch, lanes): (ConsensusService, Lanes), head: B256) -> Self {
        let el = Arc::new(MockExecutionLayer::new(
            PayloadStatusEnum::Valid,
            PayloadStatusEnum::Valid,
        ));
        orch.el = Some(el.clone());
        orch.head_block_hash = head;
        Self { orch, lanes, el }
    }

    /// Hands the engine's commits to the node, each block executed. Returns them.
    pub(super) async fn deliver(&mut self) -> Vec<B256> {
        let mut commits = Vec::new();
        while let Ok(output) = self.orch.output_rx.try_recv() {
            if let EngineOutput::BlockCommitted {
                view,
                block_hash,
                commit_qc,
                validator_changes,
                ..
            } = output
            {
                self.orch.record_eager_execution_validated(block_hash);
                self.orch
                    .handle_block_committed(view, block_hash, commit_qc, validator_changes)
                    .await;
                commits.push(block_hash);
            }
        }
        commits
    }

    /// What may not follow another chain: lock, lock on disk, marker, last commit,
    /// execution head and the head told to the execution layer.
    pub(super) fn stands(&self, dir: &std::path::Path) -> [B256; 6] {
        let engine = &self.orch.engine;
        [
            engine.locked_qc().block_hash,
            lock_on_disk(dir).unwrap().1,
            marker_on_disk(dir),
            engine.last_committed_qc().block_hash,
            self.orch.head_block_hash,
            *self.el.fcu_heads().last().unwrap(),
        ]
    }
}

pub(super) fn marker_on_disk(dir: &std::path::Path) -> B256 {
    crate::persistence::load_committed_head(&dir.join("vote_log.bin"))
        .unwrap()
        .unwrap()
        .block_hash
}

/// The votes for a `block` proposed on `parent` in the next view that another leads.
pub(super) fn vote_for(orch: &mut ConsensusService, block: B256, parent: B256) -> Vec<(u64, B256)> {
    let engine = &mut orch.engine;
    let mut view = engine.current_view() + 1;
    view += u64::from(view % u64::from(N) == u64::from(ME));
    let justify = qc(engine, view - 1, parent, false);
    engine.adopt_verified_qc(&justify).unwrap();
    propose(engine, view, block, parent, justify);
    round1_votes(&mut orch.output_rx)
}

fn message(engine: &mut ConsensusEngine, message: ConsensusMessage) {
    engine
        .process_event(ConsensusEvent::Message(message))
        .unwrap();
}

/// This member leads [`VIEW`] with `block` and holds its PrepareQC.
pub(super) fn lead(engine: &mut ConsensusEngine, block: B256, parent: B256, justify: B256) {
    let justify = qc(engine, VIEW - 1, justify, false);
    engine.adopt_verified_qc(&justify).unwrap();
    engine
        .process_event(ConsensusEvent::BlockReady(block, None))
        .unwrap();
    import(engine, block, parent);
    let profile = engine.signing_profile();
    for voter in [0u8, 1, 2, 4, 5] {
        let signature = profile.sign(&test_key(voter), &profile.vote_message(VIEW, block));
        let vote = Vote {
            view: VIEW,
            block_hash: block,
            voter: u32::from(voter),
            signature,
        };
        message(engine, ConsensusMessage::Vote(vote));
    }
}

pub(super) fn commit_votes(engine: &mut ConsensusEngine, block: B256) {
    let profile = engine.signing_profile();
    let signed = profile.commit_message(VIEW, block, B256::ZERO);
    for voter in [0u8, 1, 2, 4, 5] {
        let vote = CommitVote {
            view: VIEW,
            block_hash: block,
            voter: u32::from(voter),
            signature: profile.sign(&test_key(voter), &signed),
        };
        message(engine, ConsensusMessage::CommitVote(vote));
    }
}

struct Run {
    member: Member,
    /// The header of the commit's block.
    raw: Arc<[u8]>,
    /// The commits the node was told of.
    told: Vec<B256>,
    /// Where the member stood when the commit came.
    before: [B256; 6],
}

/// Blocks 43 and, for a fork, 45 are committed; then `road` brings a commit of a
/// sibling of block 44, or of block 47. With `late` its header is not here then.
async fn run(
    road: &str,
    fork: bool,
    late: bool,
    dir: &std::path::Path,
    (store, main, fork44): &(Store, Vec<B256>, B256),
) -> Run {
    let mut member = Member::new(start(dir, 59, store), main[42]);
    let (block, parent) = if fork {
        (*fork44, main[43])
    } else {
        (main[47], main[46])
    };
    member.orch.engine.on_timeout().unwrap();
    commit(&mut member.orch.engine, 60, main[43]);
    member.deliver().await;
    if road == "own CommitQC" {
        lead(&mut member.orch.engine, block, parent, main[43]);
    }
    // The own block's PrepareQC is the lock already: nothing compares it before the
    // CommitQC does.
    let raw = store.lock().unwrap().remove(&block).unwrap();
    if fork {
        // Seen in another message: C moves, the view does not.
        let second = qc(&member.orch.engine, 62, main[45], true);
        if road == "Decide" {
            commit(&mut member.orch.engine, 62, main[45]);
        } else {
            member.orch.engine.offer_commit(&second);
        }
        assert_eq!(marker_on_disk(dir), main[45], "{road}");
    }
    member.deliver().await;
    assert!(!member.orch.engine.committed_head_diverged());
    if !late {
        store.lock().unwrap().insert(block, raw.clone());
    }
    let before = member.stands(dir);
    match road {
        "Decide" => commit(&mut member.orch.engine, VIEW, block),
        _ => commit_votes(&mut member.orch.engine, block),
    }
    assert_eq!(member.orch.engine.current_view(), VIEW + 1, "{road} {fork}");
    let told = member.deliver().await;
    Run {
        member,
        raw,
        told,
        before,
    }
}

/// On both roads: only the view moves for a sibling of a committed block's parent. A
/// commit several heights up the own chain is carried out.
#[tokio::test]
async fn a_commit_on_another_chain_moves_nothing_but_the_view() {
    for road in ROADS {
        for fork in [true, false] {
            let chain = chain_with_a_fork();
            let (main, dir) = (&chain.1, tempfile::tempdir().unwrap());
            let Run {
                mut member,
                told,
                before,
                ..
            } = run(road, fork, false, dir.path(), &chain).await;
            let engine = &member.orch.engine;
            assert_eq!(engine.committed_head_diverged(), fork, "{road}");
            assert_eq!(dir.path().join(DIVERGENCE_FLAG_FILE).exists(), fork);
            if !fork {
                assert_eq!(told, vec![main[47]], "{road}");
                assert_eq!(member.stands(dir.path()), [main[47]; 6], "{road}");
                continue;
            }
            assert!(told.is_empty(), "{road}");
            assert!(!member.el.fcu_heads().contains(&chain.2));
            assert_eq!(member.stands(dir.path()), before, "{road}");
            let resolver = member.orch.engine.committed_head_resolver();
            assert_eq!(resolver.on_committed_chain(main[45]), Some(false));
            // Nor does a later certificate or commit of either chain.
            let later = qc(&member.orch.engine, 69, main[46], false);
            member.orch.engine.adopt_verified_qc(&later).unwrap();
            assert_eq!(member.stands(dir.path()), before, "{road}");
            for (view, block) in [(70, chain.2), (71, main[48])] {
                commit(&mut member.orch.engine, view, block);
                assert!(member.deliver().await.is_empty());
                assert_eq!(member.stands(dir.path()), before, "{road} {view}");
            }
        }
    }
}

/// The header comes later: the commit starts the fetch as before, and marker and
/// execution head wait. Then a fork is told with what had moved, and the own chain's
/// block becomes the head on the next look.
#[tokio::test]
async fn a_commit_without_its_header_moves_the_head_only_once_it_is_placed() {
    for road in ROADS {
        for fork in [true, false] {
            let chain = chain_with_a_fork();
            let (store, main, fork44) = &chain;
            let dir = tempfile::tempdir().unwrap();
            let run = run(road, fork, true, dir.path(), &chain).await;
            let (mut member, raw, told) = (run.member, run.raw, run.told);
            let block = if fork { *fork44 } else { main[47] };
            assert_eq!(told, vec![block], "{road}");
            assert!(!member.orch.engine.committed_head_diverged());
            assert!(!member.el.fcu_heads().contains(&block), "{road} {fork}");
            assert_ne!(marker_on_disk(dir.path()), block);
            let head = member.orch.head_block_hash;

            store.lock().unwrap().insert(block, raw);
            let named = format!("last_commit=Some(({VIEW}, {block}))");
            let engine = &mut member.orch.engine;
            let ((), lines) = ErrorLines::count(&named, || {
                engine.block_on_committed_chain(block);
            });
            member.orch.drive_async_commits().await;
            assert_eq!(member.orch.engine.committed_head_diverged(), fork, "{road}");
            assert_eq!(lines, usize::from(fork), "{road}");
            if fork {
                assert!(!member.el.fcu_heads().contains(&block), "{road}");
                assert_eq!(member.orch.head_block_hash, head);
                assert_eq!(marker_on_disk(dir.path()), main[45]);
            } else {
                assert_eq!(member.stands(dir.path()), [block; 6], "{road}");
            }
        }
    }
}

/// A block imported in the background stays a side block until it is placed.
#[tokio::test]
async fn a_background_import_moves_the_head_only_on_the_committed_chain() {
    for fork in [true, false] {
        let chain = chain_with_a_fork();
        let (store, main, fork44) = &chain;
        let dir = tempfile::tempdir().unwrap();
        let mut member = Member::new(start(dir.path(), 59, store), main[44]);
        commit(&mut member.orch.engine, 60, main[45]);
        member.deliver().await;
        let (block, parent) = if fork {
            (*fork44, main[43])
        } else {
            (main[46], main[45])
        };
        let raw = store.lock().unwrap().remove(&block).unwrap();
        commit(&mut member.orch.engine, 61, block);
        let mut told = Vec::new();
        while let Ok(output) = member.orch.output_rx.try_recv() {
            if let EngineOutput::BlockCommitted {
                view, commit_qc, ..
            } = output
            {
                let service = &mut member.orch;
                service
                    .handle_block_committed(view, block, commit_qc, None)
                    .await;
                told.push(view);
            }
        }
        assert_eq!(told, vec![61]);
        let data = Arc::new(test_block_data(parent, block, 61));
        member.orch.pending_block_data.insert(block, data);
        assert!(member.orch.reimport_build_parent(block));
        let done = member.orch.import_done_rx.recv().await.unwrap();
        assert_eq!(done.2, ImportOutcome::Unplaced);
        member
            .orch
            .handle_import_done(done.0, done.1, done.2, done.3)
            .await;
        assert_eq!(member.orch.head_block_hash, main[45]);
        assert!(!member.el.fcu_heads().contains(&block));

        store.lock().unwrap().insert(block, raw);
        member.orch.engine.block_on_committed_chain(block);
        member.orch.drive_async_commits().await;
        assert_eq!(member.orch.engine.committed_head_diverged(), fork);
        assert_eq!(member.el.fcu_heads().contains(&block), !fork);
        let head = if fork { main[45] } else { block };
        assert_eq!(member.orch.head_block_hash, head);
    }
}

/// Stopped after the other chain's commit, found at once or not yet, and started
/// again: the replay executes its block and the heads are those of before the stop.
#[tokio::test]
async fn a_restart_does_not_carry_out_the_other_commit() {
    for road in ROADS {
        for (fork, late) in [(true, false), (true, true), (false, false)] {
            let chain = chain_with_a_fork();
            let (store, main, fork44) = &chain;
            let dir = tempfile::tempdir().unwrap();
            let Run { member, raw, .. } = run(road, fork, late, dir.path(), &chain).await;
            let mut before = member.stands(dir.path());
            let last_commit = member.orch.engine.last_committed_qc().clone();
            let head = member.orch.head_block_hash;
            drop(member);
            let persisted: Vec<_> = main[..=46].to_vec();
            let (block, parent, number) = if fork {
                (*fork44, main[43], 44)
            } else {
                (main[47], main[46], 47)
            };
            journal_blocks(
                dir.path(),
                persisted.clone(),
                &[(parent, block, number, VIEW)],
            );
            let path = dir.path().join(crate::block_journal::BLOCK_JOURNAL_FILE);
            let (journal, _) = crate::block_journal::BlockJournal::open(path).unwrap();
            journal.set_persisted_chain(persisted_chain(persisted));
            let (orch, lanes) = start_with(dir.path(), VIEW + 1, last_commit, || links_of(store));
            let halted_at_start = orch.engine.committed_head_diverged();
            assert_eq!(halted_at_start, fork && !late, "{road}");
            let orch = orch.with_block_journal(Arc::new(journal));
            let mut member = Member::new((orch, lanes), head);
            assert_eq!(member.orch.replay_block_journal().await.unwrap(), 1);
            assert_eq!(member.el.fcu_heads().contains(&block), !fork, "{road}");
            if late {
                store.lock().unwrap().insert(block, raw);
                member.orch.engine.block_on_committed_chain(block);
            }
            assert_eq!(member.orch.engine.committed_head_diverged(), fork, "{road}");
            if fork {
                assert_eq!(member.orch.head_block_hash, head);
                assert_eq!(marker_on_disk(dir.path()), main[45]);
                member.orch.announce_startup_forkchoice_tags().await;
                assert!(member.el.fcu_heads().is_empty());
                before[5] = B256::ZERO;
                let after = [
                    member.orch.engine.locked_qc().block_hash,
                    lock_on_disk(dir.path()).unwrap().1,
                    marker_on_disk(dir.path()),
                    member.orch.engine.last_committed_qc().block_hash,
                    member.orch.head_block_hash,
                    B256::ZERO,
                ];
                assert_eq!(after, before, "{road} {late}");

                // Without the flag file the evidence halts it again.
                drop(member);
                std::fs::remove_file(dir.path().join(DIVERGENCE_FLAG_FILE)).unwrap();
                let (mut orch, _lanes) = start(dir.path(), VIEW + 1, store);
                orch.enter_start_view();
                assert!(orch.engine.committed_head_diverged(), "{road} {late}");
                assert!(vote_for(&mut orch, main[46], main[45]).is_empty());
                assert_eq!(orch.engine.locked_qc().block_hash, before[0]);

                // Without both, a commit that waited is on disk still: found again.
                if late {
                    drop(orch);
                    std::fs::remove_file(dir.path().join(DIVERGENCE_FLAG_FILE)).ok();
                    std::fs::remove_file(dir.path().join(FORK_EVIDENCE_FILE)).unwrap();
                    let (mut orch, _lanes) = start(dir.path(), VIEW + 1, store);
                    orch.enter_start_view();
                    assert!(orch.engine.committed_head_diverged(), "{road}");
                    assert!(vote_for(&mut orch, main[46], main[45]).is_empty());
                    assert!(dir.path().join(FORK_EVIDENCE_FILE).exists());
                }
            }
        }
    }
}

/// A verified commit on another chain, first found by the retry of the waiting ones:
/// neither the lock goes to it nor, on the tick, the view. On the own chain it is the
/// lock.
#[test]
fn a_found_fork_leaves_the_lock_where_it_is() {
    for view in [59, 95] {
        for fork in [true, false] {
            let (store, main, fork44) = chain_with_a_fork();
            let dir = tempfile::tempdir().unwrap();
            let (mut orch, _lanes) = start(dir.path(), view, &store);
            let engine = &mut orch.engine;
            engine.on_timeout().unwrap();
            commit(engine, 60, main[45]);
            let (lock, view) = (engine.locked_qc().clone(), engine.current_view());
            assert_eq!(lock.view, 60);
            let block = if fork { fork44 } else { main[46] };
            engine.offer_commit(&qc(engine, 90, block, true));
            engine.enter_known_commit().unwrap();
            engine.recheck_committed_head().unwrap();
            assert_eq!(engine.committed_head_diverged(), fork);
            let on_disk = lock_on_disk(dir.path()).unwrap().0;
            if fork {
                assert_eq!(engine.locked_qc(), &lock, "{view}");
                assert_eq!((engine.current_view(), on_disk), (view, 60));
                let later = qc(engine, 97, main[47], false);
                engine.adopt_verified_qc(&later).unwrap();
                assert_eq!(engine.locked_qc(), &lock, "{view}");
            } else {
                assert_eq!(engine.locked_qc().block_hash, block, "{view}");
                assert_eq!(engine.current_view(), view.max(91));
            }
        }
    }
}

/// Places the blocks it is told to, and has a found fork when told so.
#[derive(Debug, Default)]
struct Places {
    placed: Mutex<HashSet<B256>>,
    halted: std::sync::atomic::AtomicBool,
}

impl CommittedHeadResolver for Places {
    fn verdict(&self, _: B256, _: Option<B256>) -> n42_consensus::committed_head::Verdict {
        n42_consensus::committed_head::Verdict::Allow
    }
    fn child_verdict(&self, _: B256) -> n42_consensus::committed_head::Verdict {
        n42_consensus::committed_head::Verdict::Allow
    }
    fn enforced(&self) -> bool {
        true
    }
    fn diverged(&self) -> bool {
        self.halted.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn on_committed_chain(&self, block: B256) -> Option<bool> {
        self.placed.lock().unwrap().contains(&block).then_some(true)
    }
}

/// Every road to a forkchoice update asks first: a block that is executed and not
/// placed moves neither the execution layer's head nor this node's.
#[tokio::test]
async fn no_road_moves_the_head_to_a_block_that_is_not_placed() {
    for road in [
        "catch-up",
        "range",
        "persisted catch-up",
        "persisted range",
        "sync",
        "sync retry",
        "own payload",
        "own head",
        "commit after the halt",
        "start",
    ] {
        for ok in [false, true] {
            let (mut orch, mut el, blocks) = epoch_catchup_fixture(3);
            let places = Arc::new(Places::default());
            orch.engine.set_committed_head_resolver(places.clone());
            let (network, mut asked, _priority) = make_test_network();
            orch.network = Arc::new(network);
            let start = orch.head_block_hash;
            let place = |block: B256| {
                places.placed.lock().unwrap().insert(block);
            };
            let halt = || {
                places
                    .halted
                    .store(!ok, std::sync::atomic::Ordering::Relaxed)
            };
            let source = n42_network::PeerId::random();
            let mut last = blocks[2].0;
            let persisted = road.starts_with("persisted");
            if persisted {
                orch.persisted_canonical_suffix = blocks
                    .iter()
                    .map(|(hash, number, _)| (*hash, *number))
                    .collect();
                halt();
            }
            match road {
                "catch-up" | "persisted catch-up" => {
                    for (hash, view, rlp) in &blocks {
                        if ok {
                            place(*hash);
                        }
                        let block = n42_network::decode_gov5_block_rlp(rlp).unwrap();
                        assert!(
                            orch.import_h2_v4_catchup_block(source, block, *view, true)
                                .await
                        );
                    }
                }
                "range" | "persisted range" => {
                    if ok {
                        place(last);
                    }
                    let mut parent = start;
                    let ready = blocks
                        .iter()
                        .map(|(hash, number, rlp)| crate::range_catchup::ReadyBlock {
                            source,
                            number: *number,
                            hash: *hash,
                            parent: std::mem::replace(&mut parent, *hash),
                            view: *number,
                            rlp: rlp.clone(),
                            loose_only: false,
                        })
                        .collect();
                    let now = std::time::Instant::now();
                    orch.h2_v4_identity = Some(identity());
                    let (_, imported) = orch.import_range_batch_pipelined(ready, now).await;
                    assert_eq!(imported, 3, "{road}: executed");
                    let served = std::iter::from_fn(|| asked.try_recv().ok()).any(|command| {
                        matches!(command, NetworkCommand::NoteCommittedBlock { hash } if hash == last)
                    });
                    assert_eq!(served, ok, "{road}: named as committed");
                }
                "sync" | "sync retry" => {
                    let (first, second) = (B256::repeat_byte(0x61), B256::repeat_byte(0x62));
                    if road == "sync retry" {
                        el = Arc::new(MockExecutionLayer::with_new_payload_statuses(
                            [PayloadStatusEnum::Syncing, PayloadStatusEnum::Valid],
                            PayloadStatusEnum::Valid,
                        ));
                        orch.el = Some(el.clone());
                    }
                    let mut sync = Vec::new();
                    if road == "sync retry" {
                        sync.push((first, 2));
                        place(second);
                        sync.push((second, 1));
                    } else {
                        sync.push((first, 2));
                    }
                    if ok {
                        place(first);
                    }
                    for (hash, view) in sync {
                        let data = test_block_data(start, hash, view);
                        let data = bincode::deserialize(&data).unwrap();
                        assert!(orch.import_and_notify(data).await);
                    }
                    last = first;
                }
                "own payload" => {
                    if ok {
                        place(last);
                    }
                    orch.defer_finalization(1, last, QuorumCertificate::genesis());
                    let data = Arc::new(test_block_data(start, last, 1));
                    orch.handle_leader_payload_feedback(last, data).await;
                }
                "own head" => {
                    halt();
                    orch.announce_own_head(last).await;
                    orch.head_block_hash = last;
                }
                "commit after the halt" => {
                    place(last);
                    orch.record_eager_execution_validated(last);
                    halt();
                    orch.handle_block_committed(1, last, test_commit_qc(1, last), None)
                        .await;
                    assert_eq!(orch.last_commit_view, ok.then_some(1));
                }
                "start" => {
                    let parent = start;
                    orch.fcu_tags = Some(crate::fcu_tags::ForkchoiceTags::new(
                        move |hash| (*hash == last).then_some((3, parent)),
                        || None,
                    ));
                    orch.head_block_hash = last;
                    halt();
                    orch.announce_startup_forkchoice_tags().await;
                }
                other => panic!("{other}"),
            }
            // The execution layer's own blocks need no update.
            let told = ok && !persisted;
            assert_eq!(el.fcu_heads().contains(&last), told, "{road} {ok}");
            if !["own head", "start"].contains(&road) {
                assert_eq!(orch.head_block_hash == last, ok, "{road} {ok}");
            }
        }
    }
}
