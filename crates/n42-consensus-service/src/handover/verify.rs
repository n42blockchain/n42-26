//! The checks of a handover file for the member that is to take it.

use super::format::{BlockEntry, ChainPart, Domain, Handover, LockBlock, decode_qc};
use super::{HandoverError, Member};
use alloy_primitives::{B256, Bytes};
use n42_network::gov5_rpc::decode_block_reply;
use n42_network::{gov5_block::decode_block_rlp_for, gov5_header_view};
use n42_primitives::consensus::QuorumCertificate;

/// A file of which every statement was checked for one member.
#[derive(Clone, Debug)]
pub struct Verified {
    pub signed_up_to: u64,
    pub lock: QuorumCertificate,
    pub domain: Domain,
    pub commit: Option<Commit>,
    pub lock_block: LockBlock,
    pub blocks: Vec<BlockEntry>,
}

#[derive(Clone, Debug)]
pub struct Commit {
    pub qc: QuorumCertificate,
    pub height: Option<u64>,
}

/// A block of the file, held against its hash.
#[derive(Clone, Debug)]
pub struct HandedBlock {
    pub number: u64,
    pub hash: B256,
    pub parent: B256,
    /// Of its header.
    pub view: u64,
    pub rlp: Bytes,
}

impl Handover {
    /// Checks the file for `member`: chain, set, index and key; the lock in the domain it
    /// names; the commit, not above the lock; the blocks as one chain that ends in the
    /// lock's block and, where the file says so, begins above the commit.
    pub fn verify(&self, member: &Member) -> Result<Verified, HandoverError> {
        let file = &self.file;
        same("the chain id", file.chain_id, member.chain_id)?;
        same("the genesis hash", file.genesis_hash, member.genesis_hash)?;
        let set = member.validator_set_hash();
        same("the validator set", file.validator_set_hash, set)?;
        same("the member index", file.member_index, member.index)?;
        let key = Bytes::from(member.public_key()?.to_vec());
        same("the public key", file.public_key.clone(), key)?;

        let lock =
            decode_qc(&file.lock.qc, member.validators.len()).map_err(HandoverError::Lock)?;
        if lock.view != file.lock.view {
            let text = format!("it is of view {}, not {}", lock.view, file.lock.view);
            return Err(HandoverError::Lock(text));
        }
        let domain = member.domain_of(&lock)?;
        if domain != file.lock.domain {
            let text = format!("it is a {domain:?} one, not {:?}", file.lock.domain);
            return Err(HandoverError::Lock(text));
        }
        same("the epoch", file.epoch, member.epoch(lock.view))?;
        let commit = self.commit(member, &lock)?;
        self.chain(member, &lock, commit.as_ref())?;
        Ok(Verified {
            signed_up_to: file.signed_up_to,
            lock,
            domain,
            commit,
            lock_block: file.lock_block,
            blocks: file.blocks.clone(),
        })
    }

    fn commit(
        &self,
        member: &Member,
        lock: &QuorumCertificate,
    ) -> Result<Option<Commit>, HandoverError> {
        let Some(entry) = &self.file.commit else {
            return Ok(None);
        };
        let refuse = |reason: String| Err(HandoverError::Commit(reason));
        let qc = decode_qc(&entry.qc, member.validators.len()).map_err(HandoverError::Commit)?;
        if (qc.view, qc.block_hash) != (entry.view, entry.hash) {
            return refuse(format!("it is of view {} for {}", qc.view, qc.block_hash));
        }
        if member.domain_of(&qc)? != Domain::Commit {
            return refuse("it is no commit certificate".to_owned());
        }
        let same_block = qc.block_hash == lock.block_hash;
        if qc.view > lock.view || (qc.view == lock.view && !same_block) {
            return refuse(format!(
                "view {} does not go with the lock of view {}",
                qc.view, lock.view
            ));
        }
        if same_block != (self.file.lock_block == LockBlock::Committed) {
            return refuse(format!("lock_block is {:?}", self.file.lock_block));
        }
        Ok(Some(Commit {
            qc,
            height: entry.height,
        }))
    }

