//! A range catch-up: the marker is at a batch's last block before the batch is executed,
//! so the execution head is never above it, with stops and other commits in between.

use super::evidence::{Member, marker_on_disk, vote_for};
use super::restored_lock::{ErrorLines, start_on};
use super::*;
use crate::committed_head_resolver::DIVERGENCE_FLAG_FILE;
use std::collections::HashSet;

/// The block the member catches up to.
const TOP: usize = 85;

struct Chain {
    blocks: Vec<(B256, Vec<u8>)>,
    /// The headers that came to the member.
    seen: Arc<Mutex<HashSet<B256>>>,
    /// A sibling of block 11.
    beside: (B256, Vec<u8>),
}

fn block(parent: B256, number: u64, qc: Option<QuorumCertificate>, salt: u64) -> (B256, Vec<u8>) {
    let mut extra = b"N42H".to_vec();
    extra.extend_from_slice(&number.to_le_bytes());
    if let Some(qc) = qc {
        extra.extend(n42_network::h2_wire::encode_h2_qc(&wire(qc)).unwrap());
    }
    extra.extend([0; 96]);
    let block = Block::<TxEnvelope> {
        header: Header {
            parent_hash: parent,
            ommers_hash: B256::ZERO,
            transactions_root: calculate_transaction_root::<TxEnvelope>(&[]),
            number,
            gas_limit: salt,
            base_fee_per_gas: Some(0),
            extra_data: extra.into(),
            ..Default::default()
        },
        body: BlockBody::default(),
    };
    let hash = block.header.hash_slow();
    let data = ExecutionData::from_block_unchecked(hash, &block);
    (hash, n42_network::encode_gov5_block_rlp(&data).unwrap())
}

/// Blocks up to [`TOP`]: each header has the CommitQC of the block below, but not those
/// of blocks 36 to 74.
fn chain(salt: u64) -> Chain {
    chain_with(salt, |number| !(36..75).contains(&number))
}

fn chain_with(salt: u64, carries: impl Fn(u64) -> bool) -> Chain {
    chain_naming(salt, carries, None)
}

/// As [`chain_with`]; the header of the block `names` has a CommitQC of its parent's view for the
/// sibling of block 11 in place of the one for the block below.
fn chain_naming(salt: u64, carries: impl Fn(u64) -> bool, names: Option<u64>) -> Chain {
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let mut blocks = vec![(identity().genesis_hash, Vec::new())];
    for number in 1..=TOP as u64 {
        let parent = blocks.last().unwrap().0;
        let qc = if names == Some(number) {
            let beside = block(blocks[10].0, 11, None, salt + 1).0;
            Some(qc(&probe, number - 1, beside, true))
        } else {
            (number > 1 && carries(number)).then(|| qc(&probe, number - 1, parent, true))
        };
        blocks.push(block(parent, number, qc, salt));
    }
    let beside = block(blocks[10].0, 11, None, salt + 1);
    Chain {
        blocks,
        seen: Arc::default(),
        beside,
    }
}

impl Chain {
    fn links(&self) -> impl ChainView + EmbeddedQcs + Send + Sync + use<> {
        let seen = Arc::clone(&self.seen);
        HashBoundLinks::new(move |hash: &B256| {
            let here = seen.lock().unwrap().contains(hash);
            here.then(|| n42_consensus::gov5_native_header_rlp(hash))?
        })
    }

    fn sees(&self, (hash, rlp): &(B256, Vec<u8>)) {
        n42_network::decode_gov5_block_rlp(rlp).unwrap();
        self.seen.lock().unwrap().insert(*hash);
    }

    /// The member started from `dir` in `view`; `head` is its execution head.
    fn member(&self, dir: &std::path::Path, view: u64, head: usize) -> Member {
        self.seen.lock().unwrap().clear();
        for block in &self.blocks[1..=head] {
            self.sees(block);
        }
        let started = start_on(dir, view, || self.links());
        let mut member = Member::new(started, self.blocks[head].0);
        let orch = &mut member.orch;
        orch.head_block_number = head as u64;
        orch.execution_validated_head_view = head as u64;
        orch.async_finalize_fcu = false;
        orch.range_catchup.enforce_anchors();
        orch.enter_start_view();
        member
    }

