//! The block hashes `BLOCKHASH` may ask for in the block after a head.
//!
//! Block H+1 may ask for the 256 blocks H-255..=H. Block zero always has its
//! hash, so the window here is max(1, H-255)..=H. A datadir that lacks one of
//! them stops at the first block that asks for it, for good: nothing fills in
//! headers below the head (devlog-295). A node that votes must not get there,
//! because more than f members in that state stop the chain.
//!
//! The snapshot inits write the headers of the window with their real hashes.
//! A datadir from before they did holds placeholders with the hash zero below
//! its first block, and a node that may vote is refused at start. The check
//! reads the stored hashes only, not a marker, so it finds every such datadir,
//! and it passes on its own once the window has left the placeholders behind.

use alloy_primitives::B256;
use n42_tx_types::N42Primitives;
use reth_db::{mdbx::DatabaseArguments, open_db_read_only};
use reth_db_api::{Database, tables, transaction::DbTx};
use reth_provider::{
    BlockHashReader, BlockNumReader, ProviderResult, providers::StaticFileProvider,
};
use reth_stages_types::StageId;
use reth_static_file_types::StaticFileSegment;
use std::{ops::RangeInclusive, path::Path};

/// The blocks above zero whose hash block `head + 1` may ask for.
pub fn blockhash_window(head: u64) -> RangeInclusive<u64> {
    head.saturating_sub(255).max(1)..=head
}

/// A window of which some hashes are not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGap {
    /// The head the window belongs to.
    pub head: u64,
    /// Blocks of the window whose hash is known.
    pub found: u64,
    /// Blocks in the window.
    pub needed: u64,
    /// The lowest block without a hash.
    pub lowest_missing: u64,
    /// The highest block without a hash.
    pub highest_missing: u64,
}

impl WindowGap {
    /// The gap of `window` (for `head`) where `known` says whether a block's
    /// hash is known; `None` when every one is.
    pub fn find<E>(
        head: u64,
        window: RangeInclusive<u64>,
        mut known: impl FnMut(u64) -> Result<bool, E>,
    ) -> Result<Option<Self>, E> {
        let mut needed = 0;
        let mut found = 0;
        let mut missing = None;
        for number in window {
            needed += 1;
            if known(number)? {
                found += 1;
            } else {
                let (lowest, _) = missing.unwrap_or((number, number));
                missing = Some((lowest, number));
            }
        }
        Ok(missing.map(|(lowest_missing, highest_missing)| Self {
            head,
            found,
            needed,
            lowest_missing,
            highest_missing,
        }))
    }
}

/// The gap in the stored hashes of the window of `head`. A hash is missing
/// when the block has no header and when the header is a placeholder (zero).
pub fn stored_window_gap<P: BlockHashReader>(
    provider: &P,
    head: u64,
) -> ProviderResult<Option<WindowGap>> {
    WindowGap::find(head, blockhash_window(head), |number| {
        Ok(provider
            .block_hash(number)?
            .is_some_and(|hash| hash != B256::ZERO))
    })
}

fn refuse(gap: WindowGap) -> eyre::Report {
    let window = blockhash_window(gap.head);
    eyre::eyre!(
        "refusing to start a node that may vote: the datadir holds {} of the {} block hashes {}..={} that BLOCKHASH in block {} may ask for (block {} is missing). A block that asks for a missing one would stop this node for good. Import the head again into a new datadir with its ancestor headers (n42-init-snapshot --ancestor-headers), or run this datadir as a non-voting node (N42_OBSERVER_MODE=1, on Profile 1 N42_FOLLOWER_MODE=1) until its head is at block {} or above",
        gap.found,
        gap.needed,
        window.start(),
        window.end(),
        gap.head + 1,
        gap.lowest_missing,
        gap.highest_missing + 256
    )
}

