//! State history starts at the snapshot (CP1 bundle or native snapshot).
//!
//! A node started from a snapshot at block P holds P's state in the state
//! tables and changesets only for blocks above P (the inits write empty
//! changesets up to P). Without a pruning boundary, reth's historical
//! provider reads a key with no history-index entry (one no block above P
//! changed) as "not yet written": an empty account or a zero slot. On a
//! snapshot node that is wrong for every such key, so `eth_getCode`,
//! `eth_getStorageAt`, `eth_getTransactionCount` and `eth_call` at an
//! explicit block number between P and the head silently returned empty
//! values (mxrp path 2, 2026-12-09). Reads at the head were right: they use
//! the latest state. (A key first changed at some B > P is already read
//! from B's changeset by the overlay provider; see the integration test
//! `tests/cp1_history_overlay.rs`.)
//!
//! Reth already has the exact semantics for a node without history below a
//! block: the `AccountHistory` / `StorageHistory` prune checkpoints. With the
//! history pruned through P, a key with no index entry is read from the
//! state tables (it has not changed since P) and a key first changed at
//! B > P from B's changeset. A read below P is refused (`StateAtBlockPruned`
//! or `InsufficientChangesets`, both reth's "pruned history unavailable",
//! code 4444) instead of serving an empty value. Reth's own snap sync writes
//! the same checkpoints at its pivot (`reth-snap-sync` `verify.rs`).

use alloy_primitives::B256;
use reth_provider::{
    BlockHashReader, BlockNumReader, ProviderResult, PruneCheckpointReader, PruneCheckpointWriter,
};
use reth_prune_types::{PruneCheckpoint, PruneSegment};

/// The history segments a CP1 snapshot has no data for below its pivot.
pub const CP1_HISTORY_SEGMENTS: [PruneSegment; 2] =
    [PruneSegment::AccountHistory, PruneSegment::StorageHistory];

/// Records that state history is absent through `pivot` (inclusive), so
/// historical reads at blocks `>= pivot` resolve unchanged keys from plain
/// state. A checkpoint at or above `pivot` is kept, never lowered. Returns
/// whether a checkpoint was written; the caller commits.
pub fn mark_history_from_snapshot<P>(provider: &P, pivot: u64) -> ProviderResult<bool>
where
    P: PruneCheckpointReader + PruneCheckpointWriter,
{
    let mut written = false;
    for segment in CP1_HISTORY_SEGMENTS {
        let covered = provider
            .get_prune_checkpoint(segment)?
            .and_then(|checkpoint| checkpoint.block_number)
            .is_some_and(|block| block >= pivot);
        if !covered {
            provider.save_prune_checkpoint(segment, PruneCheckpoint::pruned_through(pivot))?;
            written = true;
        }
    }
    Ok(written)
}

/// The head a native snapshot init (`n42-init-snapshot` without a bundle)
/// started this datadir at, or `None` for a datadir that has the chain
/// from block 1.
///
/// Before it recorded the history boundary itself, the native init wrote
/// placeholders below the snapshot head N: headers 1..N-1 are stored with
/// the hash zero and block N is the first stored with its real hash. Every
/// later block is real, so the dummies are exactly the blocks from 1 below
/// the first non-zero hash, which a binary search finds. (Since devlog-295 it
/// stores the headers of the `BLOCKHASH` window below N with their hashes and
/// this finds the lowest of them; such a datadir already has its boundary at
/// N, which is never lowered.) A synced datadir stores
/// block 1 with its real hash. A snapshot at N = 1 writes no dummy and is
/// not detected (no such chain exists; see devlog-262).
pub fn native_snapshot_head<P>(provider: &P) -> ProviderResult<Option<u64>>
where
    P: BlockHashReader + BlockNumReader,
{
    let dummy = |number: u64| -> ProviderResult<bool> {
        Ok(provider.block_hash(number)? == Some(B256::ZERO))
    };
    if !dummy(1)? {
        return Ok(None);
    }
    let mut high = provider.last_block_number()?;
    if high <= 1 || dummy(high)? {
        // A dummy chain without its real head is not a datadir the init
        // finished; leave it alone.
        return Ok(None);
    }
    // dummy(low) && !dummy(high)
    let mut low = 1;
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if dummy(middle)? {
            low = middle;
        } else {
            high = middle;
        }
    }
    Ok(Some(high))
}