    fn number(&self, hash: B256) -> usize {
        self.blocks.iter().position(|(at, _)| *at == hash).unwrap()
    }

    /// Pulls until nothing is asked for any more; the head is never above the marker.
    async fn pull(&self, member: &mut Member, dir: &std::path::Path) {
        self.pull_until(member, dir, |_| false).await;
    }

    async fn pull_until(
        &self,
        member: &mut Member,
        dir: &std::path::Path,
        done: impl Fn(&MockExecutionLayer) -> bool,
    ) {
        let peer = n42_network::PeerId::random();
        let orch = &mut member.orch;
        orch.note_range_peer_status(peer, TOP as u64);
        let now = std::time::Instant::now();
        assert!(
            orch.range_catchup
                .activate(orch.head_block_number, TOP as u64, now)
        );
        orch.range_catchup.note_strict_anchor(self.blocks[TOP].0);
        for _ in 0..40 {
            if done(&member.el) {
                return;
            }
            orch.drive_range_catchup().await;
            let ranges: Vec<_> = std::iter::from_fn(|| member.lanes.0.try_recv().ok())
                .chain(std::iter::from_fn(|| member.lanes.1.try_recv().ok()))
                .filter_map(|command| match command {
                    NetworkCommand::RequestGov5Range { start, count, .. } => Some((start, count)),
                    _ => None,
                })
                .collect();
            for (start, count) in ranges {
                let end = (start + count).min(TOP as u64 + 1);
                let asked = &self.blocks[start as usize..end as usize];
                asked.iter().for_each(|block| self.sees(block));
                let rlps = asked.iter().map(|(_, rlp)| rlp.clone()).collect();
                deliver_range_reply(orch, peer, start, rlps).await;
            }
            let (head, marker) = (orch.head_block_hash, marker_on_disk(dir));
            if !orch.engine.committed_head_diverged() {
                assert!(self.number(head) <= self.number(marker));
            }
        }
    }
}

/// Several batches, a stretch without certificates, a partial batch at the end: the head
/// reaches the target, and so does the marker. A higher commit without a header, known
/// from the start, changes nothing.
#[tokio::test]
async fn a_long_catch_up_ends_with_head_and_marker_at_the_target() {
    for known in [false, true] {
        let chain = chain(1000 + u64::from(known));
        let dir = tempfile::tempdir().unwrap();
        let mut member = chain.member(dir.path(), 1, 1);
        commit(&mut member.orch.engine, 1, chain.blocks[1].0);
        member.deliver().await;
        if known {
            let far = B256::repeat_byte(0x5a);
            commit(&mut member.orch.engine, 200, far);
            assert_eq!(lock_on_disk(dir.path()), Some((200, far)));
        }
        let top = qc(&member.orch.engine, TOP as u64, chain.blocks[TOP].0, true);
        member.orch.engine.offer_commit(&top);
        chain.pull(&mut member, dir.path()).await;
        assert_eq!(chain.number(member.orch.head_block_hash), TOP, "{known}");
        assert_eq!(chain.number(marker_on_disk(dir.path())), TOP, "{known}");
        let executed = member.el.new_payload_hashes();
        assert_eq!(executed.len(), TOP - 1, "{known}: each block once");
        assert!(member.el.fcu_heads().len() <= 7, "{known}: one for a batch");
    }
}

