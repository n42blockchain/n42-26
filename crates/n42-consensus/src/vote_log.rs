//! Persistent vote log: durable last-voted-view storage.
//!
//! HotStuff-2 safety requires that a validator never votes twice in the same
//! view. The in-memory `RoundState::last_voted_view` enforces this within one
//! process lifetime, but a crash before the snapshot is written would let a
//! recovered node re-vote in the view it had already advanced into. The
//! `VoteLogWriter` trait lets the `ConsensusEngine` request a synchronous
//! durable record of the last R1 and R2 vote views immediately *before*
//! signing, and of the last view it sent a Timeout in (E7a) before the
//! Timeout is broadcast. The orchestrator owns the file handle so the engine itself stays
//! pure / event-driven and unit tests can plug a `NoopVoteLog`.
//!
//! See `Plan #1` in `~/.claude/plans/atomic-dreaming-hare.md`.

use crate::error::{ConsensusError, ConsensusResult};
use crate::protocol::view_entry::EntryCertificate;
use alloy_primitives::B256;
use n42_primitives::consensus::QuorumCertificate;

/// Outcome of [`VoteLogWriter::ensure_block_durable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockDurability {
    /// The block and every ancestor above the execution layer's persisted
    /// head are durable on this node: the R2 vote may be signed.
    Durable,
    /// This node does not yet hold the data of `missing` (the block or one of
    /// its unpersisted ancestors). The R2 vote must wait; the engine holds it
    /// and retries on `ConsensusEvent::BlockDataStaged` or an import.
    Unavailable { missing: B256 },
}

/// What is written about messages of this member's own key that came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnViewRecord {
    /// The highest view of one.
    pub view: u64,
    /// How often this key was heard elsewhere.
    pub count: u32,
    /// The member signed until one came that it had not signed.
    pub signed_elsewhere: bool,
}

/// A sink that durably records the highest R1 and R2 views this validator has
/// signed. Implementations must `fsync` (or equivalent) before returning
/// `Ok(())`; on `Err`, the engine aborts the corresponding vote.
pub trait VoteLogWriter: Send + Sync + std::fmt::Debug {
    /// Record `view` as the latest signed R1 vote view. MUST `fsync` before
    /// returning so a power loss after this call cannot lose the record.
    fn record_vote(&self, view: u64) -> ConsensusResult<()>;

    /// Record `view` as the latest signed R2 CommitVote view. MUST `fsync`
    /// before returning.
    fn record_commit_vote(&self, view: u64) -> ConsensusResult<()>;

    /// E7a: record `view` as the highest view this validator has signed a
    /// Timeout in. After a Timeout(v) the node casts no Round-1 vote and no
    /// CommitVote in v, and a restart must keep that rule, so the record is
    /// journalled like a vote. MUST `fsync` before returning; on `Err` the
    /// engine does not broadcast the Timeout.
    fn record_timeout(&self, view: u64) -> ConsensusResult<()>;

    /// Liveness: durably record the pacemaker back-off count `count` as of
    /// the timer expiry in `view`, before that view's Timeout watermark is
    /// written ([`Self::record_timeout`]) and the Timeout is signed. Called
    /// once per counted expiry (not on repeats, not on an AM42 announce,
    /// which does not count). No safety rule reads it. MUST `fsync` before
    /// returning; on `Err` the engine does not broadcast the Timeout.
    fn record_timeout_count(&self, _view: u64, _count: u32) -> ConsensusResult<()> {
        Ok(())
    }

    /// AM43: record the vote floor of a node that started without its
    /// journal: the operator's floor, or [`VOTE_FLOOR_UNKNOWN`] when there is
    /// no floor source and the node abstains. MUST `fsync` before returning;
    /// it is written before any message the node signs.
    fn record_vote_floor(&self, view: u64) -> ConsensusResult<()>;

    /// The vote record is lost: from now on this member waits, and no floor of it lies
    /// below `least`. MUST `fsync` before returning. No vote, commit vote or Timeout is
    /// recorded until [`Self::end_wait`] or a floor.
    fn begin_wait(&self, _least: u64) -> ConsensusResult<()> {
        self.record_vote_floor(VOTE_FLOOR_UNKNOWN)
    }

