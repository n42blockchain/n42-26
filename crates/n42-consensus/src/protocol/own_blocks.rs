//! The blocks that this process signed for, by view and kind. A message of the own key for
//! another one is a double signature. In memory only: the vote log says after a restart
//! which views were signed in, not for what.

use std::collections::BTreeMap;
use std::sync::Mutex;

use alloy_primitives::B256;
use n42_primitives::consensus::{ConsensusMessage, ViewNumber};

/// How many are kept, the highest views.
const KEPT: usize = 4096;

/// A signature for a block. A Timeout and a NewView name none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OwnKind {
    Proposal,
    Vote,
    CommitVote,
}

impl OwnKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proposal => "proposal",
            Self::Vote => "vote",
            Self::CommitVote => "commit_vote",
        }
    }
}

/// A signature of this key for a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnSigned {
    pub view: ViewNumber,
    pub kind: OwnKind,
    pub block: B256,
    pub signature: n42_primitives::BlsSignature,
}

impl OwnSigned {
    /// What `msg` signs for, and by the claim of whom.
    pub fn of(msg: &ConsensusMessage) -> Option<(u32, Self)> {
        let (signer, view, kind, block, signature) = match msg {
            ConsensusMessage::Proposal(p) => (
                p.proposer,
                p.view,
                OwnKind::Proposal,
                p.block_hash,
                &p.signature,
            ),
            ConsensusMessage::Vote(v) => {
                (v.voter, v.view, OwnKind::Vote, v.block_hash, &v.signature)
            }
            ConsensusMessage::CommitVote(v) => (
                v.voter,
                v.view,
                OwnKind::CommitVote,
                v.block_hash,
                &v.signature,
            ),
            _ => return None,
        };
        let signature = signature.clone();
        Some((
            signer,
            Self {
                view,
                kind,
                block,
                signature,
            },
        ))
    }
}

/// Written by the engine before a signature leaves; the network reads it.
#[derive(Debug, Default)]
pub struct OwnBlocks(Mutex<BTreeMap<(ViewNumber, OwnKind), B256>>);

impl OwnBlocks {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(ViewNumber, OwnKind), B256>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The first one of a view and kind stays.
    pub fn note(&self, view: ViewNumber, kind: OwnKind, block: B256) {
        let mut blocks = self.lock();
        blocks.entry((view, kind)).or_insert(block);
        if blocks.len() > KEPT {
            blocks.pop_first();
        }
    }

    /// The block that this key signed for here, if `block` is another one.
    pub fn other_than(&self, view: ViewNumber, kind: OwnKind, block: B256) -> Option<B256> {
        self.lock()
            .get(&(view, kind))
            .copied()
            .filter(|own| *own != block)
    }
}

/// Why this member signs nothing any more until people have looked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnKeyHalt {
    /// The key was heard elsewhere after a return, and not for the first time here.
    SecondSigner {
        /// The view of the message; the vote log says that a commit above it is needed.
        view: ViewNumber,
        count: u32,
        /// That is on the disk.
        written: bool,
    },
    /// Two blocks for one view and kind.
    DoubleSignature { own: B256, heard: Box<OwnSigned> },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_block_of_a_view_and_kind_stays_and_the_highest_views_are_kept() {
        let blocks = OwnBlocks::default();
        let (a, b) = (B256::repeat_byte(1), B256::repeat_byte(2));
        blocks.note(5, OwnKind::Vote, a);
        blocks.note(5, OwnKind::Vote, b);
        assert_eq!(blocks.other_than(5, OwnKind::Vote, b), Some(a));
        assert_eq!(blocks.other_than(5, OwnKind::Vote, a), None);
        assert_eq!(blocks.other_than(5, OwnKind::CommitVote, b), None);
        assert_eq!(blocks.other_than(6, OwnKind::Vote, b), None);
        for view in 6..6 + KEPT as u64 {
            blocks.note(view, OwnKind::Vote, a);
        }
        assert_eq!(blocks.lock().len(), KEPT);
        assert_eq!(blocks.other_than(5, OwnKind::Vote, b), None);
    }
}
