//! devlog-283: the committed-head vote rule. Every vote and proposal must
//! extend the committed head C, the block named by the node's own
//! QC-backed marker (`committed_head.bin`).
//!
//! This module holds the verdict, a pure function over a read-only view of
//! the chain, and the resolver trait the engine consults. The orchestrator
//! implements the resolver over the marker and reth headers; the engine
//! stays free of I/O of its own.

use alloy_primitives::B256;

/// The marker as the resolver sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marker {
    /// No verified commit exists and the node knows no block above height 1:
    /// only a first block (height 1, on genesis) may be voted or proposed.
    /// Anything higher waits for a verified C (second review, finding 1: a
    /// node rebuilt from an empty datadir must not vote on a synced chain
    /// before it has one).
    Genesis,
    /// C: the committed block and its view. Its height comes from its
    /// header (the marker file does not store it).
    Committed { hash: B256, view: u64 },
    /// Missing on a chain with blocks, unreadable, or its CommitQC does not
    /// verify against its epoch's set: every gated vote waits.
    Unavailable,
    /// A verified commit did not extend C: divergence evidence. Every gated
    /// vote and proposal is refused. The resolver records it in a persistent
    /// flag beside the marker (the marker keeps C); a start that finds the
    /// flag comes up in this state until an operator removes the flag.
    Diverged { head: B256, commit: B256 },
}

/// A block's header as far as the verdict needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub parent: B256,
    pub height: u64,
}

/// Read-only chain lookups for the verdict.
pub trait ChainView {
    /// The parent and height of a block the node knows (stored, imported
    /// or checked); `None` when the node does not know the block.
    fn link(&self, block: B256) -> Option<Link>;
}

/// Why a vote is refused for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refuse {
    /// The block is at or below C's height and is not an ancestor of C.
    NotAncestorOfHead,
    /// The walk from the block down to C's height reached another block.
    ConflictsWithHead,
    /// A verified commit conflicted with C; voting is halted.
    Diverged,
}

/// Why a vote waits (re-checked on import, header, check and marker
/// events; never released by a timer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    MarkerUnavailable,
    /// C's own header is not known yet (the marker may be ahead of the
    /// executed chain after a crash).
    HeadUnknown,
    /// A link on the walk from the block down to C's height is missing.
    MissingLink,
    /// The walk is longer than the bound.
    WalkTooLong,
    /// Marker [`Marker::Genesis`] and the block is above height 1: no
    /// verified commit yet.
    NoCommitYet,
    /// A verified commit whose relation to C is not decided yet (its block's
    /// links have not reached this node) is pending: votes and proposals wait
    /// until it is decided (12-17 ruling).
    PendingCommit,
}

/// The verdict for one block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Refuse(Refuse),
    Wait(Wait),
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::Allow => "allow",
            Verdict::Refuse(Refuse::NotAncestorOfHead) => "not_ancestor_of_head",
            Verdict::Refuse(Refuse::ConflictsWithHead) => "conflicts_with_head",
            Verdict::Refuse(Refuse::Diverged) => "diverged",
            Verdict::Wait(Wait::MarkerUnavailable) => "marker_unavailable",
            Verdict::Wait(Wait::HeadUnknown) => "head_unknown",
            Verdict::Wait(Wait::MissingLink) => "missing_link",
            Verdict::Wait(Wait::WalkTooLong) => "walk_too_long",
            Verdict::Wait(Wait::NoCommitYet) => "no_commit_yet",
            Verdict::Wait(Wait::PendingCommit) => "pending_commit",
        }
    }
}