    fn chain(
        &self,
        member: &Member,
        lock: &QuorumCertificate,
        commit: Option<&Commit>,
    ) -> Result<(), HandoverError> {
        let (base, height) = match commit {
            Some(commit) => (commit.qc.block_hash, commit.height),
            None => (member.genesis_hash, Some(0)),
        };
        // Number, hash and view of the block below.
        let mut below: Option<(u64, B256, u64)> = None;
        for entry in &self.file.blocks {
            let block = self.block(member, entry)?;
            let refuse = |reason: &str| {
                Err(HandoverError::Block {
                    hash: block.hash,
                    reason: reason.to_owned(),
                })
            };
            if let Some((number, hash, view)) = below {
                if block.parent != hash || Some(block.number) != number.checked_add(1) {
                    return refuse("it is not a child of the one below");
                }
                if block.view <= view {
                    return refuse("its view is not above that of the one below");
                }
            } else {
                if height.is_some_and(|height| block.number <= height) {
                    return refuse("it is not above the commit");
                }
                let follows = block.parent == base
                    && height.is_none_or(|height| Some(block.number) == height.checked_add(1));
                if self.file.chain == ChainPart::Whole && !follows {
                    return refuse(
                        "the chain is said to be whole, and it is no child of the commit",
                    );
                }
            }
            below = Some((block.number, block.hash, block.view));
        }
        let Some((_, hash, view)) = below else {
            return Ok(());
        };
        if hash != lock.block_hash || view > lock.view {
            return Err(HandoverError::Block {
                hash,
                reason: format!("the last one has to be the lock's, {}", lock.block_hash),
            });
        }
        Ok(())
    }

    /// Reads a block of the file and holds it against its entry.
    pub fn block(&self, member: &Member, entry: &BlockEntry) -> Result<HandedBlock, HandoverError> {
        let raw = self.block_file(entry)?;
        let refuse = |reason: String| HandoverError::Block {
            hash: entry.hash,
            reason,
        };
        let rlp = decode_block_reply(&raw, member.genesis_hash)
            .map_err(|error| refuse(error.to_string()))?;
        // Also holds the transactions and the rewards against the header.
        let block = decode_block_rlp_for(&rlp, member.profile1)
            .map_err(|error| refuse(error.to_string()))?;
        if (block.header.number, block.block_hash) != (entry.number, entry.hash) {
            return Err(refuse(format!(
                "its file holds block {} {}",
                block.header.number, block.block_hash
            )));
        }
        let view = gov5_header_view(&block.header).map_err(|error| refuse(error.to_string()))?;
        Ok(HandedBlock {
            number: entry.number,
            hash: entry.hash,
            parent: block.header.parent_hash,
            view,
            rlp: rlp.into(),
        })
    }
}

fn same<T: PartialEq + std::fmt::Display>(
    field: &'static str,
    there: T,
    here: T,
) -> Result<(), HandoverError> {
    if there == here {
        return Ok(());
    }
    Err(HandoverError::Foreign {
        field,
        there: there.to_string(),
        here: here.to_string(),
    })
}

impl Verified {
    /// The lowest vote floor that covers the file: above the tenure of the highest view the key
    /// signed in, and of the lock's.
    pub fn least_floor(&self, member: &Member) -> u64 {
        member.view_after_tc(self.signed_up_to.max(self.lock.view))
    }

    /// The operator's floor has to be at least the view after a timeout of the highest view
    /// signed, and of the lock's.
    pub fn check_floor(&self, member: &Member, floor: u64) -> Result<(), HandoverError> {
        for (view, what) in [
            (self.signed_up_to, "the highest view the key signed in"),
            (self.lock.view, "the lock's"),
        ] {
            let least = member.view_after_tc(view);
            if floor < least {
                return Err(HandoverError::FloorTooLow {
                    floor,
                    least,
                    view,
                    what,
                });
            }
        }
        Ok(())
    }
}