/// A restart in a catch-up, the lock's commit far above and without a header: the head
/// goes on to the target with the marker.
#[tokio::test]
async fn a_catch_up_goes_on_after_a_restart() {
    let chain = chain(6000);
    let dir = tempfile::tempdir().unwrap();
    let mut member = chain.member(dir.path(), 1, 1);
    member.orch.engine.on_timeout().unwrap();
    commit(&mut member.orch.engine, 1, chain.blocks[1].0);
    member.deliver().await;
    let far = B256::repeat_byte(0x5a);
    commit(&mut member.orch.engine, 200, far);
    let any = |el: &MockExecutionLayer| !el.new_payload_hashes().is_empty();
    chain.pull_until(&mut member, dir.path(), any).await;
    let head = chain.number(member.orch.head_block_hash);
    assert!((1..TOP).contains(&head));
    assert_eq!(lock_on_disk(dir.path()), Some((200, far)));
    let view = member.orch.engine.current_view();
    drop(member);

    let mut member = chain.member(dir.path(), view, head);
    let top = qc(&member.orch.engine, TOP as u64, chain.blocks[TOP].0, true);
    member.orch.engine.offer_commit(&top);
    chain.pull(&mut member, dir.path()).await;
    assert_eq!(chain.number(member.orch.head_block_hash), TOP);
    assert_eq!(chain.number(marker_on_disk(dir.path())), TOP);
    let known = member.orch.engine.committed_head_resolver().known_commit();
    assert_eq!(known.map(|qc| qc.block_hash), Some(far));
}

async fn first_request(member: &mut Member) -> (n42_network::PeerId, u64, u64) {
    let peer = n42_network::PeerId::random();
    let orch = &mut member.orch;
    orch.note_range_peer_status(peer, TOP as u64);
    let now = std::time::Instant::now();
    assert!(orch.range_catchup.activate(1, TOP as u64, now));
    orch.drive_range_catchup().await;
    std::iter::from_fn(|| member.lanes.0.try_recv().ok())
        .chain(std::iter::from_fn(|| member.lanes.1.try_recv().ok()))
        .find_map(|command| match command {
            NetworkCommand::RequestGov5Range { start, count, .. } => Some((peer, start, count)),
            _ => None,
        })
        .unwrap()
}

/// A header in the middle of a range reply has the CommitQC of a block on another chain,
/// and the headers above it those of their parents: that commit is offered too. The fork
/// is found when the reply was handled, or, while headers are missing, the commit is in the
/// file of the waiting commits.
#[tokio::test]
async fn a_lower_commit_beside_a_range_reply_is_offered() {
    for known in [true, false] {
        let chain = chain_naming(8000 + u64::from(known), |_| true, Some(20));
        let dir = tempfile::tempdir().unwrap();
        let mut member = chain.member(dir.path(), 1, 1);
        commit(&mut member.orch.engine, 1, chain.blocks[1].0);
        member.deliver().await;
        if known {
            chain.sees(&chain.beside);
        }
        let (peer, start, count) = first_request(&mut member).await;
        let end = (start + count).min(TOP as u64 + 1) as usize;
        let part = &chain.blocks[start as usize..end];
        (part.iter().enumerate())
            .filter(|(at, _)| known || *at != 3)
            .for_each(|(_, block)| chain.sees(block));
        let rlps = part.iter().map(|(_, rlp)| rlp.clone()).collect();
        deliver_range_reply(&mut member.orch, peer, start, rlps).await;
        assert_eq!(member.orch.engine.committed_head_diverged(), known);
        if !known {
            let waits = super::waiting_file::on_disk(dir.path());
            assert!(waits.contains(&(19, chain.beside.0)), "{waits:?}");
        }
    }
}

/// The commit that the headers of a range reply carry is far above the first batch and has
/// no place yet, because one header is not known here: it is in the file of the waiting
/// commits when the reply was handled.
#[tokio::test]
async fn a_commit_in_a_range_reply_is_in_the_file_at_once() {
    let chain = chain_with(7000, |_| true);
    let dir = tempfile::tempdir().unwrap();
    let mut member = chain.member(dir.path(), 1, 1);
    commit(&mut member.orch.engine, 1, chain.blocks[1].0);
    member.deliver().await;
    let (peer, start, count) = first_request(&mut member).await;
    let end = (start + count).min(TOP as u64 + 1) as usize;
    let part = &chain.blocks[start as usize..end];
    (part.iter().enumerate())
        .filter(|(at, _)| *at != 48)
        .for_each(|(_, block)| chain.sees(block));
    let rlps = part.iter().map(|(_, rlp)| rlp.clone()).collect();
    deliver_range_reply(&mut member.orch, peer, start, rlps).await;
    let waits = super::waiting_file::on_disk(dir.path());
    let last = (end as u64 - 2, chain.blocks[end - 2].0);
    assert_eq!(waits.last(), Some(&last));
}