    /// A round of reports gave `floor`, and the member goes on waiting. After a restart
    /// no floor may lie below it, and no commit ends the wait by it. MUST `fsync` before
    /// returning; on `Err` the engine does not take the floor.
    fn raise_least_floor(&self, _floor: u64) -> ConsensusResult<()> {
        Ok(())
    }

    /// [`Self::raise_least_floor`] for a floor that a round of view reports gave.
    fn collected_floor(&self, floor: u64) -> ConsensusResult<()> {
        self.raise_least_floor(floor)
    }

    /// A message of this key came back: the wait ends only with a commit above its view,
    /// after a restart too. A member that signed waits from this write on. MUST `fsync`
    /// before returning.
    fn raise_own_view(&self, _own: &OwnViewRecord) -> ConsensusResult<()> {
        Ok(())
    }

    /// A message was lost that may have shown one of this key above a message of its own
    /// that is known: the given floor counts no more, after a restart neither. MUST
    /// `fsync` before returning.
    fn bar_given_floor(&self) -> ConsensusResult<()> {
        Ok(())
    }

    /// The wait ends with `commit`, which is the durable lock, and `floor`. MUST `fsync`
    /// before returning; on `Err` the member goes on waiting.
    fn end_wait(&self, floor: u64, _commit: &QuorumCertificate) -> ConsensusResult<()> {
        self.record_vote_floor(floor)
    }

    /// Durably record the lock held when an R2 CommitVote is about to be
    /// signed. The vote log alone only stops re-signing a view: a validator
    /// that lost its lock could still vote for a conflicting proposal in a
    /// later view after CommitVotes it already cast helped commit a block.
    fn record_lock(&self, _qc: &QuorumCertificate) -> ConsensusResult<()> {
        Ok(())
    }

    /// devlog-283: durably record `qc`, a verified CommitQC this node just
    /// committed, as the committed-head marker C (`committed_head.bin`).
    /// Called by the engine's commit step only, with a view above the last
    /// marker it wrote. MUST `fsync` (file and directory) before returning;
    /// on `Err` the engine stops voting and proposing for good (fail-closed:
    /// it never continues on the old marker).
    fn record_committed_head(&self, _qc: &QuorumCertificate) -> ConsensusResult<()> {
        Ok(())
    }

    /// [`Self::record_lock`] with the AM50 1b lock extension (`None`: the
    /// plain record, byte for byte as before; always `None` off native).
    /// The default writes the plain record.
    fn record_lock_ext(
        &self,
        qc: &QuorumCertificate,
        _ext: Option<&DurableLockExt>,
    ) -> ConsensusResult<()> {
        self.record_lock(qc)
    }

    /// AM35: make the block an R2 vote is about to certify durable on this
    /// node before the vote is signed. Called on every R2 path (follower
    /// commit vote and leader self-vote) immediately before
    /// [`Self::record_lock`].
    ///
    /// A whole-set power loss after the R2 votes but before any execution
    /// layer persisted the block would otherwise leave a durable lock on a
    /// block no member can produce, and the chain halts for good. On `Ok
    /// (Durable)` the block and every ancestor above the execution layer's
    /// persisted head are durable (persisted by the EL, or in a synced block
    /// journal that is re-imported on restart). On `Err` the engine aborts
    /// the vote.
    fn ensure_block_durable(
        &self,
        _view: u64,
        _block_hash: B256,
    ) -> ConsensusResult<BlockDurability> {
        Ok(BlockDurability::Durable)
    }

    /// Whether `block_hash` and its ancestors are durable on this node now;
    /// writes nothing (ruling 52 (a)).
    fn block_is_durable(&self, _block_hash: B256) -> bool {
        true
    }

    /// Whether the execution layer has persisted `block_hash`, so has executed it or was
    /// filled with its state.
    fn block_is_persisted(&self, _block_hash: B256) -> bool {
        false
    }

    /// Whether this node signs nothing more, records on disk or not: it is about to end.
    /// Once true it stays true.
    fn signing_closed(&self) -> bool {
        false
    }

    /// Whether a readable committed-head marker is on disk. A restart then
    /// takes its C from the marker and holds every vote until a higher commit
    /// is decided against it; without one the highest verified commit it
    /// finds (the durable lock included) becomes C.
    fn has_committed_head(&self) -> bool {
        false
    }