/// The start check of a node that may vote, on the datadir as it lies on
/// disk: reth has not opened its static files yet, and nothing of the
/// consensus state is written. Returns the head it checked, or `None` when
/// the static files cannot be read as they are.
///
/// The head is the block the last committed database transaction names, which
/// is what reth starts from. The static files are synced before that commit
/// and cut only after it, so they reach the head; should they not, the head
/// is where they end, because reth unwinds to that point. Either this or a
/// file a crash left half cut is repaired by reth when it opens them, so
/// [`check_opened_datadir`] has the last word.
pub fn check_datadir_at(
    db: &Path,
    db_args: DatabaseArguments,
    static_files: &Path,
) -> eyre::Result<Option<u64>> {
    // A datadir that does not exist yet.
    if !db.join("mdbx.dat").exists() {
        return Ok(Some(0));
    }
    match open_db_read_only(db, db_args) {
        Ok(db) => check_datadir(&db, static_files),
        Err(error) => {
            tracing::warn!(
                target: "n42::node",
                %error,
                "database not readable before reth opens it; the BLOCKHASH window is checked after that"
            );
            Ok(None)
        }
    }
}

/// [`check_datadir_at`] on an open database.
pub fn check_datadir<DB: Database>(db: &DB, static_files: &Path) -> eyre::Result<Option<u64>> {
    // A first start that died before reth made its tables leaves a database
    // without them; reth makes them at the next start.
    let finish = db
        .tx()
        .and_then(|tx| tx.get::<tables::StageCheckpoints>(StageId::Finish.to_string()));
    let committed = match finish {
        Ok(checkpoint) => checkpoint.map_or(0, |checkpoint| checkpoint.block_number),
        Err(error) => {
            tracing::warn!(
                target: "n42::node",
                %error,
                "the database names no head before reth opens it; the BLOCKHASH window is checked after that"
            );
            return Ok(None);
        }
    };
    // A new datadir or genesis only: an empty window, and no file to open.
    if committed == 0 {
        return Ok(Some(0));
    }
    let read = || -> ProviderResult<_> {
        let files = StaticFileProvider::<N42Primitives>::read_only(static_files)?;
        let head = files
            .get_highest_static_file_block(StaticFileSegment::Headers)
            .unwrap_or(0)
            .min(committed);
        Ok((stored_window_gap(&files, head)?, head))
    };
    match read() {
        Ok((None, head)) => Ok(Some(head)),
        Ok((Some(gap), _)) => Err(refuse(gap)),
        Err(error) => {
            tracing::warn!(
                target: "n42::node",
                %error,
                "static files not readable before reth repairs them; the BLOCKHASH window is checked after that"
            );
            Ok(None)
        }
    }
}

/// The same check after reth opened and, if needed, repaired the datadir,
/// before the engine and the consensus start. Reads nothing more when the
/// head is the one [`check_datadir`] has passed.
pub fn check_opened_datadir<P>(provider: &P, checked: Option<u64>) -> eyre::Result<()>
where
    P: BlockHashReader + BlockNumReader,
{
    let head = provider.best_block_number()?;
    if checked == Some(head) {
        return Ok(());
    }
    match stored_window_gap(provider, head)? {
        None => Ok(()),
        Some(gap) => Err(refuse(gap)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_256_blocks_and_never_block_zero() {
        assert_eq!(blockhash_window(0).count(), 0);
        assert_eq!(blockhash_window(1), 1..=1);
        assert_eq!(blockhash_window(256), 1..=256);
        assert_eq!(blockhash_window(257), 2..=257);
        assert_eq!(blockhash_window(14_741_720).count(), 256);
    }

    #[test]
    fn a_gap_names_its_numbers() {
        let gap = |known: fn(u64) -> bool| {
            WindowGap::find(300, blockhash_window(300), |number| {
                Ok::<_, std::convert::Infallible>(known(number))
            })
            .unwrap()
        };
        assert_eq!(gap(|_| true), None);
        assert_eq!(
            gap(|number| number != 60 && number != 70),
            Some(WindowGap {
                head: 300,
                found: 254,
                needed: 256,
                lowest_missing: 60,
                highest_missing: 70,
            })
        );
    }
}
