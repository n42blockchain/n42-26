//! CP1 next-block amendment (draft 4, rule 4): a node started from a bundle
//! that carried `next-block.rlp` executes block P+1 at start through the
//! authorized catch-up import and makes it the head, so no peer must still
//! hold P+1. The stored copy is kept until reth holds P+1 persisted (a crash
//! before that imports it again), removed when the import is skipped or
//! refused, and kept by a halted node for its next start.

use super::*;
use crate::block_journal::{BLOCK_JOURNAL_FILE, BlockJournal, FnPersistedChain};

/// A started orchestrator at head P = 0 (hash 0x10, the fixture's genesis)
/// with the stored block P+1 (parent `parent`) at `path`.
async fn with_next_block(
    path: &std::path::Path,
    parent: B256,
) -> (ConsensusService, Arc<MockExecutionLayer>, B256) {
    let (orch, _network, mock, _peer, _chain) =
        range_catchup_orchestrator(crate::range_catchup::AnchorMode::Observe).await;
    let (hash, rlp) = test_gov5_block_rlp(parent, 1, 1);
    std::fs::write(path, &rlp).unwrap();
    let block = n42_network::decode_wire_block_rlp(&rlp).expect("block P+1 decodes");
    assert_eq!(block.block_hash, hash);
    let orch = orch.with_cp1_next_block(block, path.to_path_buf());
    (orch, mock, hash)
}

/// A block journal whose view of reth's persisted chain is `persisted`
/// (height -> hash), shared so the test can move it.
fn journal_with(
    dir: &std::path::Path,
    persisted: Arc<std::sync::Mutex<Vec<B256>>>,
) -> Arc<BlockJournal> {
    let (journal, _) = BlockJournal::open(dir.join(BLOCK_JOURNAL_FILE)).unwrap();
    let tip = Arc::clone(&persisted);
    journal.set_persisted_chain(Arc::new(FnPersistedChain::new(
        move || (tip.lock().unwrap().len() as u64).checked_sub(1),
        move |number| persisted.lock().unwrap().get(number as usize).copied(),
    )));
    Arc::new(journal)
}

#[tokio::test(flavor = "current_thread")]
async fn the_stored_next_block_is_executed_and_kept_until_reth_persists_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    let head = B256::repeat_byte(0x10);
    let (orch, mock, hash) = with_next_block(&path, head).await;
    let persisted = Arc::new(std::sync::Mutex::new(vec![head]));
    let mut orch = orch.with_block_journal(journal_with(dir.path(), Arc::clone(&persisted)));
    assert_eq!(orch.head_block_hash, head);

    orch.import_cp1_next_block().await;
    assert_eq!(mock.new_payload_hashes(), vec![hash], "P+1 executed once");
    assert_eq!(
        mock.fcu_heads(),
        vec![hash],
        "commit-covered: forkchoice moves to P+1"
    );
    assert_eq!(orch.head_block_hash, hash);
    assert_eq!(orch.head_block_number, 1);
    assert!(orch.cp1_next_block.is_none());
    // reth has not persisted P+1 yet: a crash now restarts at P, and the
    // copy must still be there.
    assert!(path.exists(), "kept until P+1 is persisted");

    // Checked at most once a second.
    persisted.lock().unwrap().push(hash);
    orch.remove_persisted_cp1_next_block();
    assert!(path.exists(), "throttled");
    if let Some((_, _, _, last)) = orch.cp1_next_block_cleanup.as_mut() {
        *last = None;
    }
    orch.remove_persisted_cp1_next_block();
    assert!(!path.exists(), "removed once reth holds P+1 persisted");
    assert!(orch.cp1_next_block_cleanup.is_none());

    // Once only.
    orch.import_cp1_next_block().await;
    assert_eq!(mock.new_payload_hashes(), vec![hash]);
}

/// Without a view of reth's persisted chain the copy stays; the next
/// start, at a head past P, removes it.
#[tokio::test(flavor = "current_thread")]
async fn without_a_persisted_chain_view_the_copy_waits_for_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    let (mut orch, _mock, hash) = with_next_block(&path, B256::repeat_byte(0x10)).await;
    orch.import_cp1_next_block().await;
    assert_eq!(orch.head_block_hash, hash);
    assert!(path.exists());
    assert!(
        orch.cp1_next_block_cleanup.is_none(),
        "no loop polling without a view"
    );
}