/// A batch ends at the last block that a held header names as committed.
#[tokio::test]
async fn a_batch_ends_at_a_committed_block() {
    let chain = chain_with(5000, |number| number <= 21);
    let dir = tempfile::tempdir().unwrap();
    let mut member = chain.member(dir.path(), 1, 1);
    commit(&mut member.orch.engine, 1, chain.blocks[1].0);
    member.deliver().await;
    let any = |el: &MockExecutionLayer| !el.new_payload_hashes().is_empty();
    chain.pull_until(&mut member, dir.path(), any).await;
    let executed = member.el.new_payload_hashes();
    assert_eq!(executed.last(), Some(&chain.blocks[20].0));
    assert_eq!(chain.number(marker_on_disk(dir.path())), 20);
}

/// No header names a commit: every batch is executed, the head stays at the marker, and
/// follows when a commit is placed.
#[tokio::test]
async fn blocks_without_a_placed_commit_are_executed_and_the_head_follows_it() {
    for (depth, handled) in [(0, true), (4, true), (0, false)] {
        let chain = chain_with(4000 + depth as u64 + 10 * u64::from(handled), |_| false);
        let dir = tempfile::tempdir().unwrap();
        let mut member = chain.member(dir.path(), 1, 1);
        commit(&mut member.orch.engine, 1, chain.blocks[1].0);
        member.deliver().await;
        member.orch.range_pipeline_depth = depth;
        chain.pull(&mut member, dir.path()).await;
        assert_eq!(member.el.new_payload_hashes().len(), TOP - 1);
        member.orch.follow_committed_head().await;
        assert_eq!(chain.number(member.orch.head_block_hash), 1);
        let top = qc(&member.orch.engine, TOP as u64, chain.blocks[TOP].0, true);
        member.orch.engine.offer_commit(&top);
        if handled {
            // The commit's own handler comes first.
            member.orch.engine.enter_known_commit().unwrap();
            member.orch.engine.recheck_committed_head().unwrap();
            member.orch.follow_committed_head().await;
            assert_eq!(chain.number(member.orch.head_block_hash), 1);
            while let Ok(output) = member.orch.output_rx.try_recv() {
                member.orch.handle_engine_output(output).await;
            }
        } else {
            // It is above the view and not told yet.
            member.orch.follow_committed_head().await;
            assert_eq!(member.orch.head_block_number, TOP as u64);
        }
        assert_eq!(chain.number(member.orch.head_block_hash), TOP);
        assert_eq!(marker_on_disk(dir.path()), chain.blocks[TOP].0);
        let told = member.el.fcu_heads().len();
        member.orch.follow_committed_head().await;
        assert_eq!(member.el.fcu_heads().len(), told, "once");
    }
}

/// A commit beside the blocks of a batch, its header here: no block is executed.
#[tokio::test]
async fn a_known_commit_beside_the_batch_lets_none_of_it_out() {
    for view in [11u64, 200] {
        let chain = chain(2000 + view);
        let dir = tempfile::tempdir().unwrap();
        let mut member = chain.member(dir.path(), 1, 1);
        commit(&mut member.orch.engine, 1, chain.blocks[1].0);
        member.deliver().await;
        let beside = qc(&member.orch.engine, view, chain.beside.0, true);
        member.orch.engine.offer_commit(&beside);
        chain.sees(&chain.beside);
        chain.pull(&mut member, dir.path()).await;
        assert!(member.orch.engine.committed_head_diverged(), "{view}");
        assert!(member.el.new_payload_hashes().is_empty(), "{view}");
        assert_eq!(chain.number(member.orch.head_block_hash), 1, "{view}");
    }
}