    /// Whether there is no committed-head marker file, or one of a view below `view`. One
    /// that cannot be read is there.
    fn lacks_committed_head(&self, _view: u64) -> bool {
        false
    }

    /// The committed-head marker on disk, `None` without one; `Err` when it is there and
    /// cannot be read. The certificate is not checked.
    fn committed_head(&self) -> ConsensusResult<Option<QuorumCertificate>> {
        Ok(None)
    }

    /// v1.4 entry record: durably record the certificate the node entered
    /// its view by (`view_entry.bin`). The engine calls it before the first
    /// signature in a view and before that view's vote-log watermark. MUST
    /// `fsync` before returning; on `Err` the engine does not sign.
    fn record_view_entry(&self, _cert: &EntryCertificate) -> ConsensusResult<()> {
        Ok(())
    }

    /// AM50 (second review LOW-A): durably record that the lock or the last
    /// committed QC kept unverified at restore FAILED its later check
    /// (`view`, `reason`). The node checks the record before its engine is
    /// built and refuses to start while it is there. MUST sync the file and
    /// its directory before returning; on `Err` the engine still stops.
    fn record_restore_corruption(&self, _view: u64, _reason: &str) -> ConsensusResult<()> {
        Ok(())
    }
}

/// AM50 1b (FINAL sha256 c905a263…625f), as ruled by n42-52 for n42-26:
/// what a native node writes beside its durable lock, in the same record
/// (`locked_qc.bin`). Profile 1 and every non-native signing profile write
/// the plain record without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DurableLockExt {
    /// The changes hash the lock's commit domain signs, when this node knew
    /// it from an authoritative source (its own CommitQC or a verified
    /// Decide, or the record it restored). `None` for a prepare-domain lock
    /// or an unknown hash.
    pub changes_hash: Option<B256>,
    /// AM50 D2: the lock is marked unverified at restore.
    pub unverified_at_restore: bool,
    /// AM50 1c (i), LOW-D: the set of the lock's epoch was carried forward
    /// (not known exactly) when the record was written.
    pub epoch_carried: bool,
    /// n42-52's condition 5 across restarts (#172 review MEDIUM-1): the lock
    /// was restored from an unreadable extension (it may have held a carried
    /// flag this node cannot read), so a check of it never FAILS.
    pub never_fails: bool,
}

/// The lock extension as read at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoredLockExt {
    /// A plain record (a pin, Profile 1, or a pre-1b native node).
    Absent,
    Present(DurableLockExt),
    /// An extension that does not decode or has an unknown version: the
    /// lock is restored unverified, with no changes hash, and never FAILS
    /// (n42-52's condition 5).
    Unreadable,
}

/// AM43: the vote-floor value persisted when the journal was missing and no
/// floor source existed. A restart that reads it abstains again unless the
/// operator floor is set. `u64::MAX` is never a certifiable view (AM34), so
/// it is no real floor.
pub const VOTE_FLOOR_UNKNOWN: u64 = u64::MAX;

/// No-op writer used by tests, single-validator dev mode, and any path where
/// crash-safe vote persistence is not required.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopVoteLog;

impl VoteLogWriter for NoopVoteLog {
    fn record_vote(&self, _view: u64) -> ConsensusResult<()> {
        Ok(())
    }

    fn record_commit_vote(&self, _view: u64) -> ConsensusResult<()> {
        Ok(())
    }

    fn record_timeout(&self, _view: u64) -> ConsensusResult<()> {
        Ok(())
    }

    fn record_vote_floor(&self, _view: u64) -> ConsensusResult<()> {
        Ok(())
    }
}

/// Helper used by orchestrators that own a `std::fs::File`-backed vote log.
/// Wraps an `io::Error` into the consensus error variant so the engine can
/// surface it through `ConsensusResult`.
pub fn map_io_err(err: std::io::Error) -> ConsensusError {
    ConsensusError::VoteLogFsync(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_vote_log_always_succeeds() {
        let log = NoopVoteLog;
        for view in [0, 1, 100, u64::MAX] {
            log.record_vote(view).expect("noop must always succeed");
            log.record_commit_vote(view)
                .expect("noop must always succeed");
            log.record_timeout(view).expect("noop must always succeed");
            log.record_vote_floor(view)
                .expect("noop must always succeed");
        }
    }
}