/// The verdict for `block`, whose parent the caller may already know
/// (`parent`: a proposal names it before the block is stored).
///
/// - allow: `block` is C; or it is at or below C's height and an ancestor
///   of C; or it is above and its ancestor at C's height is C.
/// - refuse: at or below C's height and not an ancestor of C; or the walk
///   reaches another block at C's height.
/// - wait: everything else that cannot be decided (see [`Wait`]).
///
/// devlog-283 point 5 asked for "canonical at its height" below C. The
/// ancestry of C is that chain by definition and needs only parent links: a
/// Profile-1 hash is not reth's hash, so reth's canonical index cannot be
/// asked by height.
pub fn verdict(
    marker: Marker,
    chain: &dyn ChainView,
    block: B256,
    parent: Option<B256>,
    max_walk: u64,
) -> Verdict {
    let head = match marker {
        Marker::Genesis => return genesis_verdict(chain, block, parent),
        Marker::Unavailable => return Verdict::Wait(Wait::MarkerUnavailable),
        Marker::Diverged { .. } => return Verdict::Refuse(Refuse::Diverged),
        Marker::Committed { hash, .. } => hash,
    };
    if block == head {
        return Verdict::Allow;
    }
    let Some(head_height) = chain.link(head).map(|link| link.height) else {
        return Verdict::Wait(Wait::HeadUnknown);
    };
    // The block's own link: from the chain, or from the parent the caller
    // knows (its height is then the parent's plus one).
    let link = match chain.link(block) {
        Some(link) => link,
        None => {
            let Some(parent) = parent else {
                return Verdict::Wait(Wait::MissingLink);
            };
            if parent == head {
                return Verdict::Allow;
            }
            let Some(parent_link) = chain.link(parent) else {
                return Verdict::Wait(Wait::MissingLink);
            };
            Link {
                parent,
                height: parent_link.height + 1,
            }
        }
    };
    if link.height <= head_height {
        // At or below C: allowed only as C's ancestor.
        return match ancestor_at(chain, head, head_height, link.height, max_walk) {
            Ok(ancestor) if ancestor == block => Verdict::Allow,
            Ok(_) => Verdict::Refuse(Refuse::NotAncestorOfHead),
            Err(wait) => Verdict::Wait(wait),
        };
    }
    // Above C: the block's ancestor at C's height must be C.
    match ancestor_at(chain, link.parent, link.height - 1, head_height, max_walk) {
        Ok(ancestor) if ancestor == head => Verdict::Allow,
        Ok(_) => Verdict::Refuse(Refuse::ConflictsWithHead),
        Err(wait) => Verdict::Wait(wait),
    }
}

/// The verdict for a block not built yet on `parent` (a leader's next
/// proposal): allowed only when the new block would extend C.
pub fn child_verdict(
    marker: Marker,
    chain: &dyn ChainView,
    parent: B256,
    max_walk: u64,
) -> Verdict {
    let head = match marker {
        Marker::Genesis => {
            // The child is a first block only on genesis (the genesis lock
            // names B256::ZERO; a stored genesis header is at height 0).
            return match parent_height(chain, parent) {
                Some(0) => Verdict::Allow,
                Some(_) => Verdict::Wait(Wait::NoCommitYet),
                None => Verdict::Wait(Wait::MissingLink),
            };
        }
        Marker::Unavailable => return Verdict::Wait(Wait::MarkerUnavailable),
        Marker::Diverged { .. } => return Verdict::Refuse(Refuse::Diverged),
        Marker::Committed { hash, .. } => hash,
    };
    if parent == head {
        return Verdict::Allow;
    }
    let Some(head_height) = chain.link(head).map(|link| link.height) else {
        return Verdict::Wait(Wait::HeadUnknown);
    };
    let Some(parent_link) = chain.link(parent) else {
        return Verdict::Wait(Wait::MissingLink);
    };
    if parent_link.height < head_height {
        // The child would sit at or below C's height and is not C's
        // ancestor (it does not exist yet).
        return Verdict::Refuse(Refuse::NotAncestorOfHead);
    }
    match ancestor_at(chain, parent, parent_link.height, head_height, max_walk) {
        Ok(ancestor) if ancestor == head => Verdict::Allow,
        Ok(_) => Verdict::Refuse(Refuse::ConflictsWithHead),
        Err(wait) => Verdict::Wait(wait),
    }
}

/// The height of a parent: 0 for the genesis lock's `B256::ZERO`.
fn parent_height(chain: &dyn ChainView, parent: B256) -> Option<u64> {
    if parent == B256::ZERO {
        return Some(0);
    }
    chain.link(parent).map(|link| link.height)
}

