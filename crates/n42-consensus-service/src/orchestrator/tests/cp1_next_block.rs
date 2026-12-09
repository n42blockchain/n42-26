//! CP1 next-block amendment (draft 4, rule 4): a node started from a bundle
//! that carried `next-block.rlp` executes block P+1 at start through the
//! authorized catch-up import and makes it the head, so no peer must still
//! hold P+1. The stored copy is removed after the attempt, imported or not.

use super::*;

/// A started orchestrator at head P = 0 (the fixture's genesis) with the
/// stored block P+1 at `path`.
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

#[tokio::test(flavor = "current_thread")]
async fn the_stored_next_block_is_executed_and_becomes_the_head() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    let head = B256::repeat_byte(0x10);
    let (mut orch, mock, hash) = with_next_block(&path, head).await;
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
    assert!(
        !path.exists(),
        "the stored copy is removed after the import"
    );
    assert!(orch.cp1_next_block.is_none());

    // Once only.
    orch.import_cp1_next_block().await;
    assert_eq!(mock.new_payload_hashes(), vec![hash]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_next_block_that_does_not_extend_the_head_is_skipped_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp1-next-block.rlp");
    // A restart already past P, or a head that is not P: not its parent.
    let (mut orch, mock, _hash) = with_next_block(&path, B256::repeat_byte(0x77)).await;
    let head = orch.head_block_hash;

    orch.import_cp1_next_block().await;
    assert!(mock.new_payload_hashes().is_empty(), "nothing executed");
    assert!(mock.fcu_heads().is_empty());
    assert_eq!(orch.head_block_hash, head);
    assert!(!path.exists(), "a stale copy is not left behind");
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