/// A restart after P+1 was imported: the execution head is P+1 itself,
/// so the stored block is not its successor; it is skipped and removed.
#[tokio::test(flavor = "current_thread")]
async fn a_restart_with_the_head_past_p_skips_and_removes_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    let (mut orch, mock, hash) = with_next_block(&path, B256::repeat_byte(0x10)).await;
    orch.head_block_hash = hash;
    orch.head_block_number = 1;

    orch.import_cp1_next_block().await;
    assert!(mock.new_payload_hashes().is_empty(), "nothing executed");
    assert!(mock.fcu_heads().is_empty());
    assert_eq!(orch.head_block_hash, hash);
    assert!(!path.exists(), "the copy is not left behind");
}

/// A head that is not P (not the stored block's parent) is skipped too.
#[tokio::test(flavor = "current_thread")]
async fn a_next_block_that_does_not_extend_the_head_is_skipped_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    let (mut orch, mock, _hash) = with_next_block(&path, B256::repeat_byte(0x77)).await;
    let head = orch.head_block_hash;

    orch.import_cp1_next_block().await;
    assert!(mock.new_payload_hashes().is_empty());
    assert_eq!(orch.head_block_hash, head);
    assert!(!path.exists());
}

#[tokio::test(flavor = "current_thread")]
async fn a_next_block_the_execution_layer_refuses_is_removed_for_the_peer_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    let head = B256::repeat_byte(0x10);
    let (mut orch, _mock, _hash) = with_next_block(&path, head).await;
    let refusing = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Invalid {
            validation_error: "test".to_owned(),
        },
        PayloadStatusEnum::Valid,
    ));
    orch.el = Some(refusing.clone());

    orch.import_cp1_next_block().await;
    assert_eq!(refusing.new_payload_hashes().len(), 1, "tried once");
    assert!(
        refusing.fcu_heads().is_empty(),
        "no forkchoice to a refused block"
    );
    assert_eq!(orch.head_block_hash, head, "the head stays at P");
    assert!(!path.exists(), "removed: peers supply P+1");
}

/// new_payload Valid, then the forkchoice update fails: the head stays at
/// P, and the copy is removed so the peer paths supply P+1.
#[tokio::test(flavor = "current_thread")]
async fn a_next_block_whose_forkchoice_update_fails_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    let head = B256::repeat_byte(0x10);
    let (mut orch, _mock, hash) = with_next_block(&path, head).await;
    let fcu_refused = Arc::new(MockExecutionLayer::new(
        PayloadStatusEnum::Valid,
        PayloadStatusEnum::Invalid {
            validation_error: "test".to_owned(),
        },
    ));
    orch.el = Some(fcu_refused.clone());

    orch.import_cp1_next_block().await;
    assert_eq!(fcu_refused.new_payload_hashes(), vec![hash], "executed");
    assert_eq!(fcu_refused.fcu_heads(), vec![hash], "forkchoice tried");
    assert_eq!(orch.head_block_hash, head, "the head stays at P");
    assert!(!path.exists(), "removed: peers supply P+1");
    assert!(orch.cp1_next_block_cleanup.is_none());
}

/// A halted node imports nothing and keeps the copy for its next start.
#[tokio::test(flavor = "current_thread")]
async fn a_halted_node_keeps_the_copy_for_its_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    let head = B256::repeat_byte(0x10);
    let (orch, mock, _hash) = with_next_block(&path, head).await;
    let halt = Arc::new(crate::halt::Halt::in_memory());
    halt.trip(crate::halt::HaltEvidence {
        reason: crate::halt::HaltReason::ConflictingCommit {
            number: 7,
            committed: B256::repeat_byte(1),
            conflicting: B256::repeat_byte(2),
        },
        view: 9,
        commit_qc: None,
        at_unix_ms: 1,
    });
    let mut orch = orch.with_halt(halt);

    orch.import_cp1_next_block().await;
    assert!(mock.new_payload_hashes().is_empty(), "nothing executed");
    assert_eq!(orch.head_block_hash, head);
    assert!(path.exists(), "kept for the next start");
    assert!(orch.cp1_next_block.is_none(), "taken once");
}