/// Marker [`Marker::Genesis`]: only a first block (height 1) is allowed.
fn genesis_verdict(chain: &dyn ChainView, block: B256, parent: Option<B256>) -> Verdict {
    let height = match chain.link(block) {
        Some(link) => Some(link.height),
        None => parent.and_then(|parent| parent_height(chain, parent).map(|h| h + 1)),
    };
    match height {
        Some(1) => Verdict::Allow,
        Some(_) => Verdict::Wait(Wait::NoCommitYet),
        None => Verdict::Wait(Wait::MissingLink),
    }
}

/// The ancestor at `target` of `block` (at `height >= target`), walking
/// parent links.
fn ancestor_at(
    chain: &dyn ChainView,
    mut block: B256,
    mut height: u64,
    target: u64,
    max_walk: u64,
) -> Result<B256, Wait> {
    if height - target > max_walk {
        return Err(Wait::WalkTooLong);
    }
    while height > target {
        let link = chain.link(block).ok_or(Wait::MissingLink)?;
        if link.height != height {
            // A header whose height disagrees with its child's is not a link
            // the walk can trust: wait rather than guess.
            return Err(Wait::MissingLink);
        }
        block = link.parent;
        height -= 1;
    }
    Ok(block)
}

/// What the engine consults at every gated vote and proposal site.
pub trait CommittedHeadResolver: Send + Sync + std::fmt::Debug {
    /// The verdict for voting on `block` (its parent when the caller knows
    /// it and the block may not be stored yet).
    fn verdict(&self, block: B256, parent: Option<B256>) -> Verdict;
    /// The verdict for proposing a new block on `parent`.
    fn child_verdict(&self, parent: B256) -> Verdict;
    /// Asked before the marker is written for a verified commit: whether the
    /// commit extends C (design point 3). On [`CommitAdmission::Conflict`]
    /// the marker is not written (C stays) and the resolver has recorded the
    /// divergence.
    fn admit_commit(&self, _qc: &n42_primitives::consensus::QuorumCertificate) -> CommitAdmission {
        CommitAdmission::Extends
    }
    /// After [`CommitAdmission::Conflict`]: whether the divergence is recorded
    /// on disk, so that a restart signs nothing. A failed record is tried
    /// again. The engine keeps the conflicting CommitQC out of the durable
    /// lock while this is `false`.
    fn divergence_durable(&self) -> bool {
        false
    }
    /// Whether two conflicting commits are proven here ([`Marker::Diverged`]),
    /// also by an earlier run whose flag the start found.
    fn diverged(&self) -> bool {
        false
    }
    /// C moved to a block this node committed (after the marker write).
    fn advance(&self, _hash: B256, _view: u64) {}
    /// Decides the pending commits again from the links known now. Returns,
    /// lowest view first, the pending commits that now extend C: the engine
    /// writes the marker for each (through [`Self::admit_commit`] again). A
    /// pending commit that now conflicts records the divergence here.
    fn redecide_pending(&self) -> Vec<n42_primitives::consensus::QuorumCertificate> {
        Vec::new()
    }
    /// How many verified commits are pending (undecided relation to C).
    fn pending_commits(&self) -> usize {
        0
    }
    /// C's view, when C is a committed block (the engine never writes the
    /// marker file at or below it: a start may place C above the file).
    fn committed_view(&self) -> Option<u64> {
        None
    }
    /// A block became known (imported or checked): a [`Marker::Genesis`] or
    /// [`Marker::Unavailable`] resolver may find a verified C on the walk
    /// down from it.
    fn note_block(&self, _hash: B256) {}
}

/// The resolver's answer before a verified commit becomes C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitAdmission {
    /// The commit extends C (or there is no C yet): write the marker.
    Extends,
    /// The links to decide it are missing (the normal case right after a
    /// restart: the CommitQC arrives before its block). The commit is held
    /// pending: the marker is NOT written and C does not move; votes and
    /// proposals wait until [`CommittedHeadResolver::redecide_pending`]
    /// decides it (12-17 ruling, replacing "taken when undecidable").
    Pending,
    /// The commit is consistent with C but does not move it up (C itself,
    /// or an ancestor of C certified again at a later view): nothing is
    /// written; C never moves to a lower height.
    Settled,
    /// The commit conflicts with C: divergence. The marker is not written.
    Conflict,
}

