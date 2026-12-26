//! What reth's datadir says about the blocks a QMDB store could start on, read before
//! reth opens it: its database can be open only once in a process.

use crate::qmdb_state_root::{BASE_MARGIN, QmdbBase};
use alloy_primitives::{B256, BlockNumber};
use n42_tx_types::N42Primitives;
use reth_db::{mdbx::DatabaseArguments, open_db_read_only};
use reth_db_api::{Database, tables, transaction::DbTx};
use reth_provider::{BlockHashReader, HeaderProvider, providers::StaticFileProvider};
use reth_stages_types::StageId;
use std::{collections::HashMap, path::Path};

/// The stored chain at the blocks that were asked for.
#[derive(Debug, Default)]
pub struct StoredChain {
    pub head: BlockNumber,
    pub finalized: Option<BlockNumber>,
    /// The hash at a height, and the state root the next header carries: the one after
    /// the block, because this chain's headers name their parent's result.
    pub blocks: HashMap<BlockNumber, (B256, B256)>,
}

impl StoredChain {
    /// Reads the datadir as it lies on disk. After a crash that can fail until reth has
    /// repaired it.
    pub fn read(
        db: &Path,
        db_args: DatabaseArguments,
        static_files: &Path,
        numbers: impl IntoIterator<Item = BlockNumber>,
    ) -> eyre::Result<Self> {
        let db = open_db_read_only(db, db_args)?;
        let tx = db.tx()?;
        let finish = tx.get::<tables::StageCheckpoints>(StageId::Finish.to_string())?;
        let mut chain = Self {
            head: finish.map_or(0, |checkpoint| checkpoint.block_number),
            finalized: tx.get::<tables::ChainState>(tables::ChainStateKey::LastFinalizedBlock)?,
            blocks: HashMap::new(),
        };
        let files = StaticFileProvider::<N42Primitives>::read_only(static_files)?;
        for number in numbers.into_iter().filter(|number| *number < chain.head) {
            if let (Some(hash), Some(next)) = (
                files.block_hash(number)?,
                files.header_by_number(number + 1)?,
            ) {
                chain.blocks.insert(number, (hash, next.state_root));
            }
        }
        Ok(chain)
    }

    /// Whether `base` is a block of this chain far enough below its head, with the root
    /// it names. If the committed head is not known to descend from it, the block has to
    /// be as far below the finalized one.
    pub fn carries(&self, base: &QmdbBase, committed: bool) -> Result<(), String> {
        let number = base.identity.block_number;
        match self.blocks.get(&number) {
            None => {
                return Err(format!(
                    "reth, whose head is {}, does not hold it",
                    self.head
                ));
            }
            Some((hash, _)) if *hash != base.hash => {
                return Err(format!("reth's block there is {hash}"));
            }
            Some((_, root)) if *root != base.root => {
                return Err(format!(
                    "it names root {}, the next header {root}",
                    base.root
                ));
            }
            Some(_) => {}
        }
        let lowest = number.saturating_add(BASE_MARGIN);
        if self.head < lowest {
            return Err(format!("reth's head {} is below {lowest}", self.head));
        }
        if !committed && self.finalized.is_none_or(|finalized| finalized < lowest) {
            return Err(format!(
                "the committed head is not in the log, and the finalized block {:?} is below {lowest}",
                self.finalized
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qmdb_state_root::QmdbBaseIdentity;

    #[test]
    fn a_base_is_a_block_of_the_chain_with_the_next_headers_root_well_below_the_head() {
        let (hash, root) = (B256::repeat_byte(1), B256::repeat_byte(2));
        let base = |block_number, hash, root| QmdbBase {
            identity: QmdbBaseIdentity {
                chain_id: 1,
                genesis_hash: B256::ZERO,
                block_number,
            },
            hash,
            root,
        };
        let good = base(100, hash, root);
        let chain = |head, finalized| StoredChain {
            head,
            finalized,
            blocks: HashMap::from([(100, (hash, root))]),
        };
        let enough = 100 + BASE_MARGIN;
        chain(enough, None).carries(&good, true).unwrap();
        chain(enough, Some(enough)).carries(&good, false).unwrap();
        let refused = |chain: StoredChain, base, committed, why: &str| {
            let said = chain.carries(&base, committed).unwrap_err();
            assert!(said.contains(why), "{said}");
        };
        refused(chain(enough - 1, None), good, true, "head");
        refused(chain(enough, None), good, false, "finalized");
        refused(chain(enough, Some(enough - 1)), good, false, "finalized");
        refused(
            chain(enough, None),
            base(101, hash, root),
            true,
            "does not hold",
        );
        refused(
            chain(enough, None),
            base(100, root, root),
            true,
            "block there",
        );
        refused(
            chain(enough, None),
            base(100, hash, hash),
            true,
            "next header",
        );
    }
}
