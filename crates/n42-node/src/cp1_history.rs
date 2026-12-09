//! CP1: state history starts at the snapshot.
//!
//! A node started from a checkpoint bundle at pivot P holds P's state in the
//! plain/hashed state tables and changesets only for blocks above P (the
//! init writes empty changesets up to P). Reth's historical reads resolve a
//! key through the history index:
//!
//! - no index entry and no pruning boundary → "not yet written", served as
//!   an empty account or a zero slot;
//! - a first index entry after the requested block and no boundary → the
//!   same.
//!
//! On a CP1 node both cases are wrong for every key the snapshot holds: the
//! key was written (by the chain below P, whose history the node does not
//! have), so `eth_getCode`, `eth_getStorageAt`, `eth_getTransactionCount`
//! and `eth_call` at an explicit block number between P and the head
//! silently returned empty values (mxrp path 2, 2026-12-09). Reads at the
//! head were right because they use the latest state.
//!
//! Reth already has the exact semantics for a node without history below a
//! block: the `AccountHistory` / `StorageHistory` prune checkpoints. With the
//! history pruned through P, a key with no index entry is read from plain
//! state (it has not changed since P) and a key first changed at B > P is
//! read from B's changeset (its value before B, i.e. its value since P).
//! A read below P fails with `StateAtBlockPruned` instead of serving an
//! empty value. Reth's own snap sync writes the same checkpoints at its
//! pivot (`reth-snap-sync` `verify.rs`).

use reth_provider::{ProviderResult, PruneCheckpointReader, PruneCheckpointWriter};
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
}