/// The resolver of an engine with no committed-head rule (tests, and
/// profiles that have not enabled it): always allow.
#[derive(Debug, Default)]
pub struct AllowAll;

impl CommittedHeadResolver for AllowAll {
    fn verdict(&self, _block: B256, _parent: Option<B256>) -> Verdict {
        Verdict::Allow
    }
    fn child_verdict(&self, _parent: B256) -> Verdict {
        Verdict::Allow
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Blocks `b(n)`: a canonical chain 0..=20 and a fork `f(n)` off height 9.
    fn b(n: u64) -> B256 {
        B256::with_last_byte(n as u8)
    }
    fn f(n: u64) -> B256 {
        B256::left_padding_from(&[0xF0, n as u8])
    }

    #[derive(Default)]
    struct Chain {
        links: HashMap<B256, Link>,
    }

    impl ChainView for Chain {
        fn link(&self, block: B256) -> Option<Link> {
            self.links.get(&block).copied()
        }
    }

    fn sample() -> Chain {
        let mut chain = Chain::default();
        for n in 1..=20 {
            chain.links.insert(
                b(n),
                Link {
                    parent: b(n - 1),
                    height: n,
                },
            );
        }
        chain.links.insert(
            f(10),
            Link {
                parent: b(9),
                height: 10,
            },
        );
        for n in 11..=14 {
            chain.links.insert(
                f(n),
                Link {
                    parent: f(n - 1),
                    height: n,
                },
            );
        }
        chain
    }

    fn at(n: u64) -> Marker {
        Marker::Committed {
            hash: b(n),
            view: n,
        }
    }

    /// Genesis (no verified commit yet) allows a first block only; anything
    /// higher waits for a verified C (second review, finding 1). An
    /// unavailable marker waits; a diverged one refuses everything.
    #[test]
    fn genesis_allows_a_first_block_only_and_an_unavailable_marker_waits() {
        let chain = sample();
        assert_eq!(
            verdict(Marker::Genesis, &chain, b(1), None, 64),
            Verdict::Allow
        );
        assert_eq!(
            verdict(
                Marker::Genesis,
                &chain,
                B256::repeat_byte(0x77),
                Some(B256::ZERO),
                64
            ),
            Verdict::Allow,
            "a first block on the genesis lock"
        );
        assert_eq!(
            verdict(Marker::Genesis, &chain, f(12), None, 64),
            Verdict::Wait(Wait::NoCommitYet)
        );
        assert_eq!(
            verdict(
                Marker::Genesis,
                &chain,
                B256::repeat_byte(0x77),
                Some(b(5)),
                64
            ),
            Verdict::Wait(Wait::NoCommitYet)
        );
        assert_eq!(
            verdict(Marker::Genesis, &chain, B256::repeat_byte(0x77), None, 64),
            Verdict::Wait(Wait::MissingLink)
        );
        assert_eq!(
            child_verdict(Marker::Genesis, &chain, B256::ZERO, 64),
            Verdict::Allow
        );
        assert_eq!(
            child_verdict(Marker::Genesis, &chain, b(1), 64),
            Verdict::Wait(Wait::NoCommitYet)
        );
        let diverged = Marker::Diverged {
            head: b(12),
            commit: f(12),
        };
        assert_eq!(
            verdict(diverged, &chain, b(13), None, 64),
            Verdict::Refuse(Refuse::Diverged)
        );
        assert_eq!(
            child_verdict(diverged, &chain, b(12), 64),
            Verdict::Refuse(Refuse::Diverged)
        );
        assert_eq!(
            verdict(Marker::Unavailable, &chain, b(12), None, 64),
            Verdict::Wait(Wait::MarkerUnavailable)
        );
    }

    #[test]
    fn descendants_of_the_head_are_allowed_and_a_fork_is_refused() {
        let chain = sample();
        assert_eq!(verdict(at(10), &chain, b(10), None, 64), Verdict::Allow);
        assert_eq!(verdict(at(10), &chain, b(15), None, 64), Verdict::Allow);
        assert_eq!(
            verdict(at(10), &chain, f(13), None, 64),
            Verdict::Refuse(Refuse::ConflictsWithHead)
        );
        // The R2 shape: a sibling of C proposed (its parent is C's parent).
        assert_eq!(
            verdict(at(10), &chain, f(10), None, 64),
            Verdict::Refuse(Refuse::NotAncestorOfHead)
        );
    }

    #[test]
    fn at_or_below_the_head_only_an_ancestor_of_the_head_is_allowed() {
        let chain = sample();
        assert_eq!(verdict(at(12), &chain, b(7), None, 64), Verdict::Allow);
        assert_eq!(
            verdict(at(12), &chain, f(11), None, 64),
            Verdict::Refuse(Refuse::NotAncestorOfHead)
        );
        let mut gap = sample();
        gap.links.remove(&b(10));
        assert_eq!(
            verdict(at(12), &gap, b(7), None, 64),
            Verdict::Wait(Wait::MissingLink)
        );
        assert_eq!(
            verdict(at(12), &sample(), b(7), None, 4),
            Verdict::Wait(Wait::WalkTooLong)
        );
    }

    #[test]
    fn a_new_proposal_is_placed_by_its_parent() {
        let chain = sample();
        let new = B256::repeat_byte(0xAB);
        assert_eq!(
            verdict(at(20), &chain, new, Some(b(20)), 64),
            Verdict::Allow
        );
        assert_eq!(
            verdict(at(18), &chain, new, Some(b(20)), 64),
            Verdict::Allow
        );
        assert_eq!(
            verdict(at(12), &chain, new, Some(f(14)), 64),
            Verdict::Refuse(Refuse::ConflictsWithHead)
        );
        assert_eq!(
            verdict(at(12), &chain, new, Some(B256::repeat_byte(0xCD)), 64),
            Verdict::Wait(Wait::MissingLink)
        );
        assert_eq!(
            verdict(at(12), &chain, new, None, 64),
            Verdict::Wait(Wait::MissingLink)
        );
    }

    #[test]
    fn missing_links_unknown_heads_and_long_walks_wait() {
        let mut chain = sample();
        chain.links.remove(&b(16));
        assert_eq!(
            verdict(at(12), &chain, b(19), None, 64),
            Verdict::Wait(Wait::MissingLink)
        );
        let chain = sample();
        // The marker is ahead of the executed chain: C's header is unknown.
        let ahead = Marker::Committed {
            hash: B256::repeat_byte(0x77),
            view: 30,
        };
        assert_eq!(
            verdict(ahead, &chain, b(20), None, 64),
            Verdict::Wait(Wait::HeadUnknown)
        );
        assert_eq!(
            verdict(at(2), &chain, b(20), None, 5),
            Verdict::Wait(Wait::WalkTooLong)
        );
        assert_eq!(verdict(at(2), &chain, b(20), None, 17), Verdict::Allow);
    }

    #[test]
    fn a_link_whose_height_disagrees_waits() {
        let mut chain = sample();
        chain.links.insert(
            b(15),
            Link {
                parent: b(14),
                height: 99,
            },
        );
        assert_eq!(
            verdict(at(12), &chain, b(17), None, 64),
            Verdict::Wait(Wait::MissingLink)
        );
    }

    #[test]
    fn a_new_block_must_extend_the_head() {
        let chain = sample();
        assert_eq!(child_verdict(at(12), &chain, b(12), 64), Verdict::Allow);
        assert_eq!(child_verdict(at(12), &chain, b(20), 64), Verdict::Allow);
        // The R2 shape: a leader building on C's parent proposes a sibling.
        assert_eq!(
            child_verdict(at(12), &chain, b(11), 64),
            Verdict::Refuse(Refuse::NotAncestorOfHead)
        );
        assert_eq!(
            child_verdict(at(12), &chain, f(14), 64),
            Verdict::Refuse(Refuse::ConflictsWithHead)
        );
        assert_eq!(
            child_verdict(at(12), &chain, B256::repeat_byte(0x99), 64),
            Verdict::Wait(Wait::MissingLink)
        );
        assert_eq!(
            child_verdict(Marker::Genesis, &chain, f(14), 64),
            Verdict::Wait(Wait::NoCommitYet)
        );
        assert_eq!(
            child_verdict(Marker::Unavailable, &chain, b(12), 64),
            Verdict::Wait(Wait::MarkerUnavailable)
        );
    }
}