/// Node start: records the history boundary for a datadir initialised
/// before the inits wrote it. The boundary is the CP1 record's pivot when
/// there is one; otherwise, on a native (non-Profile-1) chain, the head of
/// the native snapshot the datadir was started from. A Profile-1 datadir
/// without a CP1 record and a datadir synced from genesis are left alone.
/// Idempotent: returns the boundary only when a checkpoint was written; the
/// caller commits.
pub fn backfill_history_boundary<P>(
    provider: &P,
    cp1_pivot: Option<u64>,
    native_chain: bool,
) -> ProviderResult<Option<u64>>
where
    P: PruneCheckpointReader + PruneCheckpointWriter + BlockHashReader + BlockNumReader,
{
    let start = match cp1_pivot {
        Some(pivot) => Some(pivot),
        None if native_chain => native_snapshot_head(provider)?,
        None => None,
    };
    let Some(start) = start else {
        return Ok(None);
    };
    Ok(mark_history_from_snapshot(provider, start)?.then_some(start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, B256};
    use reth_provider::{
        DBProvider, DatabaseProviderFactory, HistoryReader,
        test_utils::create_test_provider_factory,
    };
    use reth_storage_api::HistoryInfo;

    /// The lowest block with history, as reth's overlay provider derives it
    /// from a prune checkpoint (`storage-overlay` `provider.rs`).
    fn lowest_available<P: PruneCheckpointReader>(
        provider: &P,
        segment: PruneSegment,
    ) -> Option<u64> {
        provider
            .get_prune_checkpoint(segment)
            .unwrap()
            .and_then(|checkpoint| checkpoint.block_number)
            .map(|block| block + 1)
    }

    #[test]
    fn marks_both_history_segments_once_and_never_lowers() {
        let factory = create_test_provider_factory();
        let provider = factory.database_provider_rw().unwrap();
        assert!(mark_history_from_snapshot(&provider, 100).unwrap());
        for segment in CP1_HISTORY_SEGMENTS {
            assert_eq!(
                provider.get_prune_checkpoint(segment).unwrap(),
                Some(PruneCheckpoint::pruned_through(100)),
                "{segment}"
            );
        }
        // Idempotent at the same pivot, and a lower pivot never lowers it.
        assert!(!mark_history_from_snapshot(&provider, 100).unwrap());
        assert!(!mark_history_from_snapshot(&provider, 50).unwrap());
        assert_eq!(
            provider
                .get_prune_checkpoint(PruneSegment::AccountHistory)
                .unwrap(),
            Some(PruneCheckpoint::pruned_through(100))
        );
        // A later pivot raises it.
        assert!(mark_history_from_snapshot(&provider, 120).unwrap());
        assert_eq!(
            lowest_available(&provider, PruneSegment::StorageHistory),
            Some(121)
        );
        provider.commit().unwrap();
    }

    /// The mxrp failure: a key the snapshot holds but no block above the
    /// pivot changed has no history entry. Without the checkpoint reth
    /// reads it as never written (an empty account, a zero slot); with it,
    /// from plain state.
    #[test]
    fn an_unchanged_snapshot_key_is_read_from_plain_state_not_as_unwritten() {
        let factory = create_test_provider_factory();
        let provider = factory.database_provider_rw().unwrap();
        let pivot = 14_741_725;
        let address = Address::repeat_byte(0x42);
        let slot = B256::ZERO;
        // A read of the state at block N looks up history at N + 1.
        let at_pivot = pivot + 1;

        let account = lowest_available(&provider, PruneSegment::AccountHistory);
        let storage = lowest_available(&provider, PruneSegment::StorageHistory);
        assert_eq!(
            provider
                .account_history_info(address, at_pivot, account)
                .unwrap(),
            HistoryInfo::NotYetWritten
        );
        assert_eq!(
            provider
                .storage_history_info(address, slot, at_pivot, storage)
                .unwrap(),
            HistoryInfo::NotYetWritten
        );

        mark_history_from_snapshot(&provider, pivot).unwrap();
        let account = lowest_available(&provider, PruneSegment::AccountHistory);
        let storage = lowest_available(&provider, PruneSegment::StorageHistory);
        assert_eq!(account, Some(pivot + 1));
        for block in [at_pivot, at_pivot + 339] {
            assert_eq!(
                provider
                    .account_history_info(address, block, account)
                    .unwrap(),
                HistoryInfo::MaybeInPlainState
            );
            assert_eq!(
                provider
                    .storage_history_info(address, slot, block, storage)
                    .unwrap(),
                HistoryInfo::MaybeInPlainState
            );
        }
    }

    #[test]
    fn the_start_backfill_needs_a_record_or_a_native_snapshot() {
        let factory = create_test_provider_factory();
        let provider = factory.database_provider_rw().unwrap();
        // Synced from genesis: blocks 0..=2 with their real hashes.
        let mut parent = B256::ZERO;
        for number in 0..=2 {
            let block = reth_primitives_traits::RecoveredBlock::<reth_ethereum_primitives::Block>::new_unhashed(
                reth_ethereum_primitives::Block {
                    header: alloy_consensus::Header {
                        number,
                        parent_hash: parent,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                vec![],
            );
            parent = block.hash();
            reth_provider::BlockWriter::insert_block(&provider, &block).unwrap();
        }
        assert_eq!(native_snapshot_head(&provider).unwrap(), None);
        // No record: nothing on a native chain synced from genesis, nothing
        // on a Profile-1 chain.
        for native_chain in [true, false] {
            assert_eq!(
                backfill_history_boundary(&provider, None, native_chain).unwrap(),
                None
            );
        }
        for segment in CP1_HISTORY_SEGMENTS {
            assert_eq!(provider.get_prune_checkpoint(segment).unwrap(), None);
        }
        // A CP1 record: written once, then a no-op.
        assert_eq!(
            backfill_history_boundary(&provider, Some(2), false).unwrap(),
            Some(2)
        );
        assert_eq!(
            backfill_history_boundary(&provider, Some(2), false).unwrap(),
            None
        );
        assert_eq!(
            lowest_available(&provider, PruneSegment::AccountHistory),
            Some(3)
        );
    }
}