/// A stop after the marker moved for a batch, before its first block or in its middle.
/// The start has the marker above the head: no alarm, no vote for a child of the
/// marker's block, and the blocks are pulled again; at the target it votes. A commit beside
/// that comes after the stop halts; the line names the head.
#[tokio::test]
async fn a_stop_in_a_batch_goes_on_from_the_head_to_the_marker() {
    for executed in [0usize, 5] {
        for fork in [false, true] {
            let at = format!("{executed} {fork}");
            let chain = chain(3000 + 10 * executed as u64 + u64::from(fork));
            let dir = tempfile::tempdir().unwrap();
            let mut member = chain.member(dir.path(), 1, 1);
            member.orch.engine.on_timeout().unwrap();
            commit(&mut member.orch.engine, 1, chain.blocks[1].0);
            member.deliver().await;
            let valid = std::iter::repeat_n(PayloadStatusEnum::Valid, executed);
            member.orch.el = Some(Arc::new(MockExecutionLayer::with_new_payload_statuses(
                valid.chain([PayloadStatusEnum::Syncing]),
                PayloadStatusEnum::Valid,
            )));
            chain.pull(&mut member, dir.path()).await;
            let head = chain.number(member.orch.head_block_hash);
            let marker = chain.number(marker_on_disk(dir.path()));
            assert_eq!(head, 1 + executed, "{at}");
            assert!((33..36).contains(&marker), "{at}");
            let view = member.orch.engine.current_view();
            drop(member);

            let mut member = chain.member(dir.path(), view, head);
            assert!(!member.orch.engine.committed_head_diverged(), "{at}");
            assert_eq!(marker_on_disk(dir.path()), chain.blocks[marker].0);
            let (own, child) = (chain.blocks[marker].0, chain.blocks[marker + 1].0);
            let engine = &mut member.orch.engine;
            let mut next = engine.current_view().max(marker as u64) + 1;
            next += u64::from(next % u64::from(N) == u64::from(ME));
            let justify = qc(engine, next - 1, own, false);
            engine.adopt_verified_qc(&justify).unwrap();
            let message = proposal(engine, next, child, justify);
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
                .unwrap();
            engine.recheck_committed_head().unwrap();
            assert!(round1_votes(&mut member.orch.output_rx).is_empty(), "{at}");
            if fork {
                let beside = qc(&member.orch.engine, 200, chain.beside.0, true);
                chain.sees(&chain.beside);
                member.orch.engine.offer_commit(&beside);
                let named = format!("execution_head=Some({})", chain.blocks[head].0);
                let (lines, listens) = ErrorLines::listen();
                chain.pull(&mut member, dir.path()).await;
                drop(listens);
                assert_eq!(lines.with(&named), 1, "{at}");
                assert!(dir.path().join(DIVERGENCE_FLAG_FILE).exists(), "{at}");
                assert!(member.el.new_payload_hashes().is_empty(), "{at}");
                assert_eq!(chain.number(member.orch.head_block_hash), head, "{at}");
                assert!(round1_votes(&mut member.orch.output_rx).is_empty());
                continue;
            }
            let top = qc(&member.orch.engine, TOP as u64, chain.blocks[TOP].0, true);
            member.orch.engine.offer_commit(&top);
            chain.pull(&mut member, dir.path()).await;
            assert_eq!(chain.number(member.orch.head_block_hash), TOP, "{at}");
            assert_eq!(marker_on_disk(dir.path()), chain.blocks[TOP].0, "{at}");
            round1_votes(&mut member.orch.output_rx);
            member.orch.engine.enter_known_commit().unwrap();
            let next = B256::repeat_byte(0x86);
            let votes = vote_for(&mut member.orch, next, chain.blocks[TOP].0);
            assert_eq!(votes.len(), 1, "{at}");
        }
    }
}
