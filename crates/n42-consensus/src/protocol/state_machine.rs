use alloy_primitives::B256;
use n42_primitives::{
    BlsSecretKey,
    consensus::{ConsensusMessage, H2V4ChainIdentity, PrepareQC, QuorumCertificate, ViewNumber},
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

use super::bounded_fifo::BoundedFifoMap;
use super::pacemaker::Pacemaker;
use super::qc_adopt::QcDomain;
use super::quorum::{ConsensusSigningProfile, TimeoutCollector, VoteCollector};
#[cfg(test)]
use super::quorum::{commit_signing_message, signing_message, timeout_signing_message};
use super::round::{Phase, RoundState};
use crate::error::{ConsensusError, ConsensusResult};
use crate::validator::{EpochManager, LeaderSelector, ValidatorSet};
use crate::vote_log::{NoopVoteLog, VoteLogWriter};

/// Bounded retries when the consensus output channel is full.
const MAX_OUTPUT_SEND_RETRIES: u32 = 3;

/// Maximum consecutive timeouts preserved across a restart (snapshot or
/// timeout-count journal) to prevent absurdly long backoff durations.
const MAX_RECOVERED_CONSECUTIVE_TIMEOUTS: u32 = 128;

/// Output slots a view advance reserved before changing any state
/// ([`ConsensusEngine::reserve_view_advance`]).
pub(super) struct ViewAdvanceReservation {
    epoch: Option<mpsc::OwnedPermit<EngineOutput>>,
    view_changed: mpsc::OwnedPermit<EngineOutput>,
}

/// Per-view timing tracker for diagnosing consensus commit latency.
#[derive(Debug, Clone)]
pub struct ViewTiming {
    /// When this view started (advance_to_view or engine creation).
    pub view_start: Instant,
    /// Leader: when proposal was broadcast.
    pub proposal_sent: Option<Instant>,
    /// Follower: when proposal was received.
    pub proposal_received: Option<Instant>,
    /// Follower: when vote was sent to leader.
    pub vote_sent: Option<Instant>,
    /// Leader: when PrepareQC was formed (Round 1 quorum reached).
    pub prepare_qc_formed: Option<Instant>,
    /// Follower: when PrepareQC was received and CommitVote sent.
    pub commit_vote_sent: Option<Instant>,
    /// Leader: when CommitQC was formed (Round 2 quorum reached = commit).
    pub commit_qc_formed: Option<Instant>,
    /// Number of Round 1 votes collected when PrepareQC formed.
    pub prepare_vote_count: u32,
    /// Number of Round 2 votes collected when CommitQC formed.
    pub commit_vote_count: u32,
    /// Time spent making the R2 vote durable before signing it (AM35 block
    /// journal + lock + R2 vote-log fsyncs), in microseconds.
    pub r2_persist_us: Option<u64>,
}

impl ViewTiming {
    fn new() -> Self {
        Self {
            view_start: Instant::now(),
            proposal_sent: None,
            proposal_received: None,
            vote_sent: None,
            prepare_qc_formed: None,
            commit_vote_sent: None,
            commit_qc_formed: None,
            prepare_vote_count: 0,
            commit_vote_count: 0,
            r2_persist_us: None,
        }
    }

    /// Returns a human-readable summary of the timing breakdown.
    pub fn summary(&self) -> String {
        let ms = |opt: Option<Instant>| -> String {
            opt.map(|t| format!("{}ms", t.duration_since(self.view_start).as_millis()))
                .unwrap_or_else(|| "-".to_string())
        };

        // Calculate inter-stage deltas
        let prepare_delta = self.prepare_qc_formed.and_then(|pqc| {
            self.proposal_sent
                .map(|p| pqc.duration_since(p).as_millis())
        });
        let commit_delta = self.commit_qc_formed.and_then(|cqc| {
            self.prepare_qc_formed
                .map(|pqc| cqc.duration_since(pqc).as_millis())
        });
        let vote_delta = self.vote_sent.and_then(|v| {
            self.proposal_received
                .map(|p| v.duration_since(p).as_millis())
        });
        let total = self
            .commit_qc_formed
            .map(|t| t.duration_since(self.view_start).as_millis());

        let d = |opt: Option<u128>| -> String {
            opt.map(|v| format!("{v}ms"))
                .unwrap_or_else(|| "-".to_string())
        };
        let r2_persist = self
            .r2_persist_us
            .map(|us| format!("{:.2}ms", us as f64 / 1000.0))
            .unwrap_or_else(|| "-".to_string());

        if self.proposal_sent.is_some() {
            // Leader view
            format!(
                "leader proposal=@{} R1_collect={} R2_collect={} total={} votes={}+{} r2_persist={}",
                ms(self.proposal_sent),
                d(prepare_delta),
                d(commit_delta),
                d(total),
                self.prepare_vote_count,
                self.commit_vote_count,
                r2_persist,
            )
        } else {
            // Follower view
            format!(
                "follower proposal=@{} vote_delay={} commit_vote=@{} total=@{} r2_persist={}",
                ms(self.proposal_received),
                d(vote_delta),
                ms(self.commit_vote_sent),
                ms(self.commit_qc_formed),
                r2_persist,
            )
        }
    }
}

/// Maximum number of views ahead a future message can be to be buffered.
/// Messages beyond this window trigger a QC-based view jump attempt.
///
/// Exposed at the crate root so the orchestrator can rate-limit messages
/// that would force the engine into the view-jump path (which performs an
/// expensive BLS aggregate verification per message).
pub const FUTURE_VIEW_WINDOW: u64 = 50;

/// Maximum number of buffered future-view messages.
/// When exceeded, the oldest (lowest view) messages are evicted.
const MAX_FUTURE_MESSAGES: usize = 256;

/// Events fed into the consensus engine.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // Message is the dominant hot-path variant; boxing adds unnecessary allocation
pub enum ConsensusEvent {
    /// A consensus message received from the network.
    Message(ConsensusMessage),
    /// A block has been executed and is ready for proposal (leader path).
    /// Tuple: (block_hash, tx_root_hash).
    BlockReady(B256, Option<B256>),
    /// Block data has been imported without authenticated parent metadata.
    /// The native profile reports cached payloads this way; it is vote
    /// evidence, but the Round-1 vote still waits for the parent
    /// (`BlockImportedWithParent`).
    BlockImported(B256),
    /// Block data and its parent have been authenticated by execution. Keeping
    /// both in one event prevents H2's extends-justify check from racing a
    /// separate metadata update.
    BlockImportedWithParent { block_hash: B256, parent_hash: B256 },
    /// Profile 1 (design 3.5/3.6): the block passed the deferred proposal
    /// check (its carried fields are this node's result for `parent_hash`
    /// and its transactions are includable). The definite verdict the
    /// Round-1 vote needs besides this node's import
    /// (`BlockImportedWithParent`); it sends no vote on its own.
    BlockChecked { block_hash: B256, parent_hash: B256 },
    /// Profile 1: the deferred proposal check refused the block. Its Round-1
    /// vote is withheld even if its import later succeeds (gov5 votes on the
    /// check, not on the import).
    BlockRefused(B256),
    /// AM35: the orchestrator now holds the data of this block where the
    /// vote log can make it durable. Retries an R2 vote (follower commit vote
    /// or leader self-vote) held because the block data was unavailable.
    BlockDataStaged(B256),
}

/// A vote message whose single-validator BLS signature was verified by the
/// engine's randomized batch verifier.
///
/// Fields are private so callers cannot detach the authentication result from
/// the exact message that was verified. The orchestrator may inspect the signer
/// for peer promotion, then must hand the token back to
/// [`ConsensusEngine::process_authenticated_message`].
#[derive(Debug)]
pub struct AuthenticatedConsensusMessage {
    message: ConsensusMessage,
    proof: AuthenticatedVoteProof,
}

impl AuthenticatedConsensusMessage {
    pub fn signer(&self) -> u32 {
        self.proof.signer()
    }
}

/// Exact signature domain authenticated by the batch verifier.
///
/// A CommitVote is bound to the validator-changes hash observed during batch
/// verification. Processing may mutate the proposal cache before the token is
/// consumed, so the engine must only skip individual verification while that
/// domain is still canonical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthenticatedVoteProof {
    Vote {
        signer: u32,
    },
    CommitVote {
        signer: u32,
        validator_changes_hash: B256,
    },
    /// A Timeout whose sender signature was checked off the consensus loop
    /// (AM42 transport): `signature` over `view`'s H2-v4 timeout domain
    /// verified under `public_key`. Honoured only for the exact Timeout it
    /// names (same sender, view and signature bytes) and only while that
    /// key is still the sender's in the Timeout's view.
    Timeout {
        signer: u32,
        view: u64,
        public_key: [u8; 48],
        signature: [u8; 96],
    },
}

impl AuthenticatedVoteProof {
    fn signer(self) -> u32 {
        match self {
            Self::Vote { signer }
            | Self::CommitVote { signer, .. }
            | Self::Timeout { signer, .. } => signer,
        }
    }
}

/// What a validator signed twice in one view (E15).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EquivocationKind {
    /// Two Round-1 votes.
    Vote,
    /// Two Round-2 commit votes.
    CommitVote,
    /// Two proposals.
    Proposal,
}

impl EquivocationKind {
    /// The AM28 JSON name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vote => "vote",
            Self::CommitVote => "commit_vote",
            Self::Proposal => "proposal",
        }
    }
}

/// One signed consensus message: the exact bytes the validator signed and
/// its BLS signature over them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedMessage {
    pub signed: Vec<u8>,
    pub signature: [u8; 96],
}

/// Two conflicting signed messages by one validator in one view, verifiable
/// on their own against `public_key` (E15, AM28).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EquivocationProof {
    pub kind: EquivocationKind,
    pub public_key: [u8; 48],
    /// The message seen first.
    pub first: SignedMessage,
    /// The conflicting message.
    pub second: SignedMessage,
}

/// Actions the consensus engine requests from the outer node.
#[derive(Debug)]
pub enum EngineOutput {
    /// Broadcast a consensus message to the network.
    BroadcastMessage(ConsensusMessage),
    /// Send a message to a specific validator (e.g., vote to leader).
    SendToValidator(u32, ConsensusMessage),
    /// Request block execution for a proposed block hash.
    ExecuteBlock(B256),
    /// A block has been committed at the given view.
    BlockCommitted {
        view: ViewNumber,
        block_hash: B256,
        commit_qc: QuorumCertificate,
        /// Validator changes committed with this block (if any).
        validator_changes: Option<Vec<n42_primitives::consensus::ValidatorChange>>,
    },
    /// A verified CommitQC that came by another road than the present view's own
    /// Decide or commit votes: its block, and with it every ancestor not
    /// committed yet, is committed. Sent once, in the order of the chain, and
    /// not for a block a `BlockCommitted` covers. The present view goes on.
    CommittedLate {
        view: ViewNumber,
        block_hash: B256,
        commit_qc: QuorumCertificate,
    },
    /// A late Proposal recovered validator changes for an already-committed block.
    /// The orchestrator must patch any cached sync metadata for that block.
    CommittedBlockValidatorChangesRecovered {
        view: ViewNumber,
        block_hash: B256,
        validator_changes: Vec<n42_primitives::consensus::ValidatorChange>,
    },
    /// View change occurred; new view started.
    ViewChanged { new_view: ViewNumber },
    /// Node is behind: detected a view gap larger than threshold.
    /// The orchestrator should initiate state sync to catch up.
    SyncRequired {
        local_view: ViewNumber,
        target_view: ViewNumber,
    },
    /// Equivocation detected after authenticating two conflicting signed
    /// consensus values from the same validator in one view.
    EquivocationDetected {
        view: ViewNumber,
        validator: u32,
        hash1: B256,
        hash2: B256,
        /// The two signed messages and the key they verify against (E15).
        proof: Box<EquivocationProof>,
    },
    /// An epoch transition has occurred. The validator set may have changed.
    EpochTransition {
        new_epoch: u64,
        validator_count: u32,
    },
}

/// Pending proposal state. Gov5-compatible H2 participants retain this until
/// the execution layer confirms the matching block is valid.
#[derive(Debug, Clone)]
pub(super) struct PendingProposal {
    pub(super) view: ViewNumber,
    pub(super) block_hash: B256,
    /// The block the proposal's `justify_qc` certifies; the proposal has to
    /// extend it (gov5's `extendsJustify`), which is checked once the
    /// block's parent is known.
    pub(super) justify_block: B256,
    /// The view of the proposal's `justify_qc` (AM38 item 6: the header view
    /// has to be above it).
    pub(super) justify_view: ViewNumber,
    /// P2P-OPEN row 3 (n42-52, swapped justify): the proposer's signature
    /// fixes (view, block) but not the justify, so relayed copies of the
    /// same signed proposal may carry other justifies. Each entry here is
    /// the (block, view) of such a copy's justify that passed the full
    /// proposal rule on arrival (proposer and signature, justify verified,
    /// justify view below the view, rank against the lock). At most
    /// [`MAX_ALT_JUSTIFIES`] are kept, the lowest view evicted first. Before
    /// any Round-1 vote in the view, the vote may be cast with the one the
    /// block's parent matches (`promote_matching_justify`); the CommitVote's
    /// ancestry check accepts any of them.
    pub(super) alt_justifies: Vec<(B256, ViewNumber)>,
}

#[cfg(test)]
thread_local! {
    /// Test-only count of signature and QC verifications on the proposal
    /// paths (carrier, justify or known QC, piggybacked QC).
    pub(super) static VERIFICATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn count_verification() {
    VERIFICATIONS.with(|count| count.set(count.get() + 1));
}

/// The most alternative justifies kept per pending proposal (P2P-OPEN row 3).
pub(super) const MAX_ALT_JUSTIFIES: usize = 4;

/// The most buffered copies of one future proposal (same view, proposer and
/// block) that differ only in their justify (P2P-OPEN row 3).
pub(super) const MAX_FUTURE_PROPOSAL_COPIES: usize = 4;

/// The HotStuff-2 consensus engine.
///
/// An event-driven state machine that processes consensus messages and produces
/// output actions. The outer node drives it via `process_event()` and `on_timeout()`.
///
/// ## Protocol Flow
///
/// ### Optimistic path (2 rounds):
/// 1. **Propose**: Leader broadcasts `Proposal{view, block_hash, justify_qc}`
/// 2. **Vote (Round 1)**: Validators verify and send `Vote` to leader
/// 3. **PreCommit**: Leader forms QC, broadcasts `PrepareQC`
/// 4. **CommitVote (Round 2)**: Validators send `CommitVote` to leader
/// 5. **Commit**: Leader forms CommitQC, broadcasts `Decide`, advances view
///
/// ### Timeout recovery (Round 3):
/// 1. Timer expires → validator broadcasts `Timeout{view, high_qc}`
/// 2. New leader collects n-f timeouts → forms TC
/// 3. New leader broadcasts `NewView{view+1, TC}` → back to Propose
pub struct ConsensusEngine {
    pub(super) my_index: u32,
    pub(super) secret_key: BlsSecretKey,
    /// Cached public key derived from `secret_key` to avoid repeated BLS scalar
    /// multiplications in `local_validator_index_for_view` (called on every message).
    pub(super) local_public_key: n42_primitives::BlsPublicKey,
    pub(super) epoch_manager: EpochManager,
    /// Explicitly selected signing domain. Native is the safe default; H2-v4
    /// is enabled only for gov5 participant mode.
    pub(super) signing_profile: ConsensusSigningProfile,
    pub(super) round_state: RoundState,
    pub(super) pacemaker: Pacemaker,
    pub(super) vote_collector: Option<VoteCollector>,
    pub(super) commit_collector: Option<VoteCollector>,
    pub(super) timeout_collector: Option<TimeoutCollector>,
    /// Verified timeout votes for future views, keyed by their exact view.
    /// These may produce a TC only when the validator set for that view is
    /// known without epoch fallback and this node is the next-view leader.
    pub(super) future_timeout_collectors: HashMap<ViewNumber, TimeoutCollector>,
    /// QC formed from Round 1 votes (used to broadcast PrepareQC).
    pub(super) prepare_qc: Option<QuorumCertificate>,
    /// Saved PrepareQC piggybacked into the next Proposal (chained mode).
    pub(super) previous_prepare_qc: Option<QuorumCertificate>,
    pub(super) output_tx: mpsc::Sender<EngineOutput>,
    /// Pending proposal awaiting block data import (follower path).
    pub(super) pending_proposal: Option<PendingProposal>,
    /// Block hashes imported before their matching proposal arrived.
    pub(super) imported_blocks: HashSet<B256>,
    /// Parent hash of every imported block still in `imported_blocks`, as the
    /// orchestrator reported it; what the extends rule reads.
    pub(super) imported_parents: HashMap<B256, B256>,
    /// Insertion order for bounded imported-block eviction. H2 import evidence
    /// survives view changes because a new leader can repropose the same block.
    pub(super) imported_block_fifo: VecDeque<B256>,
    /// Tracks R1 (Vote) per validator in the current view: the block hash and
    /// the signed message, kept as evidence for a later conflicting vote.
    pub(super) equivocation_tracker: HashMap<u32, (B256, SignedMessage)>,
    /// Tracks R2 (CommitVote) per validator in the current view, as above.
    pub(super) commit_equivocation_tracker: HashMap<u32, (B256, SignedMessage)>,
    /// Tracks `(signed_message_commitment, block_hash, signed message)` per
    /// proposer in the current view. The commitment includes validator
    /// changes, so reusing a block hash with a different reconfiguration
    /// payload is still detected.
    pub(super) proposal_equivocation_tracker: HashMap<u32, (B256, B256, SignedMessage)>,
    /// The three trackers of the last few closed views and the late messages
    /// of those views, for conflicts that cross the view boundary.
    pub(super) late_evidence: super::late_evidence::LateEvidence,
    /// Buffer for messages arriving for future views (within FUTURE_VIEW_WINDOW).
    pub(super) future_msg_buffer: Vec<(ViewNumber, ConsensusMessage)>,
    /// Per-view timing for commit latency diagnosis.
    pub(super) view_timing: ViewTiming,
    /// Timing from the last committed view (preserved across advance_to_view).
    last_committed_timing: Option<ViewTiming>,
    /// Pending tx_root_hash values for Baby Raptr DA verification.
    /// Maps block_hash -> tx_root_hash for proposals awaiting verification.
    /// Bounded to 64 entries; oldest evicted when full.
    pub(super) pending_tx_roots: BoundedFifoMap<B256, B256>,
    /// `validator_changes_hash` per pending proposal, captured at process_proposal
    /// (or on_block_ready for the leader). Looked up at R2 commit-vote signing
    /// time so the same `changes_hash` enters the BLS message that
    /// `verify_commit_qc` will check on the receiving side.
    pub(super) pending_changes_hashes: BoundedFifoMap<B256, B256>,
    /// AM50 (#170 Delta 2, HIGH-2): `validator_changes_hash` per block
    /// learned from a VERIFIED Decide (its CommitQC verified over it). Only
    /// such a hash may fail the re-check of a lock kept unverified at
    /// restore; a hash from a proposal (any leader may send forged
    /// changes) leaves the lock uncheckable.
    pub(super) decided_changes_hashes: BoundedFifoMap<B256, B256>,
    /// AM50 (FINAL sha256 a5fa0323…7f816): the restored lock and last
    /// committed QC that could not be checked at restart, and a re-check
    /// that later failed (the corruption latch). See `restart_view`.
    pub(super) unverified_at_restore: super::restart_view::UnverifiedAtRestore,
    /// Durable last-voted-view sink, fsync'd before every R1 vote (HotStuff-2
    /// safety invariant — see `crate::vote_log`). Defaults to `NoopVoteLog`
    /// for tests / single-validator dev mode; production builds inject a
    /// file-backed implementation from the orchestrator.
    pub(super) vote_log: Arc<dyn VoteLogWriter>,
    /// The chain's leader tenure and rotate-on-timeout activation. A chain
    /// constant: taken from this process's resolved schedule at construction
    /// and never changed by events.
    pub(super) leader_schedule: crate::validator::LeaderSchedule,
    /// The chain profile's vote rules (Profile 1 or today's). A chain
    /// constant: taken from the installed profile at construction.
    pub(super) vote_rules: crate::VoteRules,
    /// A PrepareQC whose commit vote waits for this node's own execution of
    /// the block (Profile 1, A13/AM19); `on_block_imported` releases it.
    pub(super) held_prepare_qc: Option<PrepareQC>,
    /// AM35: the leader's R2 self-vote `(view, block_hash)` held because the
    /// block could not yet be made durable here.
    pub(super) held_self_commit_vote: Option<(ViewNumber, B256)>,
    /// N1: `(block_hash, view)` of every block this engine authenticated
    /// since the last [`Self::take_verified_block_bindings`]: a verified
    /// proposal signature, or a QC (PrepareQC, CommitQC, justify, high QC)
    /// whose aggregate signature verified. The outer node binds block bodies
    /// only to these, never to a hash a message merely names.
    pub(super) verified_block_bindings: Vec<(B256, ViewNumber)>,
    /// Profile 1: the block of the first proposal of each view, from the
    /// current one on, whose leader's signature this engine checked, and
    /// whether it was already reported in `proposed_block_bindings`. A
    /// second, different proposal of the view changes nothing here.
    pub(super) first_signed_proposals: std::collections::BTreeMap<ViewNumber, (B256, bool)>,
    /// The last verified certificates, newest last: each is tried once as a
    /// commit (ruling 60).
    pub(super) seen_qcs: std::collections::VecDeque<QuorumCertificate>,
    /// Commits placed on the chain and not committed yet, lowest view first
    /// ([`Self::commit_late`]).
    late_commits: Vec<QuorumCertificate>,
    /// A placed commit that waits for its block: [`Self::committed_head_missing_link`]
    /// names it.
    pub(super) commit_without_block: Option<(B256, ViewNumber)>,
    /// The committed head's certificate that the resolver placed by itself, until the
    /// marker names it ([`Self::mark_placed_commit`]).
    unmarked_commit: Option<QuorumCertificate>,
    /// Whether the marker file says what it holds, once looked at: one that cannot be read
    /// or does not verify stays until the marker of a later commit stands.
    marker_is_known: Option<bool>,
    /// How often it was a choice between that block and a missing header.
    pub(super) block_or_header: std::sync::atomic::AtomicU64,
    /// Blocks named by a proposal and not taken by the outer node yet; at
    /// most one for each near view.
    proposed_block_bindings: Vec<(B256, ViewNumber)>,
    /// AM35: the highest lock this node has made durable through
    /// `VoteLogWriter::record_lock`, which runs only after the locked block
    /// is durable. The in-memory lock (`round_state.locked_qc()`) moves as
    /// soon as a QC is seen, possibly onto a block no member journalled; the
    /// consensus snapshot stores this one instead.
    pub(super) durable_locked_qc: QuorumCertificate,
    /// devlog-283: the view of the last committed-head marker this engine
    /// wrote (0: none this run; the marker file's own writer keeps the
    /// on-disk marker monotone across restarts).
    pub(super) committed_head_view: ViewNumber,
    /// The committed head's view when its marker file was last seen to need no write: not
    /// read again until the head is above it.
    marker_seen_for: Option<ViewNumber>,
    /// When the ERROR of [`Self::committed_head_on_disk`] was last written.
    marker_error_at: Option<Instant>,
    /// devlog-283: the committed-head rule's resolver (allow-all until the
    /// node installs its own).
    pub(super) committed_head: Arc<dyn crate::committed_head::CommittedHeadResolver>,
    /// devlog-283: the one vote held while the rule waits; re-checked by
    /// running its vote path again, dropped on a view change.
    pub(super) committed_head_held: Option<HeadHeld>,
    /// Profile 1, Phase B: the parent of every block that passed the
    /// deferred proposal check here, before its import.
    pub(super) checked_parents: BoundedFifoMap<B256, B256>,
    /// Profile 1: blocks the deferred proposal check refused; never given
    /// the Round-1 vote.
    pub(super) refused_blocks: BoundedFifoMap<B256, ()>,
    /// Profile 1: this node runs the deferred proposal check on every block
    /// it is asked to vote on, so the Round-1 vote waits for its verdict
    /// ("Checked", [`Self::checked_parents`]); the import alone no longer
    /// releases it. Off (today's rule: the import releases the vote) when
    /// the execution layer has no check. See
    /// [`ConsensusEngine::set_round1_check_required`].
    pub(super) round1_check_required: bool,
    /// AM38 item 9: the persisted current view this node restarted from. It
    /// never proposes in a view at or below it. Zero (no floor) on a fresh
    /// start; set by the node from the snapshot through
    /// [`ConsensusEngine::set_proposal_floor`].
    pub(super) proposal_floor: ViewNumber,
    /// The view this leader reserved for its proposal in this process: the
    /// view's Round-1 watermark is durable in the vote log, so a restart
    /// never proposes or seals in it again. Reserved before the build starts
    /// ([`ConsensusEngine::reserve_proposal`]); 0 when none.
    pub(super) proposal_reserved_view: ViewNumber,
    /// `(view, block)` of the last Proposal this engine signed.
    pub(super) last_proposal: Option<(ViewNumber, B256)>,
    /// The messages signed last, each with its line in the log.
    pub(super) signed_messages: super::own_signature::SignedMessages,
    /// `(view, built block)` the Profile-1 seal permit was granted for: one
    /// seal per key per view, within the process too.
    pub(super) sealed_block: Option<(ViewNumber, B256)>,
    /// The seal permit for `sealed_block` is held by a build task that has
    /// not sealed yet: the mark is exclusive and can still be released.
    pub(super) seal_in_flight: bool,
    /// AM38 item 6: `view -> (block, justify view)` of each Round-1 vote this
    /// engine emitted from a pending proposal, so the outer node can check
    /// the header view against the proposal's justify before the vote leaves.
    pub(super) round1_vote_justify_views: BoundedFifoMap<ViewNumber, (B256, ViewNumber)>,
    /// AM43 interim: when the abstain line was last logged.
    pub(super) last_abstain_log: Option<std::time::Instant>,
    /// The highest floor collected from view reports while abstaining; the
    /// abstention ends with a commit above it (ruling 52 (h)). Not kept over a
    /// restart, which collects again.
    pub(super) collected_floor: Option<ViewNumber>,
    /// The verified CommitQCs above that floor seen while abstaining, by view.
    pub(super) abstention_commits: std::collections::BTreeMap<ViewNumber, QuorumCertificate>,
    /// When the abstention may end, and what its floor must cover besides.
    pub(super) abstention: super::arrived::Abstention,
    /// V14-1: the highest-view TC this engine formed or verified, served in
    /// view reports next to the lock and the CommitQC.
    pub(super) highest_verified_tc: Option<n42_primitives::consensus::TimeoutCertificate>,
    /// v1.4 entry record: the certificate this node entered its view by and
    /// what the entry journal holds (`protocol::view_entry`).
    pub(super) view_entry: super::view_entry::ViewEntryState,
    /// AM46: the slot grid the view timer anchors on (Profile 1); `None`
    /// arms every timer from now.
    pub(super) view_timer_anchor: Option<super::view_timer_anchor::ViewTimerAnchor>,
}

/// devlog-283: a vote the committed-head rule holds while it waits.
#[derive(Debug, Clone)]
pub(super) enum HeadHeld {
    Round1 { view: ViewNumber, block: B256 },
    Commit(Box<n42_primitives::consensus::PrepareQC>),
    LeaderCommit { view: ViewNumber, block: B256 },
}

impl ConsensusEngine {
    /// Creates a new consensus engine.
    pub fn new(
        my_index: u32,
        secret_key: BlsSecretKey,
        validator_set: ValidatorSet,
        base_timeout_ms: u64,
        max_timeout_ms: u64,
        output_tx: mpsc::Sender<EngineOutput>,
    ) -> Self {
        Self::with_epoch_manager(
            my_index,
            secret_key,
            EpochManager::new(validator_set),
            base_timeout_ms,
            max_timeout_ms,
            output_tx,
        )
    }

    /// Creates a new consensus engine with an EpochManager for dynamic validator sets.
    pub fn with_epoch_manager(
        my_index: u32,
        secret_key: BlsSecretKey,
        epoch_manager: EpochManager,
        base_timeout_ms: u64,
        max_timeout_ms: u64,
        output_tx: mpsc::Sender<EngineOutput>,
    ) -> Self {
        Self::with_epoch_manager_and_vote_log(
            my_index,
            secret_key,
            epoch_manager,
            base_timeout_ms,
            max_timeout_ms,
            output_tx,
            Arc::new(NoopVoteLog),
        )
    }

    /// Like [`Self::with_epoch_manager`] but with an explicit vote-log writer.
    /// Production builds inject a file-backed `FileVoteLog` from the orchestrator
    /// so every R1 vote is fsync'd before the signature is broadcast.
    pub fn with_epoch_manager_and_vote_log(
        my_index: u32,
        secret_key: BlsSecretKey,
        epoch_manager: EpochManager,
        base_timeout_ms: u64,
        max_timeout_ms: u64,
        output_tx: mpsc::Sender<EngineOutput>,
        vote_log: Arc<dyn VoteLogWriter>,
    ) -> Self {
        let local_public_key = secret_key.public_key();
        let mut engine = Self {
            my_index,
            secret_key,
            local_public_key,
            epoch_manager,
            signing_profile: ConsensusSigningProfile::Native,
            round_state: RoundState::new(),
            pacemaker: Pacemaker::new(base_timeout_ms, max_timeout_ms),
            vote_collector: None,
            commit_collector: None,
            timeout_collector: None,
            future_timeout_collectors: HashMap::new(),
            prepare_qc: None,
            previous_prepare_qc: None,
            output_tx,
            pending_proposal: None,
            imported_blocks: HashSet::new(),
            imported_parents: HashMap::new(),
            imported_block_fifo: VecDeque::new(),
            equivocation_tracker: HashMap::new(),
            commit_equivocation_tracker: HashMap::new(),
            proposal_equivocation_tracker: HashMap::new(),
            late_evidence: Default::default(),
            future_msg_buffer: Vec::new(),
            view_timing: ViewTiming::new(),
            last_committed_timing: None,
            pending_tx_roots: BoundedFifoMap::new(64),
            pending_changes_hashes: BoundedFifoMap::new(64),
            decided_changes_hashes: BoundedFifoMap::new(64),
            unverified_at_restore: Default::default(),
            vote_log,
            leader_schedule: crate::validator::leader_schedule(),
            vote_rules: crate::VoteRules::installed(),
            held_prepare_qc: None,
            held_self_commit_vote: None,
            verified_block_bindings: Vec::new(),
            first_signed_proposals: Default::default(),
            seen_qcs: Default::default(),
            late_commits: Vec::new(),
            commit_without_block: None,
            unmarked_commit: None,
            marker_is_known: None,
            block_or_header: Default::default(),
            proposed_block_bindings: Vec::new(),
            durable_locked_qc: QuorumCertificate::genesis(),
            committed_head_view: 0,
            marker_seen_for: None,
            marker_error_at: None,
            committed_head: Arc::new(crate::committed_head::AllowAll),
            committed_head_held: None,
            checked_parents: BoundedFifoMap::new(64),
            refused_blocks: BoundedFifoMap::new(64),
            round1_check_required: false,
            proposal_floor: 0,
            proposal_reserved_view: 0,
            last_proposal: None,
            signed_messages: Default::default(),
            sealed_block: None,
            seal_in_flight: false,
            round1_vote_justify_views: BoundedFifoMap::new(16),
            last_abstain_log: None,
            collected_floor: None,
            abstention_commits: Default::default(),
            abstention: Default::default(),
            highest_verified_tc: None,
            view_entry: Default::default(),
            view_timer_anchor: None,
        };
        engine.sync_backoff_group();
        engine
    }

    /// Creates a consensus engine with recovered state from a persisted snapshot.
    ///
    /// Restores safety invariants (locked_qc, last_committed_qc) so the node
    /// resumes with its previous locking commitments intact. Uses a `NoopVoteLog`
    /// — production callers should use [`Self::with_recovered_state_and_vote_log`].
    #[allow(clippy::too_many_arguments)] // recovery needs all safety-critical fields
    pub fn with_recovered_state(
        my_index: u32,
        secret_key: BlsSecretKey,
        epoch_manager: EpochManager,
        base_timeout_ms: u64,
        max_timeout_ms: u64,
        output_tx: mpsc::Sender<EngineOutput>,
        recovered_view: ViewNumber,
        locked_qc: QuorumCertificate,
        last_committed_qc: QuorumCertificate,
        consecutive_timeouts: u32,
        last_voted_view: ViewNumber,
    ) -> Self {
        Self::with_recovered_state_and_vote_log(
            my_index,
            secret_key,
            epoch_manager,
            base_timeout_ms,
            max_timeout_ms,
            output_tx,
            recovered_view,
            locked_qc,
            last_committed_qc,
            consecutive_timeouts,
            last_voted_view,
            // Legacy callers do not supply an R2 view. Conservatively treating
            // the last R1 view as already commit-voted can suppress one vote
            // after upgrade but cannot create a double signature.
            last_voted_view,
            Arc::new(NoopVoteLog),
        )
    }

    /// Like [`Self::with_recovered_state`] but with an explicit vote-log writer.
    #[allow(clippy::too_many_arguments)]
    pub fn with_recovered_state_and_vote_log(
        my_index: u32,
        secret_key: BlsSecretKey,
        epoch_manager: EpochManager,
        base_timeout_ms: u64,
        max_timeout_ms: u64,
        output_tx: mpsc::Sender<EngineOutput>,
        recovered_view: ViewNumber,
        locked_qc: QuorumCertificate,
        last_committed_qc: QuorumCertificate,
        consecutive_timeouts: u32,
        last_voted_view: ViewNumber,
        last_commit_voted_view: ViewNumber,
        vote_log: Arc<dyn VoteLogWriter>,
    ) -> Self {
        let safe_consecutive_timeouts =
            consecutive_timeouts.min(MAX_RECOVERED_CONSECUTIVE_TIMEOUTS);
        if safe_consecutive_timeouts != consecutive_timeouts {
            tracing::warn!(target: "n42::cl::engine",
                original = consecutive_timeouts,
                capped = safe_consecutive_timeouts,
                "recovered consecutive_timeouts exceeded sanity limit, capping"
            );
        }
        let local_public_key = secret_key.public_key();
        // A recovered lock was durable before the restart: the snapshot only
        // stores durable locks, and `locked_qc.bin` is written by record_lock.
        let durable_locked_qc = locked_qc.clone();
        let mut engine = Self {
            my_index,
            secret_key,
            local_public_key,
            epoch_manager,
            signing_profile: ConsensusSigningProfile::Native,
            round_state: RoundState::from_snapshot(
                recovered_view,
                locked_qc,
                last_committed_qc,
                safe_consecutive_timeouts,
                last_voted_view,
                last_commit_voted_view,
            ),
            pacemaker: Pacemaker::new(base_timeout_ms, max_timeout_ms),
            vote_collector: None,
            commit_collector: None,
            timeout_collector: None,
            future_timeout_collectors: HashMap::new(),
            prepare_qc: None,
            previous_prepare_qc: None,
            output_tx,
            pending_proposal: None,
            imported_blocks: HashSet::new(),
            imported_parents: HashMap::new(),
            imported_block_fifo: VecDeque::new(),
            equivocation_tracker: HashMap::new(),
            commit_equivocation_tracker: HashMap::new(),
            proposal_equivocation_tracker: HashMap::new(),
            late_evidence: Default::default(),
            future_msg_buffer: Vec::new(),
            view_timing: ViewTiming::new(),
            last_committed_timing: None,
            pending_tx_roots: BoundedFifoMap::new(64),
            pending_changes_hashes: BoundedFifoMap::new(64),
            decided_changes_hashes: BoundedFifoMap::new(64),
            unverified_at_restore: Default::default(),
            vote_log,
            leader_schedule: crate::validator::leader_schedule(),
            vote_rules: crate::VoteRules::installed(),
            held_prepare_qc: None,
            held_self_commit_vote: None,
            verified_block_bindings: Vec::new(),
            first_signed_proposals: Default::default(),
            seen_qcs: Default::default(),
            late_commits: Vec::new(),
            commit_without_block: None,
            unmarked_commit: None,
            marker_is_known: None,
            block_or_header: Default::default(),
            proposed_block_bindings: Vec::new(),
            durable_locked_qc,
            committed_head_view: 0,
            marker_seen_for: None,
            marker_error_at: None,
            committed_head: Arc::new(crate::committed_head::AllowAll),
            committed_head_held: None,
            checked_parents: BoundedFifoMap::new(64),
            refused_blocks: BoundedFifoMap::new(64),
            round1_check_required: false,
            proposal_floor: 0,
            proposal_reserved_view: 0,
            last_proposal: None,
            signed_messages: Default::default(),
            sealed_block: None,
            seal_in_flight: false,
            round1_vote_justify_views: BoundedFifoMap::new(16),
            last_abstain_log: None,
            collected_floor: None,
            abstention_commits: Default::default(),
            abstention: Default::default(),
            highest_verified_tc: None,
            view_entry: Default::default(),
            view_timer_anchor: None,
        };
        // The restored view's first timer: the base on Profile 1, timeout(c)
        // with the recovered count on the other lines.
        engine.arm_restart_timer(recovered_view);
        engine
    }

    // ── Public accessors ──

    /// The leader tenure and rotate-on-timeout activation this engine runs.
    pub fn leader_schedule(&self) -> crate::validator::LeaderSchedule {
        self.leader_schedule
    }

    /// Replaces the leader rules. A chain constant: call before the engine
    /// processes its first event (tests use it to run several chains in one
    /// process).
    pub fn set_leader_schedule(&mut self, schedule: crate::validator::LeaderSchedule) {
        self.leader_schedule = schedule;
    }

    /// The vote rules this engine runs.
    pub fn vote_rules(&self) -> crate::VoteRules {
        self.vote_rules
    }

    /// Replaces the durable vote sink. Call before the engine processes its
    /// first event (tests that build an engine with [`Self::new`]).
    pub fn set_vote_log(&mut self, vote_log: Arc<dyn VoteLogWriter>) {
        self.vote_log = vote_log;
    }

    /// devlog-283: installs the committed-head resolver. Call before the
    /// engine processes its first event.
    pub fn set_committed_head_resolver(
        &mut self,
        resolver: Arc<dyn crate::committed_head::CommittedHeadResolver>,
    ) {
        // Second review 12-17, finding 3: a start may place C above the
        // marker file (a higher source decided from the own store); the file
        // is never written below it; for it by `mark_committed_head`.
        if let Some(view) = resolver.committed_view() {
            self.committed_head_view = self.committed_head_view.max(view);
        }
        self.committed_head = resolver;
        self.keep_lock_after_a_fork();
    }

    /// Replaces the vote rules. A chain constant: call before the engine
    /// processes its first event (tests run several chains in one process).
    pub fn set_vote_rules(&mut self, rules: crate::VoteRules) {
        self.vote_rules = rules;
        self.sync_backoff_group();
    }

    /// Profile 1: whether the Round-1 vote waits for the deferred proposal
    /// check's "Checked" verdict ([`ConsensusEvent::BlockChecked`]) instead
    /// of being released by this node's import of the block. The node sets
    /// it when its execution layer runs the check; without a check (it
    /// reports `Unsupported`) the import keeps releasing the vote. No effect
    /// off Profile 1. Call before the engine processes its first event.
    pub fn set_round1_check_required(&mut self, required: bool) {
        self.round1_check_required = required;
    }

    /// Whether the Round-1 vote waits for the deferred check's verdict
    /// ([`Self::set_round1_check_required`]).
    pub fn round1_check_required(&self) -> bool {
        self.round1_check_required
    }

    /// The view and block of the proposal whose Round-1 vote is pending
    /// (execution-gated profiles), if any.
    pub fn pending_round1_proposal(&self) -> Option<(ViewNumber, B256)> {
        self.pending_proposal
            .as_ref()
            .map(|pending| (pending.view, pending.block_hash))
    }

    /// A14: refuses to act under a signing profile the chain's rules do not
    /// reach (on Profile 1 anything but H2-v4), rather than sign or verify
    /// in another domain.
    ///
    /// AM50 (second review N2): also refuses once a restored QC failed its
    /// later check (the corruption latch), on every entry that checks the
    /// profile.
    pub(super) fn check_signing_profile(&self) -> ConsensusResult<()> {
        if let Some(error) = self.restore_corruption() {
            return Err(error);
        }
        if self
            .vote_rules
            .signing_profile_allowed(self.signing_profile)
        {
            return Ok(());
        }
        let profile = match self.signing_profile {
            ConsensusSigningProfile::Native => "native",
            ConsensusSigningProfile::Gov5Legacy => "gov5 legacy",
            ConsensusSigningProfile::H2V4(_) => "H2-v4",
        };
        Err(ConsensusError::SigningProfileUnreachable { profile })
    }

    /// Enables gov5-compatible, chain-bound H2-v4 signatures. This does not
    /// change wire routing by itself, so observer and native nodes remain
    /// unaffected unless the participant bridge is also explicitly enabled.
    pub fn enable_h2_v4_signing(&mut self, identity: H2V4ChainIdentity) {
        self.signing_profile = ConsensusSigningProfile::H2V4(identity);
    }

    /// Signs and verifies with gov5's pre-interopV4 domains (chain 94).
    pub fn enable_gov5_legacy_signing(&mut self) {
        self.signing_profile = ConsensusSigningProfile::Gov5Legacy;
    }

    pub fn signing_profile(&self) -> ConsensusSigningProfile {
        self.signing_profile
    }

    pub fn current_view(&self) -> ViewNumber {
        self.round_state.current_view()
    }

    pub fn current_phase(&self) -> Phase {
        self.round_state.phase()
    }

    pub fn pacemaker(&self) -> &Pacemaker {
        &self.pacemaker
    }

    /// Feeds one commit latency sample to the pacemaker's adaptive base
    /// (ignored while the base is pinned, as on Profile 1). The engine hands
    /// out no mutable pacemaker: every arm of the view timer goes through
    /// an engine method, so the AM46 arms cannot be overwritten from
    /// outside.
    pub fn observe_commit_latency(&mut self, latency: std::time::Duration) {
        self.pacemaker.observe_commit_latency(latency);
    }

    /// Returns this node's validator index.
    pub fn my_index(&self) -> u32 {
        self.my_index
    }

    pub fn validator_count(&self) -> u32 {
        self.validator_set().len()
    }

    pub fn quorum_size(&self) -> usize {
        self.validator_set().quorum_size()
    }

    /// Returns the validator index if the message carries a valid single-validator
    /// BLS signature under the validator set for that message's view.
    ///
    /// This is intentionally narrower than full consensus acceptance: it only answers
    /// "does this peer control the validator key for this message's view?" so outer layers can bind a
    /// `PeerId` to a validator identity without reusing weaker transport metadata.
    pub fn authenticated_signer(&self, msg: &ConsensusMessage) -> Option<u32> {
        match msg {
            ConsensusMessage::Proposal(proposal) => {
                let pk = self
                    .validator_set_for_view(proposal.view)
                    .get_public_key(proposal.proposer)
                    .ok()?;
                let sig_msg = self.signing_profile.proposal_message(
                    proposal.view,
                    proposal.block_hash,
                    &proposal.validator_changes,
                );
                if !self
                    .signing_profile
                    .verify_single(pk, &sig_msg, &proposal.signature)
                {
                    tracing::debug!(target: "n42::consensus", view = proposal.view, proposer = proposal.proposer, "proposal signature verification failed");
                    return None;
                }
                Some(proposal.proposer)
            }
            ConsensusMessage::Vote(vote) => {
                let pk = self
                    .validator_set_for_view(vote.view)
                    .get_public_key(vote.voter)
                    .ok()?;
                let sig_msg = self
                    .signing_profile
                    .vote_message(vote.view, vote.block_hash);
                if !self
                    .signing_profile
                    .verify_single(pk, &sig_msg, &vote.signature)
                {
                    tracing::debug!(target: "n42::consensus", view = vote.view, voter = vote.voter, "vote signature verification failed");
                    return None;
                }
                Some(vote.voter)
            }
            ConsensusMessage::CommitVote(commit_vote) => {
                let pk = self
                    .validator_set_for_view(commit_vote.view)
                    .get_public_key(commit_vote.voter)
                    .ok()?;
                // authenticated_signer is invoked from the orchestrator before
                // the engine's main message handler runs, so the proposal may
                // not be cached yet. The canonical verification re-runs in
                // process_commit_vote with the same fallback semantics.
                let changes_hash = self.cached_changes_hash(&commit_vote.block_hash);
                let sig_msg = self.signing_profile.commit_message(
                    commit_vote.view,
                    commit_vote.block_hash,
                    changes_hash,
                );
                if !self
                    .signing_profile
                    .verify_single(pk, &sig_msg, &commit_vote.signature)
                {
                    tracing::debug!(target: "n42::consensus", view = commit_vote.view, voter = commit_vote.voter, "commit_vote signature verification failed");
                    return None;
                }
                Some(commit_vote.voter)
            }
            ConsensusMessage::Timeout(timeout) => {
                let pk = self
                    .validator_set_for_view(timeout.view)
                    .get_public_key(timeout.sender)
                    .ok()?;
                let sig_msg = self.signing_profile.timeout_message(timeout.view);
                if !self
                    .signing_profile
                    .verify_single(pk, &sig_msg, &timeout.signature)
                {
                    tracing::debug!(target: "n42::consensus", view = timeout.view, sender = timeout.sender, "timeout signature verification failed");
                    return None;
                }
                Some(timeout.sender)
            }
            ConsensusMessage::NewView(new_view) => {
                let pk = self
                    .validator_set_for_view(new_view.view)
                    .get_public_key(new_view.leader)
                    .ok()?;
                let sig_msg = self.signing_profile.new_view_message(new_view.view);
                if !self
                    .signing_profile
                    .verify_single(pk, &sig_msg, &new_view.signature)
                {
                    tracing::debug!(target: "n42::consensus", view = new_view.view, leader = new_view.leader, "new_view signature verification failed");
                    return None;
                }
                Some(new_view.leader)
            }
            ConsensusMessage::PrepareQC(_) | ConsensusMessage::Decide(_) => None,
        }
    }

    /// Batch-authenticates Round 1 and Round 2 vote messages.
    ///
    /// The returned vector is position-aligned with `messages`. A `None` entry
    /// means the message was not a Vote/CommitVote, names an unknown validator,
    /// or has an invalid signature. Verification uses randomized coefficients
    /// and falls back to individual checks only to identify invalid entries.
    pub fn authenticate_vote_batch(
        &self,
        messages: Vec<ConsensusMessage>,
    ) -> Vec<Option<AuthenticatedConsensusMessage>> {
        let mut candidates = Vec::with_capacity(messages.len());
        for (position, message) in messages.iter().enumerate() {
            match message {
                ConsensusMessage::Vote(vote) => {
                    let Ok(public_key) = self
                        .validator_set_for_view(vote.view)
                        .get_public_key(vote.voter)
                    else {
                        continue;
                    };
                    candidates.push((
                        position,
                        AuthenticatedVoteProof::Vote { signer: vote.voter },
                        self.signing_profile
                            .vote_message(vote.view, vote.block_hash),
                        &vote.signature,
                        public_key,
                    ));
                }
                ConsensusMessage::CommitVote(commit_vote) => {
                    let Ok(public_key) = self
                        .validator_set_for_view(commit_vote.view)
                        .get_public_key(commit_vote.voter)
                    else {
                        continue;
                    };
                    let changes_hash = self.cached_changes_hash(&commit_vote.block_hash);
                    candidates.push((
                        position,
                        AuthenticatedVoteProof::CommitVote {
                            signer: commit_vote.voter,
                            validator_changes_hash: changes_hash,
                        },
                        self.signing_profile.commit_message(
                            commit_vote.view,
                            commit_vote.block_hash,
                            changes_hash,
                        ),
                        &commit_vote.signature,
                        public_key,
                    ));
                }
                _ => {}
            }
        }

        let signing_messages = candidates
            .iter()
            .map(|(_, _, message, _, _)| message.as_slice())
            .collect::<Vec<_>>();
        let signatures = candidates
            .iter()
            .map(|(_, _, _, signature, _)| *signature)
            .collect::<Vec<_>>();
        let public_keys = candidates
            .iter()
            .map(|(_, _, _, _, public_key)| *public_key)
            .collect::<Vec<_>>();
        let bad = self
            .signing_profile
            .batch_verify(&signing_messages, &signatures, &public_keys)
            .err()
            .unwrap_or_default()
            .into_iter()
            .collect::<HashSet<_>>();

        let mut verified_proofs = vec![None; messages.len()];
        for (candidate_position, (message_position, proof, ..)) in candidates.iter().enumerate() {
            if !bad.contains(&candidate_position) {
                verified_proofs[*message_position] = Some(*proof);
            }
        }

        messages
            .into_iter()
            .zip(verified_proofs)
            .map(|(message, proof)| {
                proof.map(|proof| AuthenticatedConsensusMessage { message, proof })
            })
            .collect()
    }

    pub fn epoch_manager(&self) -> &EpochManager {
        &self.epoch_manager
    }

    pub fn epoch_manager_mut(&mut self) -> &mut EpochManager {
        &mut self.epoch_manager
    }

    /// Re-derives `my_index` from the current validator set after an external
    /// epoch advance (e.g. during block sync).  Returns the new index, or `None`
    /// if this node is not in the current set.
    pub fn sync_local_validator_index(&mut self) -> Option<u32> {
        let new_index = self
            .epoch_manager
            .current_validator_set()
            .index_of_public_key(&self.local_public_key);
        if let Some(idx) = new_index {
            if idx != self.my_index {
                tracing::info!(
                    target: "n42::cl::engine",
                    old_index = self.my_index,
                    new_index = idx,
                    "updated my_index after epoch advance (sync)"
                );
                self.my_index = idx;
            }
        } else if self.my_index < self.epoch_manager.current_validator_set().len() {
            tracing::warn!(
                target: "n42::cl::engine",
                "local key not in current validator set (sync)"
            );
        } else {
            // A non-member (a Profile-1 follower, or a joining key) is outside
            // the set by construction; this runs once per view.
            tracing::debug!(
                target: "n42::cl::engine",
                "local key not in current validator set (sync)"
            );
        }
        new_index
    }

    /// Returns true iff `self.local_public_key` is a validator in this view's set.
    /// Used to gate consensus broadcasts so observers (or nodes whose `my_index`
    /// has not yet been re-derived after an epoch transition) do not sign messages
    /// under a foreign sender index, which would fail BLS verification on every
    /// receiver and stall the network.
    pub(super) fn is_local_validator_active_for_view(&self, view: ViewNumber) -> bool {
        self.local_validator_index_for_view(view).is_some()
    }

    /// Proposes adding a new validator, to be committed at the next CommitQC.
    ///
    /// See [`EpochManager::propose_add_validator`] for safety constraints.
    pub fn propose_add_validator(
        &mut self,
        info: n42_chainspec::ValidatorInfo,
    ) -> crate::error::ConsensusResult<()> {
        self.refuse_set_change_on_profile1()?;
        self.epoch_manager.propose_add_validator(info)
    }

    /// Proposes removing a validator, to be committed at the next CommitQC.
    ///
    /// See [`EpochManager::propose_remove_validator`] for safety constraints.
    pub fn propose_remove_validator(
        &mut self,
        addr: alloy_primitives::Address,
    ) -> crate::error::ConsensusResult<()> {
        self.refuse_set_change_on_profile1()?;
        self.epoch_manager.propose_remove_validator(addr)
    }

    /// Applies the validator changes a synced block carries, staging the
    /// next epoch's set as a live commit would. Refused on Profile 1 (AM5):
    /// the H2-v4 commit and proposal signatures do not bind the changes, so
    /// a peer could attach any list to a block with a valid commit QC. An
    /// empty list changes nothing on any line.
    pub fn apply_validator_changes_from_sync(
        &mut self,
        changes: &[n42_primitives::consensus::ValidatorChange],
    ) -> crate::error::ConsensusResult<()> {
        if changes.is_empty() && self.vote_rules.profile1 {
            return Ok(());
        }
        self.refuse_set_change_on_profile1()?;
        self.epoch_manager
            .apply_committed_changes_from_sync(changes)
    }

    /// AM50 1c item (i), 3a: the committed set of a carried-forward `epoch`
    /// is now held (a committed change this node recovered): the carried
    /// guess is replaced and the epoch's set is known exactly
    /// ([`crate::EpochManager::settle_carried_epoch`]). A restored QC kept
    /// unverified is re-checked against it at once. Refused on Profile 1
    /// (fixed membership never carries a guess).
    pub fn settle_carried_epoch_set(
        &mut self,
        epoch: u64,
        validators: &[n42_chainspec::ValidatorInfo],
        fault_tolerance: u32,
    ) -> crate::error::ConsensusResult<bool> {
        self.refuse_set_change_on_profile1()?;
        self.with_restore_recheck(|engine| {
            engine
                .epoch_manager
                .settle_carried_epoch(epoch, validators, fault_tolerance)
        })
    }

    /// AM5: a Profile-1 chain runs the genesis validator set for good; a
    /// staged change would only wedge this node's leader views (the H2-v4
    /// proposal cannot carry it), so it is refused where it enters.
    fn refuse_set_change_on_profile1(&self) -> crate::error::ConsensusResult<()> {
        if self.vote_rules.profile1 {
            return Err(ConsensusError::H2V4ValidatorChangesUnsupported);
        }
        Ok(())
    }

    /// Returns the timing from the last committed view.
    pub fn last_committed_view_timing(&self) -> Option<&ViewTiming> {
        self.last_committed_timing.as_ref()
    }

    pub fn is_current_leader(&self) -> bool {
        self.is_leader_for_view(self.round_state.current_view())
    }

    /// Returns the validator index of the current leader.
    pub fn current_leader_index(&self) -> u32 {
        self.leader_index_for_view(self.round_state.current_view())
    }

    /// The validator index of the leader of `view` (the leader schedule).
    pub fn leader_index_of_view(&self, view: u64) -> u32 {
        self.leader_index_for_view(view)
    }

    /// Checks if this node is the leader for a specific view.
    pub fn is_leader_for_view(&self, view: u64) -> bool {
        self.local_validator_index_for_view(view)
            .is_some_and(|index| index == self.leader_index_for_view(view))
    }

    pub fn locked_qc(&self) -> &QuorumCertificate {
        self.round_state.locked_qc()
    }

    /// N1: the blocks this engine authenticated since the last call (see
    /// `verified_block_bindings`), oldest first. The outer node takes them
    /// after each processed message.
    pub fn take_verified_block_bindings(&mut self) -> Vec<(B256, ViewNumber)> {
        std::mem::take(&mut self.verified_block_bindings)
    }

    /// N1: records that `block_hash` is authenticated for `view`. View 0
    /// and the zero hash are the genesis placeholder and are not recorded.
    pub(super) fn note_verified_binding(&mut self, block_hash: B256, view: ViewNumber) {
        const MAX_VERIFIED_BINDINGS: usize = 256;
        if view == 0 || block_hash == B256::ZERO {
            return;
        }
        if self.verified_block_bindings.len() >= MAX_VERIFIED_BINDINGS {
            self.verified_block_bindings.remove(0);
        }
        self.verified_block_bindings.push((block_hash, view));
    }

    /// The last view of the tenure after the one the current view is in.
    /// Blocks of views from the current one to this are "near": only for
    /// them is a block taken before a proposal or certificate names it.
    pub fn near_view_end(&self) -> ViewNumber {
        let tenure = self.leader_schedule.tenure.max(1);
        (self.round_state.current_view() / tenure)
            .saturating_add(2)
            .saturating_mul(tenure)
            .saturating_sub(1)
    }

    /// Profile 1: the leader's signature on a proposal of `view` for
    /// `block_hash` was checked. The first one names its block, at once for a
    /// near view and otherwise when the view becomes near. The justify is not
    /// signed, so whether it holds plays no part.
    pub(super) fn note_signed_proposal(&mut self, view: ViewNumber, block_hash: B256) {
        if !self.vote_rules.profile1 || view < self.round_state.current_view() {
            return;
        }
        self.first_signed_proposals
            .entry(view)
            .or_insert((block_hash, false));
        self.name_near_proposals();
    }

    /// Reports the blocks of the first signed proposals of near views that
    /// were not reported yet.
    fn name_near_proposals(&mut self) {
        let end = self.near_view_end();
        let mut named = Vec::new();
        for (view, (block_hash, reported)) in self.first_signed_proposals.range_mut(..=end) {
            if !std::mem::replace(reported, true) {
                named.push((*block_hash, *view));
            }
        }
        self.proposed_block_bindings.extend(named);
    }

    /// Profile 1: the blocks of first signed proposals that became near since
    /// the last call. A proposal is its leader's word alone, so it names its
    /// block and not the block's parent.
    pub fn take_proposed_block_bindings(&mut self) -> Vec<(B256, ViewNumber)> {
        std::mem::take(&mut self.proposed_block_bindings)
    }

    /// N1: records the block a verified QC certifies.
    pub(super) fn note_verified_qc(&mut self, qc: &QuorumCertificate) {
        self.note_verified_binding(qc.block_hash, qc.view);
        self.keep_certificate_while_abstaining(qc);
        self.keep_commit_while_abstaining(qc);
        self.replace_unchecked_lock(qc);
        // Ruling 60: a commit counts by whatever message it comes.
        if self.may_be_new_commit(qc) {
            self.note_seen_qc(qc);
            self.place_commit(qc);
        }
        self.keep_lock_after_a_fork();
    }

    /// AM38 item 1 (N3): adopts the QCs a late message carries. A message
    /// of a view this node already left is not processed, but its QC may be
    /// above the lock: a late Timeout's high QC, a late PrepareQC, and a
    /// late Proposal's justify and piggybacked PrepareQC. A Timeout's and a
    /// Proposal's count only when the sender's signature holds
    /// ([`Self::signature_refused`]); a PrepareQC has no sender. A late
    /// Decide and a late NewView adopt theirs in `process_decide` and
    /// `process_new_view`. The carrier is below the view, so AM48 1.2 takes
    /// a QC up to the view in place and enters `qc.view + 1` above it.
    pub(super) fn adopt_late_qcs(
        &mut self,
        msg: &ConsensusMessage,
        proof: Option<AuthenticatedVoteProof>,
    ) {
        match msg {
            ConsensusMessage::Timeout(timeout) => {
                if self.qc_may_change_state(&timeout.high_qc) && !self.signature_refused(msg, proof)
                {
                    self.adopt_qc_if_higher(&timeout.high_qc, false);
                }
            }
            ConsensusMessage::PrepareQC(pqc) => {
                if pqc.qc.view == pqc.view && pqc.qc.block_hash == pqc.block_hash {
                    self.adopt_qc_if_higher(&pqc.qc, true);
                }
            }
            ConsensusMessage::Proposal(proposal) => {
                let matters = std::iter::once(&proposal.justify_qc)
                    .chain(proposal.prepare_qc.as_ref())
                    .any(|qc| self.qc_may_change_state(qc));
                if !matters || self.signature_refused(msg, proof) {
                    return;
                }
                self.adopt_qc_if_higher(&proposal.justify_qc, false);
                if let Some(qc) = proposal.prepare_qc.as_ref() {
                    self.adopt_qc_if_higher(qc, true);
                }
            }
            ConsensusMessage::Vote(_)
            | ConsensusMessage::CommitVote(_)
            | ConsensusMessage::Decide(_)
            | ConsensusMessage::NewView(_) => {}
        }
    }

    /// Whether [`Self::adopt_qc_if_higher`] could do anything with `qc`. Asked
    /// before the carrier's signature is checked, so a late message whose QC
    /// is not above the lock, the usual case, costs no pairing.
    pub(super) fn qc_may_change_state(&self, qc: &QuorumCertificate) -> bool {
        // After a restart the lock can be above the view: the QC of the lock
        // itself then still moves the view.
        qc.view > self.round_state.current_view()
            || qc.view > self.round_state.locked_qc().view
            || self.round_state.abstaining()
            || self.may_be_new_commit(qc)
    }

    /// Whether `msg` is a Timeout or a Proposal whose sender's signature does
    /// not hold (or whose sender cannot be its sender). Nothing such a message
    /// carries is used, not even a certificate that would verify by itself: a
    /// forger who copies a real certificate into messages of other members
    /// must not be able to make this node work or move with them.
    ///
    /// `false` when the set of the message's view is not known exactly: the
    /// signature then cannot be judged. A fixed membership (Profile 1) always
    /// knows it.
    pub(super) fn signature_refused(
        &self,
        msg: &ConsensusMessage,
        proof: Option<AuthenticatedVoteProof>,
    ) -> bool {
        let view = match msg {
            ConsensusMessage::Timeout(timeout) => timeout.view,
            ConsensusMessage::Proposal(proposal) => proposal.view,
            _ => return false,
        };
        self.epoch_manager
            .known_validator_set_for_view(view)
            .is_some()
            && !self.carrier_holds(msg, proof)
    }

    /// AM48 1.2, the one adoption rule for a QC carried by a message this
    /// node does not otherwise process for its QC (a late, stale or refused
    /// message, a reported QC below the view). The caller has checked the
    /// signature of the carrier, if it has one. Verifies `qc` (the BLS check
    /// runs only when the QC would change something, so repeated copies cost
    /// nothing) and then, with V the current view:
    ///
    /// - `qc.view <= V`: raises the lock in place when the QC is above it.
    ///   None of these carriers is a verified message for a view above V,
    ///   so a QC of V never moves the node here (n42-52's carrier rule:
    ///   nothing that moves the view is taken from a carrier that is itself
    ///   rejected);
    /// - `qc.view > V`: enters `qc.view + 1` ([`Self::jump_to_verified_qc`]).
    ///
    /// A lock is never taken above the view. An entry whose journal write
    /// fails changes nothing (F8); adoption is liveness only, so errors are
    /// logged, not returned. `prepare_only` limits the check to the prepare
    /// domain (a PrepareQC); otherwise either domain is accepted (a justify
    /// or a high QC).
    pub(super) fn adopt_qc_if_higher(&mut self, qc: &QuorumCertificate, prepare_only: bool) {
        let view = self.round_state.current_view();
        let enters = qc.view > view;
        if qc.view == 0 || (!enters && qc.view <= self.round_state.locked_qc().view) {
            self.keep_commit_while_abstaining(qc);
            if !prepare_only
                && self.may_be_new_commit(qc)
                && self.verify_qc_any_domain_or_known(qc).is_ok()
            {
                self.note_verified_qc(qc);
            }
            return;
        }
        let verified = if prepare_only {
            self.resolve_qc_validator_set(qc).and_then(|set| {
                super::quorum::verify_qc_with_profile(qc, set, self.signing_profile)
            })
        } else {
            self.verify_qc_any_domain_or_known(qc)
        };
        if let Err(error) = verified {
            tracing::debug!(target: "n42::cl::engine", qc_view = qc.view, %error, "ignoring a QC that does not verify");
            return;
        }
        if prepare_only {
            self.note_seen_qc(qc);
        }
        self.note_verified_qc(qc);
        if enters {
            if let Err(error) = self.jump_to_verified_qc(qc, view, QcDomain::Unknown) {
                tracing::debug!(target: "n42::cl::engine",
                    view,
                    qc_view = qc.view,
                    %error,
                    "AM48 1.2: the entry on a verified QC did not happen; nothing adopted"
                );
            }
            return;
        }
        tracing::debug!(target: "n42::cl::engine",
            qc_view = qc.view,
            locked_view = self.round_state.locked_qc().view,
            "adopting a verified QC above the lock in place (AM38 item 1, AM48 1.2)"
        );
        self.round_state.update_locked_qc(qc);
    }

    /// AM35: the highest lock already made durable by `record_lock` (after
    /// its block was made durable). Snapshots persist this, never the
    /// in-memory [`Self::locked_qc`], so a restart can only adopt a lock
    /// whose block this node can re-import.
    pub fn durable_locked_qc(&self) -> &QuorumCertificate {
        &self.durable_locked_qc
    }

    /// AM35: after a commit, raise the durable lock to the CommitQC when it is
    /// higher. A node that imports slowly may hold its R2 votes for several
    /// views while the others commit; without this its durable lock stays
    /// behind `last_committed_qc` and every snapshot is refused
    /// (`last_committed_qc.view > locked_qc.view`).
    ///
    /// The CommitQC is a safe durable lock even when this node never
    /// journalled the block: it carries 2f+1 R2 votes, and every R2 voter
    /// made the block durable before signing, so after a whole-set power loss
    /// at least 2f+1 members can re-import and serve it. `Round::commit`
    /// already treats the CommitQC as the in-memory lock.
    ///
    /// A commit that conflicts with the committed head never becomes the durable
    /// lock; one not decided yet only if a committed head is known from any source, or
    /// genesis is it, else once it is decided (`retry_pending_committed_heads`). A restart
    /// keeps that head or a higher one whose header is here, and the undecided one waits
    /// for its header; without any nothing would show the conflict.
    /// Until then the durable lock and the snapshot stay as they are.
    pub(super) fn advance_durable_lock_on_commit(&mut self, commit_qc: &QuorumCertificate) {
        if self.record_committed_head_on_commit(commit_qc) {
            self.raise_durable_lock(commit_qc);
        } else {
            tracing::warn!(
                target: "n42::am35",
                view = commit_qc.view,
                block_hash = %commit_qc.block_hash,
                "the CommitQC is not the durable lock: it conflicts with the committed head, or \
                 it is undecided and no committed head is known"
            );
        }
    }

    /// Before the lock file takes `commit_qc`, the committed head and the waiting commits
    /// are on disk elsewhere: it may be the only place that names one of them. A marker
    /// that cannot be written leaves the lock file as it is; that is tried again, and votes
    /// wait meanwhile.
    pub(super) fn raise_durable_lock(&mut self, commit_qc: &QuorumCertificate) {
        let diverged = self.committed_head.diverged();
        self.committed_head.keep_waiting();
        // What an unread file held is compared now: after a found fork the lock stays.
        if !diverged && self.committed_head.diverged() {
            return;
        }
        if self.committed_head_on_disk(commit_qc.view).is_err() {
            return;
        }
        if commit_qc.view <= self.durable_locked_qc.view {
            return;
        }
        let ext = self.durable_lock_ext(commit_qc);
        match self.vote_log.record_lock_ext(commit_qc, ext.as_ref()) {
            Ok(()) => self.durable_locked_qc = commit_qc.clone(),
            Err(error) => tracing::warn!(
                target: "n42::am35",
                view = commit_qc.view,
                %error,
                "could not persist the CommitQC as the durable lock"
            ),
        }
    }

    /// [`Self::mark_committed_head`] before the lock file takes a certificate for a view
    /// above it.
    fn committed_head_on_disk(&mut self, for_view: ViewNumber) -> ConsensusResult<()> {
        match self.committed_head.committed_qc() {
            Some(head) if for_view > head.view => self.mark_committed_head(),
            _ => Ok(()),
        }
    }

    /// With no marker file, or one of a lower view, writes the committed head's own
    /// certificate as the marker. One that cannot be read stays. A failure is an ERROR line
    /// once a minute.
    fn mark_committed_head(&mut self) -> ConsensusResult<()> {
        let Some(head) = self.committed_head.committed_qc() else {
            return Ok(());
        };
        if self.marker_seen_for.is_some_and(|view| view >= head.view) {
            return Ok(());
        }
        if self.vote_log.lacks_committed_head(head.view)
            && let Err(error) = self.vote_log.record_committed_head(&head)
        {
            let minute = std::time::Duration::from_secs(60);
            if self.marker_error_at.is_none_or(|at| at.elapsed() >= minute) {
                self.marker_error_at = Some(Instant::now());
                tracing::error!(
                    target: "n42::cl::committed_head",
                    view = head.view,
                    block_hash = %head.block_hash,
                    %error,
                    "could not write the marker of the committed head: no later lock is written, votes \
                     that need one wait and the head's commit is not carried out; they go on \
                     by themselves once it is written; no restart is needed"
                );
            }
            return Err(error);
        }
        self.marker_seen_for = Some(head.view);
        Ok(())
    }

    /// devlog-283: write the committed-head marker C for a CommitQC this
    /// node commits. Monotone: a CommitQC at or below the last marker view
    /// writes nothing. A failed write is fail-closed: the node stops voting
    /// and proposing for good (it never continues on the old marker).
    /// Returns whether the commit may become the durable lock now.
    fn record_committed_head_on_commit(&mut self, commit_qc: &QuorumCertificate) -> bool {
        self.tell_lock();
        if commit_qc.view <= self.committed_head_view {
            // Below C: offered when its certificate was noted
            // (`note_verified_qc`), and placed by headers.
            return !self.committed_head.diverged() || self.committed_head.divergence_durable();
        }
        // devlog-283 point 3: a verified commit that does not extend C never
        // overwrites the marker; the resolver has recorded the divergence.
        // 12-17 ruling: one whose relation to C is not decided yet is held
        // pending by the resolver; the marker is not written and C does not
        // move until it is decided (`retry_pending_committed_heads`).
        match self.committed_head.admit_commit(commit_qc) {
            crate::committed_head::CommitAdmission::Extends => {}
            crate::committed_head::CommitAdmission::Conflict => {
                tracing::warn!(
                    target: "n42::cl::committed_head",
                    view = commit_qc.view,
                    block_hash = %commit_qc.block_hash,
                    "verified commit conflicts with the committed head: marker kept (devlog-283)"
                );
                self.committed_head.divergence_durable();
                return false;
            }
            crate::committed_head::CommitAdmission::Pending => {
                // Before the first commit the next start compares it with genesis.
                return self.next_start_compares_the_lock();
            }
            crate::committed_head::CommitAdmission::Settled => return true,
        }
        match self.vote_log.record_committed_head(commit_qc) {
            Ok(()) => {
                self.committed_head_view = commit_qc.view;
                self.marker_seen_for = Some(commit_qc.view);
                // The marker names it or a later one now.
                (self.unmarked_commit, self.marker_is_known) = (None, None);
                self.committed_head
                    .advance(commit_qc.block_hash, commit_qc.view);
            }
            Err(error) => {
                // Tried again with the commit; the line comes once a minute.
                if self.round_state.fail_commit_marker(error.to_string()) {
                    tracing::error!(
                        target: "n42::cl::committed_head",
                        view = commit_qc.view,
                        block_hash = %commit_qc.block_hash,
                        %error,
                        "could not write the committed-head marker; this node signs no vote \
                         and no proposal until restarted (devlog-283)"
                    );
                }
            }
        }
        true
    }

    /// Repeats, once a minute, that a failed marker write stopped the votes. Returns
    /// whether it did.
    pub(super) fn tell_failed_marker(&mut self) -> bool {
        let Some(error) = self.round_state.commit_marker_error_due() else {
            return false;
        };
        tracing::error!(
            target: "n42::cl::committed_head",
            error,
            "a write of the committed-head marker failed; this node signs no vote and no \
             proposal until restarted, also when a later write succeeds (devlog-283)"
        );
        true
    }

    /// 12-17 ruling: decide the pending commits again from the links known
    /// now and write the marker for each one that extends C (lowest view
    /// first). Runs before every committed-head verdict at a vote site, on
    /// the re-check tick and after an import or check.
    pub(super) fn retry_pending_committed_heads(&mut self) {
        // A second turn places the lower ones against a C that moved.
        for _ in 0..2 {
            self.tell_lock();
            let ready = self.committed_head.redecide_pending();
            self.keep_lock_after_a_fork();
            self.raise_lock_to_known_commit();
            if ready.is_empty() {
                break;
            }
            let mut locks = None;
            for commit_qc in ready {
                // The durable lock does not go above the lock in memory.
                if self.record_committed_head_on_commit(&commit_qc)
                    && commit_qc.view <= self.round_state.locked_qc().view
                {
                    locks = Some(commit_qc.clone());
                }
                // Placed by its header: it is C, and holds the marker against a commit
                // beside it. `commit_late` commits it when the event ends and its block
                // is here, unless the event's own commit covers it.
                if self.committed_head.committed_view() == Some(commit_qc.view) {
                    self.late_commits.push(commit_qc);
                }
            }
            // Written once, for the highest of them.
            if let Some(commit_qc) = locks {
                self.raise_durable_lock(&commit_qc);
            }
        }
        self.committed_head.keep_waiting();
    }

    /// Commits the certificates that became the committed head outside a Decide or
    /// this node's own commit votes: the last commit moves and the node is told. No
    /// vote, no view, phase or timer; the timeout count only by a commit of the
    /// present view. Called at the end of every entry point, never inside a Decide,
    /// whose own commit comes first. Many may wait, so an event that can commit none
    /// walks no headers, writes nothing and asks the execution layer for one block.
    pub(super) fn commit_late(&mut self) {
        if let Some(qc) = self.committed_head.take_placed() {
            self.unmarked_commit = Some(qc.clone());
            self.late_commits.push(qc);
        }
        self.mark_placed_commit();
        if self.late_commits.is_empty() {
            return;
        }
        let mut commits = std::mem::take(&mut self.late_commits);
        commits.sort_by_key(|qc| qc.view);
        // The last commit is never above the lock.
        let lock = self.round_state.locked_qc().view;
        let below_lock = commits.partition_point(|qc| qc.view <= lock);
        let Some(highest) = commits[..below_lock].last().cloned() else {
            self.late_commits = commits;
            return;
        };
        // They are one chain. So the answer for the highest one holds for all: a fork may
        // have been found since it was placed, and at a start not every source is compared
        // yet. It is asked at most once, when something can move.
        let mut placed = None;
        // And below a block that was imported all are here, and with one that is missing
        // the ones above it are not.
        let imported = commits[..below_lock]
            .iter()
            .rposition(|qc| self.imported_blocks.contains(&qc.block_hash));
        let mut next = 0;
        while let Some(qc) = commits[..below_lock].get(next) {
            let last = self.round_state.last_committed_qc().view;
            if qc.view <= last {
                next += 1;
                continue;
            }
            // The block is asked for, whatever else the commit waits for.
            if imported.is_none_or(|imported| next > imported)
                && !self.vote_log.block_is_durable(qc.block_hash)
            {
                self.commit_without_block = Some((highest.block_hash, highest.view));
                break;
            }
            // Not carried out before the marker names it or a later one.
            if self
                .unmarked_commit
                .as_ref()
                .is_some_and(|marked| marked.view > last && marked.view <= qc.view)
            {
                break;
            }
            // Not committed without its output; a full channel ends the turn.
            let Ok(slot) = self.reserve_output("CommittedLate") else {
                break;
            };
            match *placed
                .get_or_insert_with(|| self.committed_head.on_committed_chain(highest.block_hash))
            {
                Some(true) => {}
                Some(false) => {
                    next = below_lock;
                    break;
                }
                None => break,
            }
            let qc = qc.clone();
            next += 1;
            tracing::info!(target: "n42::cl::committed_head",
                view = qc.view,
                block_hash = %qc.block_hash,
                current_view = self.round_state.current_view(),
                "committing the block of a verified CommitQC that came late");
            self.round_state.commit_late(qc.clone());
            self.committed_head.note_carried_out(&qc);
            slot.send(EngineOutput::CommittedLate {
                view: qc.view,
                block_hash: qc.block_hash,
                commit_qc: qc,
            });
        }
        self.late_commits = commits.split_off(next);
    }

    /// Writes the marker for a committed head that the resolver placed by itself: at a
    /// start from any source, or from the headers below the stored head. Only when every
    /// source not above it is compared, because the old marker is one of them. A marker
    /// that is there and cannot be read, or does not verify, says nothing about what it
    /// held: it stays until a new commit takes its place. A failed write is tried again.
    fn mark_placed_commit(&mut self) {
        let Some(qc) = self
            .unmarked_commit
            .clone()
            .filter(|_| self.marker_is_known != Some(false))
        else {
            return;
        };
        match self.committed_head.on_committed_chain(qc.block_hash) {
            Some(true) if self.committed_head.compares_sources() => return,
            Some(true) => {}
            Some(false) => {
                self.unmarked_commit = None;
                return;
            }
            None => return,
        }
        if self.marker_is_known.is_none() {
            self.marker_is_known = Some(match self.vote_log.committed_head() {
                Ok(marker) => marker.is_none_or(|marker| self.verifies_as_commit(&marker)),
                Err(_) => false,
            });
        }
        if self.marker_is_known == Some(true)
            && self.mark_committed_head().is_ok()
            && !self.vote_log.lacks_committed_head(qc.view)
        {
            self.unmarked_commit = None;
        }
    }

    /// Whether the commit of `block` in `view` was announced already.
    pub(super) fn commit_is_announced(&self, view: ViewNumber, block: B256) -> bool {
        let last = self.round_state.last_committed_qc();
        view > 0 && (last.view, last.block_hash) == (view, block)
    }

    /// Whether this node has `block` itself, not only its header: imported in this run,
    /// or durable in the journal or the execution layer.
    pub(super) fn block_is_here(&self, block: B256) -> bool {
        self.imported_blocks.contains(&block) || self.vote_log.block_is_durable(block)
    }

    /// AM35: the R2 prologue shared by the follower commit vote and the
    /// leader self-vote: make the voted block (and the locked block, should
    /// it differ) durable, then the lock, then the R2 vote-log record. Returns
    /// `Ok(Some(missing))` when block data is not here yet: nothing was
    /// written and the caller holds the vote.
    ///
    /// On success it emits the fixed AM35 line (target `n42::am35`, message
    /// "commit vote released after durable lock") that external kill tools
    /// match; the caller signs and sends the R2 vote right after. `role` is
    /// "follower" or "leader".
    ///
    /// Every caller checks `may_commit_vote_in` first, which includes the
    /// E7a refusal after a Timeout in `view`; `record_commit_vote` asserts it
    /// again in debug builds.
    pub(super) fn persist_before_commit_vote(
        &mut self,
        view: ViewNumber,
        block_hash: B256,
        role: &'static str,
    ) -> ConsensusResult<Option<B256>> {
        let started = Instant::now();
        // v1.4 entry record: durable before the lock, the R2 watermark and
        // the CommitVote signature.
        self.ensure_view_entry_durable(view)?;
        let lock = self.round_state.locked_qc().clone();
        let mut targets = vec![block_hash];
        if lock.block_hash != block_hash && lock.view > 0 {
            targets.push(lock.block_hash);
        }
        for hash in targets {
            if let crate::BlockDurability::Unavailable { missing } =
                self.vote_log.ensure_block_durable(view, hash)?
            {
                return Ok(Some(missing));
            }
        }
        // The lock file may be the only place that names the committed head.
        self.committed_head_on_disk(view)?;
        let ext = self.durable_lock_ext(&lock);
        self.vote_log.record_lock_ext(&lock, ext.as_ref())?;
        if lock.view > self.durable_locked_qc.view {
            self.durable_locked_qc = lock;
        }
        self.round_state.record_commit_vote(view);
        self.vote_log.record_commit_vote(view)?;
        self.view_timing.r2_persist_us = Some(started.elapsed().as_micros() as u64);
        // Stable text: the mixed-gate kill tool (E9) regex-matches this line.
        tracing::info!(
            target: "n42::am35",
            view,
            block_hash = %block_hash,
            // Debug renders the quoted form `role="follower"`.
            role = ?role,
            "commit vote released after durable lock"
        );
        Ok(None)
    }

    pub fn last_committed_qc(&self) -> &QuorumCertificate {
        self.round_state.last_committed_qc()
    }

    pub fn consecutive_timeouts(&self) -> u32 {
        self.round_state.consecutive_timeouts()
    }

    pub fn last_voted_view(&self) -> u64 {
        self.round_state.last_voted_view()
    }

    pub fn last_commit_voted_view(&self) -> u64 {
        self.round_state.last_commit_voted_view()
    }

    /// The highest view this node has sent a Timeout in (E7a).
    pub fn last_timeout_view(&self) -> u64 {
        self.round_state.last_timeout_view()
    }

    /// E7a: restores the journalled timeout view after a restart. The node
    /// casts no Round-1 vote and no CommitVote in a view at or below it. Call
    /// before the engine processes its first event; the floor only rises.
    pub fn set_timeout_floor(&mut self, view: ViewNumber) {
        self.round_state.record_timeout(view);
    }

    /// Restores the back-off count's provenance after a restart, before the
    /// first event. `snapshot_count_view` is the loaded snapshot's
    /// `timeout_count_view` (the last counted timer expiry its `c`
    /// includes; 0 for older snapshots), `None` when no snapshot was loaded
    /// (fresh start): then a leftover `journal` is ignored and `c` stays 0.
    /// `journal` is the timeout-count journal's `(view, c)`, written before
    /// Timeout(view) was signed.
    ///
    /// The journal wins only when it is newer than what the snapshot
    /// reflects (`view > snapshot_count_view`) and not older than the
    /// restored view (a record below it predates the snapshot's view and is
    /// stale, e.g. next to an older-format snapshot). The view timer is
    /// re-armed with the resulting count. Returns whether the journal was
    /// used. Liveness only: no vote, lock, floor or TC rule reads `c`.
    pub fn restore_timeout_count(
        &mut self,
        snapshot_count_view: Option<ViewNumber>,
        journal: Option<(ViewNumber, u32)>,
    ) -> bool {
        let current = self.round_state.current_view();
        let snapshot_count = self.round_state.consecutive_timeouts();
        // No snapshot: no count record either.
        let journal = snapshot_count_view.and(journal);
        let snapshot_count_view = snapshot_count_view.unwrap_or(0);
        let (view, count, used) = match journal {
            Some((view, count)) if view > snapshot_count_view && view >= current => {
                (view, count.min(MAX_RECOVERED_CONSECUTIVE_TIMEOUTS), true)
            }
            _ => (snapshot_count_view, snapshot_count, false),
        };
        self.round_state.restore_timeout_count(view, count);
        if used {
            tracing::info!(target: "n42::cl::engine",
                view = current,
                timeout_view = view,
                snapshot_count,
                consecutive_timeouts = count,
                "restored the back-off count journalled with the last Timeout"
            );
        }
        // Re-armed either way: the vote rules (back-off group, Profile 1)
        // may have been set after the constructor armed the view.
        self.arm_restart_timer(current);
        used
    }

    /// The view of the last timer expiry counted into the back-off count
    /// (persisted with the snapshot).
    pub fn counted_timeout_view(&self) -> ViewNumber {
        self.round_state.counted_timeout_view()
    }

    /// AM38 item 9: after a restart this node does not propose in a view at
    /// or below its persisted current view. The node calls this with the
    /// snapshot's `current_view` when it restores an engine from it; the
    /// floor only rises.
    pub fn set_proposal_floor(&mut self, view: ViewNumber) {
        self.proposal_floor = self.proposal_floor.max(view);
    }

    /// AM38 item 9: the highest view this node refuses to propose in.
    pub fn proposal_floor(&self) -> ViewNumber {
        self.proposal_floor
    }

    /// Records the justify view behind a Round-1 vote as `send_vote` does,
    /// for outer-node tests that inject a vote output without driving a
    /// proposal through the engine.
    #[doc(hidden)]
    pub fn note_round1_vote_justify_view(
        &mut self,
        view: ViewNumber,
        block_hash: B256,
        justify_view: ViewNumber,
    ) {
        self.round1_vote_justify_views
            .insert(view, (block_hash, justify_view));
    }

    /// AM38 item 6: the justify view of the proposal behind the Round-1 vote
    /// this engine emitted for `(view, block_hash)`, when that vote came from
    /// a pending (execution-gated) proposal.
    pub fn round1_vote_justify_view(
        &self,
        view: ViewNumber,
        block_hash: &B256,
    ) -> Option<ViewNumber> {
        self.round1_vote_justify_views
            .get(&view)
            .filter(|(hash, _)| hash == block_hash)
            .map(|(_, justify_view)| *justify_view)
    }

    /// Whether an R2 vote for `block_hash` is held in the current view (for
    /// this node's execution or for the block's durability).
    pub fn holds_commit_vote_for(&self, block_hash: B256) -> bool {
        self.held_commit_vote_block() == Some(block_hash)
    }

    /// The block of the R2 vote held in the current view, if any. Staging
    /// block data (the block's own or a missing ancestor's) is a reason to
    /// retry it with [`ConsensusEvent::BlockDataStaged`].
    pub fn held_commit_vote_block(&self) -> Option<B256> {
        let view = self.round_state.current_view();
        if let Some((held_view, block_hash)) = self.held_self_commit_vote
            && held_view == view
        {
            return Some(block_hash);
        }
        self.held_prepare_qc
            .as_ref()
            .filter(|held| held.view == view)
            .map(|held| held.block_hash)
    }

    // ── Event processing ──

    /// Processes a consensus event and generates outputs.
    pub fn process_event(&mut self, event: ConsensusEvent) -> ConsensusResult<()> {
        let kind = match &event {
            ConsensusEvent::Message(_) => "message",
            ConsensusEvent::BlockReady(..) => "block_ready",
            ConsensusEvent::BlockImported(_) | ConsensusEvent::BlockImportedWithParent { .. } => {
                "block_imported"
            }
            ConsensusEvent::BlockChecked { .. } => "block_checked",
            ConsensusEvent::BlockRefused(_) => "block_refused",
            ConsensusEvent::BlockDataStaged(_) => "block_data_staged",
        };
        let _span = tracing::info_span!(
            target: "n42.cl.consensus.event",
            "process_event",
            view = self.round_state.current_view(),
            kind = kind,
        )
        .entered();
        self.check_signing_profile()?;
        // AM50 item 3a: re-check a lock or CommitQC unverified at restore
        // before and after every event (an epoch staged or entered, or the
        // changes-hash cache filled); a failed check stops the node.
        self.recheck_unverified_at_restore()?;
        let result = match event {
            ConsensusEvent::Message(msg) => self.process_message(msg),
            ConsensusEvent::BlockReady(block_hash, tx_root_hash) => {
                self.on_block_ready(block_hash, tx_root_hash)
            }
            ConsensusEvent::BlockImported(block_hash) => self.on_block_imported(block_hash, None),
            ConsensusEvent::BlockImportedWithParent {
                block_hash,
                parent_hash,
            } => self.on_block_imported(block_hash, Some(parent_hash)),
            ConsensusEvent::BlockChecked {
                block_hash,
                parent_hash,
            } => self.on_block_checked(block_hash, parent_hash),
            ConsensusEvent::BlockRefused(block_hash) => {
                self.on_block_refused(block_hash);
                Ok(())
            }
            ConsensusEvent::BlockDataStaged(block_hash) => self.on_block_data_staged(block_hash),
        };
        self.recheck_unverified_at_restore()?;
        self.commit_late();
        self.try_end_abstention();
        result
    }

    /// A Timeout whose sender signature the caller checked off the consensus
    /// loop (the AM42 transport's receiver).
    ///
    /// Contract: the caller must have verified `timeout.signature` over the
    /// H2-v4 timeout signing message of `timeout.view` under `public_key`,
    /// and must pass the same `timeout` it verified. The proof binds the
    /// sender index, the view and the signature bytes of that Timeout, so
    /// the engine skips its own signature check only for exactly that
    /// message, only on H2-v4 signing, and only while `public_key` is the
    /// sender's key in the Timeout's view; in every other case it checks as
    /// for any Timeout. The embedded certificates are verified as always.
    pub fn timeout_checked_off_loop(
        &self,
        timeout: n42_primitives::consensus::TimeoutMessage,
        public_key: [u8; 48],
    ) -> AuthenticatedConsensusMessage {
        AuthenticatedConsensusMessage {
            proof: AuthenticatedVoteProof::Timeout {
                signer: timeout.sender,
                view: timeout.view,
                public_key,
                signature: timeout.signature.to_bytes(),
            },
            message: ConsensusMessage::Timeout(timeout),
        }
    }

    /// Whether `timeout`'s sender signature holds under `pk`: by the
    /// caller's off-loop check when `proof` names exactly this Timeout
    /// (sender, view, signature bytes) and key, otherwise checked here.
    pub(super) fn timeout_signature_holds(
        &self,
        pk: &n42_primitives::BlsPublicKey,
        timeout: &n42_primitives::consensus::TimeoutMessage,
        proof: Option<AuthenticatedVoteProof>,
    ) -> bool {
        // The off-loop check is the H2-v4 timeout domain's; another signing
        // profile always checks here.
        if let Some(AuthenticatedVoteProof::Timeout {
            signer,
            view,
            public_key,
            signature,
        }) = proof
            && matches!(self.signing_profile, ConsensusSigningProfile::H2V4(_))
            && signer == timeout.sender
            && view == timeout.view
            && signature == timeout.signature.to_bytes()
            && public_key == pk.to_bytes()
        {
            return true;
        }
        let msg = self.signing_profile.timeout_message(timeout.view);
        self.signing_profile
            .verify_single(pk, &msg, &timeout.signature)
    }

    /// Timeouts of `view` held in the current view's collector or a future
    /// view's collector.
    pub fn timeouts_held(&self, view: u64) -> usize {
        match &self.timeout_collector {
            Some(collector) if collector.view() == view => collector.timeout_count(),
            _ => self
                .future_timeout_collectors
                .get(&view)
                .map_or(0, TimeoutCollector::timeout_count),
        }
    }

    /// Whether the engine keeps a Timeout of `view` from `sender`: in the
    /// current view's collector, a future view's collector or the future
    /// buffer, or the view is already behind the engine (the Timeout was
    /// used or is stale). The AM42 delivered set is filled only then.
    pub fn keeps_timeout(&self, view: u64, sender: u32) -> bool {
        if view < self.round_state.current_view() {
            return true;
        }
        if self
            .timeout_collector
            .as_ref()
            .is_some_and(|collector| collector.view() == view && collector.holds(sender))
        {
            return true;
        }
        if self
            .future_timeout_collectors
            .get(&view)
            .is_some_and(|collector| collector.holds(sender))
        {
            return true;
        }
        self.future_msg_buffer
            .iter()
            .any(|(buffered_view, message)| {
                *buffered_view == view
                    && matches!(message, ConsensusMessage::Timeout(t) if t.sender == sender)
            })
    }

    /// Processes an exact Vote/CommitVote message authenticated by
    /// [`Self::authenticate_vote_batch`] without repeating its pairing.
    pub fn process_authenticated_message(
        &mut self,
        authenticated: AuthenticatedConsensusMessage,
    ) -> ConsensusResult<()> {
        self.check_signing_profile()?;
        // AM50 item 3a on the main message path (second review N2).
        self.with_restore_recheck(|engine| {
            engine.process_message_inner(authenticated.message, Some(authenticated.proof))
        })
    }

    // ── Message dispatch ──

    fn process_message(&mut self, msg: ConsensusMessage) -> ConsensusResult<()> {
        self.process_message_inner(msg, None)
    }

    fn process_message_inner(
        &mut self,
        msg: ConsensusMessage,
        authenticated_proof: Option<AuthenticatedVoteProof>,
    ) -> ConsensusResult<()> {
        if let Some(view) = crate::void_views::in_message(&msg) {
            crate::void_views::note_refused(view, &"a consensus message");
            return Err(crate::error::ConsensusError::VoidView { view });
        }
        // What the message shows counts also when it is refused, dropped or
        // buffered below.
        if self.watches_own_key() || self.round_state.abstaining() {
            self.note_own_message(&msg);
            self.note_own_key_in_message(&msg);
        }
        if !self.round_state.abstaining() {
            return self.process_message_by_view(msg, authenticated_proof);
        }
        let carried = self.certificates_ahead(&msg);
        let result = self.process_message_by_view(msg, authenticated_proof);
        self.note_certificates(&carried);
        result
    }

    fn process_message_by_view(
        &mut self,
        msg: ConsensusMessage,
        authenticated_proof: Option<AuthenticatedVoteProof>,
    ) -> ConsensusResult<()> {
        // AM36 item 5, before the view is looked at: a proposal whose justify
        // QC is not for an earlier view is refused whichever view it names,
        // ahead of the QC jump, the late-QC adoption and the buffering below.
        if let ConsensusMessage::Proposal(ref proposal) = msg {
            self.refuse_justify_not_below_view(proposal)?;
        }
        let msg_view = Self::message_view(&msg);
        let current_view = self.round_state.current_view();

        // Buffer messages for future views (within window) instead of rejecting them.
        // Decide and NewView are always exempt — they carry quorum proofs and handle
        // their own view logic. A Timeout is deliberately NOT exempt: one validator's
        // signed timeout is not a quorum proof and therefore may only be buffered.
        if let Some(view) = msg_view {
            let is_exempt = matches!(
                msg,
                ConsensusMessage::Decide(_) | ConsensusMessage::NewView(_)
            );

            if view > current_view && !is_exempt {
                if view <= current_view.saturating_add(FUTURE_VIEW_WINDOW) {
                    // P2P-OPEN row 2 (cost): a byte-identical copy of a
                    // buffered proposal is dropped before any verification
                    // (QC jump, carrier, justify, piggybacked QC): it adds
                    // nothing the kept copy does not carry.
                    if let ConsensusMessage::Proposal(ref proposal) = msg
                        && self.buffers_identical_proposal(view, proposal)
                    {
                        tracing::trace!(target: "n42::cl::engine", view,
                            "dropping a byte-identical copy of a buffered future proposal");
                        return Ok(());
                    }
                    if let ConsensusMessage::Timeout(ref timeout) = msg
                        && self.collect_future_timeout(timeout.clone(), authenticated_proof)?
                    {
                        return Ok(());
                    }
                    // A future message inside the buffering window may still
                    // carry a quorum-authenticated QC. Use that proof to catch
                    // up to exactly qc.view+1 before buffering. This preserves
                    // the S2 rule (the single sender's msg_view never controls
                    // the jump) and lets a lagging next leader reach the timeout
                    // view, request missing blocks, and form the recovery TC.
                    if self.try_qc_view_jump(&msg, view, authenticated_proof)? {
                        let new_current = self.round_state.current_view();
                        if view == new_current {
                            return self.dispatch_message(msg, authenticated_proof);
                        }
                        if view > new_current
                            && view <= new_current.saturating_add(FUTURE_VIEW_WINDOW)
                        {
                            self.buffer_future_message(view, msg, false)?;
                        }
                        return Ok(());
                    }
                    return self.buffer_future_message(view, msg, true);
                }

                // Beyond FUTURE_VIEW_WINDOW: attempt QC-based view jump.
                if self.try_qc_view_jump(&msg, view, authenticated_proof)? {
                    let new_current = self.round_state.current_view();
                    if view == new_current {
                        return self.dispatch_message(msg, authenticated_proof);
                    }
                    if view > new_current && view <= new_current.saturating_add(FUTURE_VIEW_WINDOW)
                    {
                        self.buffer_future_message(view, msg, false)?;
                    }
                }
                return Ok(());
            }
        }

        // Silently discard stale messages (view < current_view).
        // With GossipSub multi-path delivery, messages may arrive via multiple mesh routes;
        // after the first copy advances our view, subsequent copies are dropped early.
        // Decide and NewView are exempt as they handle past-view logic internally.
        if let Some(view) = msg_view
            && view < current_view
            && !matches!(
                msg,
                ConsensusMessage::Decide(_) | ConsensusMessage::NewView(_)
            )
        {
            // Evidence only: a late message never reaches a collector.
            self.note_late_message(&msg, authenticated_proof)?;
            // AM38 item 1 (N3): a late message's QC may still be above the
            // lock; verify the sender's signature, then the QC, and adopt it.
            self.adopt_late_qcs(&msg, authenticated_proof);
            if let ConsensusMessage::Timeout(ref timeout) = msg {
                self.answer_late_timeout(timeout, authenticated_proof)?;
            }
            if let ConsensusMessage::Proposal(ref proposal) = msg
                && self.recover_late_committed_proposal(proposal)?
            {
                return Ok(());
            }
            tracing::trace!(target: "n42::cl::engine", current_view, msg_view = view, "discarding stale consensus message");
            return Ok(());
        }

        self.dispatch_message(msg, authenticated_proof)
    }

    fn dispatch_message(
        &mut self,
        msg: ConsensusMessage,
        authenticated_proof: Option<AuthenticatedVoteProof>,
    ) -> ConsensusResult<()> {
        match msg {
            ConsensusMessage::Proposal(p) => self.process_proposal(p),
            ConsensusMessage::Vote(v)
                if authenticated_proof
                    == Some(AuthenticatedVoteProof::Vote { signer: v.voter }) =>
            {
                self.process_verified_vote(v)
            }
            ConsensusMessage::Vote(v) => self.process_vote(v),
            ConsensusMessage::CommitVote(cv) => {
                let domain_is_current = matches!(
                    authenticated_proof,
                    Some(AuthenticatedVoteProof::CommitVote {
                        signer,
                        validator_changes_hash,
                    }) if signer == cv.voter
                        && validator_changes_hash == self.cached_changes_hash(&cv.block_hash)
                );
                if domain_is_current {
                    self.process_verified_commit_vote(cv)
                } else {
                    self.process_commit_vote(cv)
                }
            }
            ConsensusMessage::PrepareQC(pqc) => self.process_prepare_qc(pqc),
            ConsensusMessage::Timeout(t) => self.process_timeout_with(t, authenticated_proof),
            ConsensusMessage::NewView(nv) => self.process_new_view(nv),
            ConsensusMessage::Decide(d) => self.process_decide(d),
        }
    }

    fn message_view(msg: &ConsensusMessage) -> Option<ViewNumber> {
        match msg {
            ConsensusMessage::Proposal(p) => Some(p.view),
            ConsensusMessage::Vote(v) => Some(v.view),
            ConsensusMessage::CommitVote(cv) => Some(cv.view),
            ConsensusMessage::PrepareQC(pqc) => Some(pqc.view),
            ConsensusMessage::Timeout(t) => Some(t.view),
            ConsensusMessage::NewView(nv) => Some(nv.view),
            ConsensusMessage::Decide(d) => Some(d.view),
        }
    }

    fn extract_qc_from_message(msg: &ConsensusMessage) -> Option<&QuorumCertificate> {
        match msg {
            ConsensusMessage::Proposal(p) => Some(&p.justify_qc),
            ConsensusMessage::Timeout(t) => Some(&t.high_qc),
            ConsensusMessage::Decide(d) => Some(&d.commit_qc),
            ConsensusMessage::PrepareQC(pqc) => Some(&pqc.qc),
            ConsensusMessage::NewView(nv) => Some(&nv.timeout_cert.high_qc),
            ConsensusMessage::Vote(_) | ConsensusMessage::CommitVote(_) => None,
        }
    }

    /// Attempts a QC-based view jump when a far-future message arrives.
    ///
    /// Extracts and verifies the QC from the message. If valid, jumps to exactly
    /// `qc.view + 1`. `msg_view` is not quorum-authenticated and is used only by
    /// the caller to decide whether the enclosing message can be buffered.
    ///
    /// Safety: A valid QC proves ≥quorum validators reached that view, so
    /// jumping does not violate HotStuff-2 safety. locked_qc only advances.
    fn try_qc_view_jump(
        &mut self,
        msg: &ConsensusMessage,
        msg_view: ViewNumber,
        proof: Option<AuthenticatedVoteProof>,
    ) -> ConsensusResult<bool> {
        let current_view = self.round_state.current_view();

        // Genesis QC (view 0) has no real signatures — skip it.
        let qc = match Self::extract_qc_from_message(msg) {
            Some(qc) if qc.view > 0 => qc,
            _ => return Ok(false),
        };

        // The sender's signature first: nothing of a forged message is used.
        if self.signature_refused(msg, proof) {
            tracing::debug!(target: "n42::cl::engine",
                current_view,
                msg_view,
                qc_view = qc.view,
                "not using the QC of a message whose signature fails"
            );
            return Ok(false);
        }

        // Proposal/Timeout/NewView can carry either a prepare QC or a commit QC as
        // their justify/high QC, so the view-jump path must accept both domains.
        // For Decide we know the exact changes_hash from the message; for others
        // we fall back to ZERO since the proposal is not yet cached on this
        // far-behind node (acceptable: the next regular proposal will retry).
        let verify_result = match msg {
            ConsensusMessage::Decide(decide) => super::quorum::verify_commit_qc_with_profile(
                qc,
                self.validator_set_for_view(qc.view),
                &decide.validator_changes_hash,
                self.signing_profile,
            ),
            ConsensusMessage::PrepareQC(_) => super::quorum::verify_qc_with_profile(
                qc,
                self.validator_set_for_view(qc.view),
                self.signing_profile,
            ),
            ConsensusMessage::Proposal(_)
            | ConsensusMessage::Timeout(_)
            | ConsensusMessage::NewView(_) => self.verify_qc_any_domain_or_known(qc),
            ConsensusMessage::Vote(_) | ConsensusMessage::CommitVote(_) => return Ok(false),
        };
        if let Err(error) = verify_result {
            tracing::debug!(target: "n42::cl::engine",
                current_view,
                msg_view,
                qc_view = qc.view,
                %error,
                "QC view jump failed: invalid QC signature"
            );
            // Profile 1 (E6, E13, AM5): a QC that does not verify against the
            // genesis set is forged, and the message carrying it is refused
            // rather than buffered for a later view (n42-rs refuses it the
            // same way). An unknown set is a gap in this node's history, not
            // the sender's fault, and stays a buffered message.
            if self.vote_rules.profile1 && self.resolve_qc_validator_set(qc).is_ok() {
                return Err(error);
            }
            return Ok(false);
        }
        self.note_verified_qc(qc);
        // AM48 1.2: a QC below the view is taken in place (the carrier's view
        // is not quorum-authenticated and never moves the node by itself).
        if qc.view < current_view {
            self.round_state.update_locked_qc(qc);
            return Ok(false);
        }
        // AM48 1.2 with n42-52's carrier rule: a QC of the current view moves
        // this node to V + 1 only when the carrier itself holds (the
        // proposer's or the Timeout sender's signature; a PrepareQC whose QC
        // is of its own view and block). Otherwise the QC is taken in place
        // and the message is buffered or dropped as before. A QC above the
        // view proves a quorum reached it and jumps from a PrepareQC of any
        // form too (a Timeout or Proposal that fails got no further than the
        // check above).
        if qc.view == current_view && !self.carrier_holds(msg, proof) {
            tracing::debug!(target: "n42::cl::engine",
                current_view,
                msg_view,
                "AM48 1.2: the carrier of a QC of the current view does not hold; taken in place"
            );
            self.round_state.update_locked_qc(qc);
            return Ok(false);
        }
        let domain = match msg {
            ConsensusMessage::Decide(_) => QcDomain::Commit,
            _ => QcDomain::Unknown,
        };
        self.jump_to_verified_qc(qc, msg_view, domain)
    }

    /// Buffers a message of a future view inside the window.
    ///
    /// A Proposal is first checked (`refuse_failing_future_proposal`). Then
    /// (P2P-OPEN row 3, n42-52, swapped justify): a Proposal whose justify
    /// is below the current lock is dropped (it fails the rank rule on
    /// replay anyway), and buffered Proposals the lock has since passed are
    /// dropped with it; copies of one signed proposal (same view, proposer
    /// and block) that differ in their justify are kept at most
    /// [`MAX_FUTURE_PROPOSAL_COPIES`], a new one replacing the copy with the
    /// lowest justify view only when its own is strictly higher, so stale
    /// copies sent ahead of the genuine one cannot push it out. A
    /// copy with the same justify (block and view) is not buffered twice.
    ///
    /// When the buffer is full, `evict_when_full` evicts its lowest-view
    /// entry; otherwise the message is dropped.
    fn buffer_future_message(
        &mut self,
        view: ViewNumber,
        msg: ConsensusMessage,
        evict_when_full: bool,
    ) -> ConsensusResult<()> {
        let checked = self.refuse_failing_future_proposal(&msg)?;
        let mut msg = msg;
        // #169 review L1: a checked copy keeps its piggybacked QC only if it
        // verifies, so a forged one in a first copy cannot stand in for the
        // genuine copy's QC (the duplicate upgrade below compares against it).
        if checked
            && let ConsensusMessage::Proposal(ref mut proposal) = msg
            && let Some(piggybacked) = proposal.prepare_qc.as_ref()
            && !self.piggybacked_qc_verifies(piggybacked)
        {
            tracing::debug!(target: "n42::cl::engine",
                view, qc_view = piggybacked.view,
                "buffering a future proposal without its piggybacked QC, which does not verify"
            );
            proposal.prepare_qc = None;
        }
        if let ConsensusMessage::Proposal(ref proposal) = msg {
            let lock_view = self.round_state.locked_qc().view;
            self.future_msg_buffer.retain(|(_, buffered)| {
                !matches!(buffered, ConsensusMessage::Proposal(p) if p.justify_qc.view < lock_view)
            });
            if proposal.justify_qc.view < lock_view {
                tracing::debug!(target: "n42::cl::engine",
                    view, justify_view = proposal.justify_qc.view, lock_view,
                    "not buffering a future proposal whose justify is below the lock"
                );
                return Ok(());
            }
            // #169 review L3: a copy that could not be checked (another
            // epoch under non-fixed membership, or a set not known yet) is
            // neither deduplicated nor ranked: a bad-signature copy with the
            // genuine justify must not make the genuine copy a "duplicate".
            // Such copies are bounded by the global cap only, as before.
            if !checked {
                return self.push_future_message(view, msg, evict_when_full);
            }
            let justify = (proposal.justify_qc.block_hash, proposal.justify_qc.view);
            let mut duplicate = None;
            let copies: Vec<(usize, ViewNumber)> = self
                .future_msg_buffer
                .iter()
                .enumerate()
                .filter_map(|(index, (buffered_view, buffered))| match buffered {
                    ConsensusMessage::Proposal(p)
                        if *buffered_view == view
                            && p.proposer == proposal.proposer
                            && p.block_hash == proposal.block_hash =>
                    {
                        if (p.justify_qc.block_hash, p.justify_qc.view) == justify {
                            duplicate = Some(index);
                        }
                        Some((index, p.justify_qc.view))
                    }
                    _ => None,
                })
                .collect();
            // The same justify (block and view) again: one buffered copy
            // carries it already. The other unsigned fields do not decide a
            // vote (`tx_root_hash` is never read; every copy's piggybacked
            // QC is only adopted after it verifies), but a copy sent first
            // without the piggybacked QC must not cost the genuine one its
            // QC: a verified higher piggybacked QC replaces the kept one.
            if let Some(index) = duplicate {
                // The kept copy may have been buffered unchecked (its epoch
                // was not current then, L3): one that does not hold now is
                // replaced by this checked copy.
                let kept_holds = match &self.future_msg_buffer[index].1 {
                    ConsensusMessage::Proposal(p) => {
                        matches!(self.check_proposal_carrier(p), Some(Ok(())))
                    }
                    _ => false,
                };
                if !kept_holds {
                    self.future_msg_buffer[index] = (view, msg);
                    return Ok(());
                }
                // This copy's piggybacked QC verified (it was stripped
                // above otherwise). The kept one is compared only if it
                // verifies too (#169 review L1: a forged one in a first copy
                // must not stand in for the genuine QC; it may have been
                // buffered unchecked).
                let upgrade = proposal.prepare_qc.as_ref().filter(|incoming| {
                    let kept = match &self.future_msg_buffer[index].1 {
                        ConsensusMessage::Proposal(p) => p.prepare_qc.clone(),
                        _ => None,
                    };
                    kept.is_none_or(|kept| {
                        kept.view < incoming.view || !self.piggybacked_qc_verifies(&kept)
                    })
                });
                if let Some(qc) = upgrade.cloned()
                    && let ConsensusMessage::Proposal(p) = &mut self.future_msg_buffer[index].1
                {
                    p.prepare_qc = Some(qc);
                }
                return Ok(());
            }
            if copies.len() >= MAX_FUTURE_PROPOSAL_COPIES {
                let Some(&(lowest_index, lowest_view)) =
                    copies.iter().min_by_key(|(_, justify_view)| *justify_view)
                else {
                    return Ok(());
                };
                if proposal.justify_qc.view <= lowest_view {
                    tracing::debug!(target: "n42::cl::engine",
                        view, justify_view = proposal.justify_qc.view,
                        "not buffering another copy of a future proposal: its justify is no newer than the kept copies"
                    );
                    return Ok(());
                }
                self.future_msg_buffer[lowest_index] = (view, msg);
                return Ok(());
            }
        }
        self.push_future_message(view, msg, evict_when_full)
    }

    /// Pushes onto the future buffer under its global cap (when full,
    /// `evict_when_full` evicts the lowest-view entry, else the message is
    /// dropped).
    fn push_future_message(
        &mut self,
        view: ViewNumber,
        msg: ConsensusMessage,
        evict_when_full: bool,
    ) -> ConsensusResult<()> {
        if self.future_msg_buffer.len() >= MAX_FUTURE_MESSAGES {
            if !evict_when_full {
                return Ok(());
            }
            // Evict the oldest (lowest view) entry.
            if let Some(min_idx) = self
                .future_msg_buffer
                .iter()
                .enumerate()
                .min_by_key(|(_, (v, _))| *v)
                .map(|(i, _)| i)
            {
                self.future_msg_buffer.swap_remove(min_idx);
            }
        }
        tracing::debug!(target: "n42::cl::engine",
            current_view = self.round_state.current_view(),
            msg_view = view,
            buffered = self.future_msg_buffer.len(),
            "buffering future-view message"
        );
        self.future_msg_buffer.push((view, msg));
        Ok(())
    }

    /// Whether the future buffer already holds a byte-identical copy of
    /// `proposal` for `view` (no signature or QC is checked here).
    ///
    /// Only for a proposal that is checked at ingress now (its set known,
    /// in the current epoch or with fixed membership). A copy buffered
    /// unchecked while its set was unknown is not deduplicated here: a later
    /// copy, once the set is staged, must still reach the QC jump
    /// (`carrier_rule_unknown_set_does_not_move`).
    fn buffers_identical_proposal(
        &self,
        view: ViewNumber,
        proposal: &n42_primitives::consensus::Proposal,
    ) -> bool {
        if !self.checks_future_proposals_of(view)
            || self
                .epoch_manager
                .known_validator_set_for_view(view)
                .is_none()
        {
            return false;
        }
        let mut encoded: Option<Vec<u8>> = None;
        self.future_msg_buffer
            .iter()
            .any(|(buffered_view, buffered)| {
                let ConsensusMessage::Proposal(kept) = buffered else {
                    return false;
                };
                if *buffered_view != view
                    || kept.proposer != proposal.proposer
                    || kept.block_hash != proposal.block_hash
                {
                    return false;
                }
                let incoming =
                    encoded.get_or_insert_with(|| bincode::serialize(proposal).unwrap_or_default());
                !incoming.is_empty() && bincode::serialize(kept).ok().as_ref() == Some(incoming)
            })
    }

    /// Whether a piggybacked PrepareQC verifies against its view's set
    /// (the check `process_proposal` makes before adopting it).
    fn piggybacked_qc_verifies(&self, qc: &QuorumCertificate) -> bool {
        #[cfg(test)]
        count_verification();
        self.resolve_qc_validator_set(qc)
            .and_then(|set| super::quorum::verify_qc_with_profile(qc, set, self.signing_profile))
            .is_ok()
    }

    /// P2P-OPEN row 2: a future Proposal of the current epoch (or of any
    /// epoch under fixed membership) is checked before it is buffered. A wrong proposer or a bad
    /// signature is refused here, so it never takes a buffer slot (nor
    /// evicts an honest message) to be refused only on replay. A proposal
    /// whose set is not known yet is buffered as before and checked on
    /// replay.
    ///
    /// Returns whether the proposal was checked (its proposer, signature
    /// and justify hold): only a checked copy may be deduplicated or ranked
    /// in the buffer (#169 review L3).
    /// Whether future proposals of `view` are checked at ingress (see
    /// [`Self::refuse_failing_future_proposal`]): its view is in the
    /// current epoch or the membership is fixed.
    fn checks_future_proposals_of(&self, view: ViewNumber) -> bool {
        let epochs = &self.epoch_manager;
        epochs.is_fixed_membership() || epochs.epoch_for_view(view) == epochs.current_epoch()
    }

    fn refuse_failing_future_proposal(&mut self, msg: &ConsensusMessage) -> ConsensusResult<bool> {
        let ConsensusMessage::Proposal(proposal) = msg else {
            return Ok(false);
        };
        // Second review F1 (D2-1): a later changes-carrying Decide in the
        // current epoch re-stages the next set (`commit_pending_changes`),
        // so a proposal of a later epoch checked against the set staged now
        // may be an honest one this node would accept on replay. Refuse at
        // ingress only when its view is in the current epoch or the
        // membership is fixed; otherwise buffer it and check it on replay.
        if !self.checks_future_proposals_of(proposal.view) {
            return Ok(false);
        }
        let Some(checked) = self.check_proposal_carrier(proposal) else {
            return Ok(false);
        };
        if let Err(error) = &checked {
            tracing::debug!(target: "n42::cl::engine",
                view = proposal.view,
                proposer = proposal.proposer,
                %error,
                "refusing a future proposal whose proposer or signature fails (not buffered)"
            );
            return checked.map(|()| false);
        }
        self.note_signed_proposal(proposal.view, proposal.block_hash);
        // P2P-OPEN row 3: copies are ranked by their justify view in the
        // buffer, so the justify is verified before it can rank (a forged
        // high one would otherwise push out the genuine copy).
        if let Err(error) = self.verify_justify(&proposal.justify_qc) {
            tracing::debug!(target: "n42::cl::engine",
                view = proposal.view,
                qc_view = proposal.justify_qc.view,
                %error,
                "refusing a future proposal whose justify does not verify (not buffered)"
            );
            return Err(error);
        }
        if self.vote_rules.profile1 {
            // The justify names the parent, which the proposal does not.
            self.note_verified_qc(&proposal.justify_qc);
        }
        Ok(true)
    }

    /// The proposer and signature checks of `process_proposal`, for a
    /// proposal of any view: `None` when the set of its view is not known
    /// exactly, else the same refusal `process_proposal` would return.
    fn check_proposal_carrier(
        &self,
        proposal: &n42_primitives::consensus::Proposal,
    ) -> Option<ConsensusResult<()>> {
        let set = self
            .epoch_manager
            .known_validator_set_for_view(proposal.view)?;
        #[cfg(test)]
        count_verification();
        let expected = self.leader_in_set(proposal.view, set);
        if proposal.proposer != expected {
            return Some(Err(ConsensusError::InvalidProposer {
                view: proposal.view,
                expected,
                actual: proposal.proposer,
            }));
        }
        let pk = match set.get_public_key(proposal.proposer) {
            Ok(pk) => pk,
            Err(error) => return Some(Err(error)),
        };
        if self.signing_profile.is_gov5()
            && proposal
                .validator_changes
                .as_ref()
                .is_some_and(|changes| !changes.is_empty())
        {
            return Some(Err(ConsensusError::H2V4ValidatorChangesUnsupported));
        }
        let message = self.signing_profile.proposal_message(
            proposal.view,
            proposal.block_hash,
            &proposal.validator_changes,
        );
        if !self
            .signing_profile
            .verify_single(pk, &message, &proposal.signature)
        {
            return Some(Err(ConsensusError::InvalidSignature {
                view: proposal.view,
                validator_index: proposal.proposer,
            }));
        }
        Some(Ok(()))
    }

    /// AM48 1.2, n42-52's carrier rule: whether a future-view message that
    /// carries a QC of the current view holds by itself, so that the QC may
    /// move this node. A Proposal needs the view's leader as proposer and
    /// its signature; a Timeout its sender's signature under the exactly
    /// known set of its view; a PrepareQC (no signature of its own) a QC of
    /// its own view and block. A Decide's QC is commit-domain and decides
    /// the view. Anything else does not hold.
    fn carrier_holds(&self, msg: &ConsensusMessage, proof: Option<AuthenticatedVoteProof>) -> bool {
        match msg {
            ConsensusMessage::Proposal(proposal) => {
                matches!(self.check_proposal_carrier(proposal), Some(Ok(())))
            }
            ConsensusMessage::Timeout(timeout) => {
                let Some(set) = self
                    .epoch_manager
                    .known_validator_set_for_view(timeout.view)
                else {
                    return false;
                };
                set.get_public_key(timeout.sender)
                    .is_ok_and(|pk| self.timeout_signature_holds(pk, timeout, proof))
            }
            // Defence in depth (review M7): in the future-view path a
            // PrepareQC whose QC is of the current view never has its own
            // view (that view is above V), so this check alone already
            // keeps it in place; it is kept explicit so that the rule does
            // not depend on where the caller sits.
            ConsensusMessage::PrepareQC(pqc) => {
                pqc.qc.view == pqc.view && pqc.qc.block_hash == pqc.block_hash
            }
            ConsensusMessage::Decide(_) => true,
            ConsensusMessage::NewView(_)
            | ConsensusMessage::Vote(_)
            | ConsensusMessage::CommitVote(_) => false,
        }
    }

    /// The QC jump for a `qc` already verified and noted: lock on it and
    /// move to `qc.view + 1` when that is ahead of the current view (AM48
    /// 1.2, `T = qc.view + 1`; nothing is signed on entry).
    ///
    /// For `qc.view` equal to the current view V and a QC that is not known
    /// to be commit-domain, this node first casts its CommitVote(V) when it
    /// can be released now ([`Self::commit_vote_before_leaving`], a SHOULD
    /// of AM48 1.2). A commit-domain QC (`domain` = [`QcDomain::Commit`]: a
    /// Decide, a commit-QC pull, the CP1 anchor) casts none.
    ///
    /// The jump is all-or-nothing with respect to the output channel and
    /// the entry journal: every output it emits (SyncRequired, at most one
    /// EpochTransition, ViewChanged) is reserved, and the QC is journalled
    /// as the entry record of `qc.view + 1` (AM48 F8), before any state
    /// changes. A full or closed channel or a failed journal write returns
    /// an error with the engine untouched (view, lock, epoch manager,
    /// timers), and a later message carrying the QC retries the whole
    /// jump. The work does not depend on the jump distance: the epoch
    /// manager moves to the target epoch arithmetically.
    pub(super) fn jump_to_verified_qc(
        &mut self,
        qc: &QuorumCertificate,
        msg_view: ViewNumber,
        domain: QcDomain,
    ) -> ConsensusResult<bool> {
        let current_view = self.round_state.current_view();

        // A QC proves that a quorum reached qc.view, so its successor is the highest
        // view justified by this message. The outer msg_view may have only one signer;
        // allowing it to influence the target lets one Byzantine validator drag peers
        // through arbitrary views by attaching a valid historical QC.
        let target_view = qc.view.saturating_add(1);
        if target_view <= current_view {
            return Ok(false);
        }
        self.note_entering(target_view);
        if qc.view == current_view && domain == QcDomain::Unknown {
            self.commit_vote_before_leaving(qc);
        }

        let sync_permit = self.reserve_output("SyncRequired")?;
        let advance = self.reserve_view_advance(target_view, false)?;
        // AM48 F8: the entry is durable before the lock or the view moves; a
        // failed write leaves both where they were.
        self.journal_view_entry(super::view_entry::EntryCertificate::Qc(qc.clone()))?;

        tracing::info!(target: "n42::cl::engine",
            current_view,
            target_view,
            qc_view = qc.view,
            msg_view,
            "QC-based view jump: recovering node catching up to network"
        );

        self.round_state.update_locked_qc(qc);
        self.round_state.reset_consecutive_timeouts();

        sync_permit.send(EngineOutput::SyncRequired {
            local_view: current_view,
            target_view,
        });
        self.finish_view_advance(target_view, advance);

        Ok(true)
    }

    /// AM48 1.2 (SHOULD): before a prepare-domain QC of the current view V
    /// moves this follower to V + 1, cast its CommitVote(V) when 1.5a allows
    /// it and it can be released now. This is the PrepareQC(V) path itself
    /// ([`Self::process_prepare_qc`]): it re-checks the QC in the prepare
    /// domain (a commit-domain QC fails there and casts nothing), holds the
    /// vote when the block is not executed (Profile 1) or cannot be made
    /// durable (AM35), and writes the lock and the vote log before signing.
    /// A vote it holds is dropped by the view advance, as before AM48.
    ///
    /// Not for V's leader: its own CommitVote goes into its commit
    /// collector, which the advance closes.
    fn commit_vote_before_leaving(&mut self, qc: &QuorumCertificate) {
        let view = self.round_state.current_view();
        if qc.view != view
            || !self.round_state.may_commit_vote_in(view)
            || self.is_leader_for_view(view)
            || !self.is_local_validator_active_for_view(view)
        {
            return;
        }
        let pqc = match self.held_prepare_qc.take() {
            Some(held) if held.view == view && held.block_hash == qc.block_hash => held,
            other => {
                self.held_prepare_qc = other;
                PrepareQC {
                    view,
                    block_hash: qc.block_hash,
                    qc: qc.clone(),
                }
            }
        };
        if let Err(error) = self.process_prepare_qc(pqc) {
            tracing::debug!(target: "n42::cl::engine",
                view,
                block_hash = %qc.block_hash,
                %error,
                "AM48 1.2: no CommitVote before leaving the view on its QC"
            );
        }
    }

    // ── Internal helpers ──

    /// Advances the epoch manager to `view`'s epoch without changing the
    /// current view.
    ///
    /// Epochs follow fixed view ranges (A18), so a block committed at `view`
    /// proves its epoch has begun. Live consensus crosses boundaries in
    /// [`Self::advance_to_view`]; a node that imports committed blocks by
    /// range catch-up calls this per imported block, or the first live QC
    /// after the catch-up names an epoch it cannot resolve and the node
    /// never votes again. A no-op when the epoch is already reached.
    ///
    /// Constant work and at most one log line and one output however many
    /// boundaries lie between the current epoch and `view`'s. A full output
    /// channel (only possible when a staged set activates) returns an error
    /// with the epoch manager untouched.
    pub fn advance_epochs_for_committed_view(&mut self, view: ViewNumber) -> ConsensusResult<()> {
        let permit = self.reserve_epoch_transition_output(view)?;
        let transition = self.advance_epochs_through_view(view);
        self.send_epoch_transition(transition, permit);
        Ok(())
    }

    /// Reserves the slot for the EpochTransition that advancing to `view`
    /// would emit: one exactly when the advance activates a staged set.
    fn reserve_epoch_transition_output(
        &self,
        view: ViewNumber,
    ) -> ConsensusResult<Option<mpsc::OwnedPermit<EngineOutput>>> {
        self.reserve_epoch_transition_output_if(view, false)
    }

    /// As [`Self::reserve_epoch_transition_output`], also reserving when
    /// `may_stage` says the caller may stage a set before it advances (a
    /// commit carrying validator changes).
    fn reserve_epoch_transition_output_if(
        &self,
        view: ViewNumber,
        may_stage: bool,
    ) -> ConsensusResult<Option<mpsc::OwnedPermit<EngineOutput>>> {
        let epochs = &self.epoch_manager;
        if epochs.epochs_enabled()
            && (epochs.has_staged_next() || may_stage)
            && epochs.epoch_for_view(view) > epochs.current_epoch()
        {
            self.reserve_output("EpochTransition").map(Some)
        } else {
            Ok(None)
        }
    }

    /// Sends the transition [`Self::advance_epochs_through_view`] returned
    /// through the slot [`Self::reserve_epoch_transition_output`] reserved.
    fn send_epoch_transition(
        &self,
        transition: Option<EngineOutput>,
        permit: Option<mpsc::OwnedPermit<EngineOutput>>,
    ) {
        match (transition, permit) {
            (Some(output), Some(permit)) => {
                permit.send(output);
            }
            (Some(output), None) => {
                // Unreachable: a transition is returned only when a staged
                // set activates, and that is when the slot is reserved.
                debug_assert!(false, "epoch transition without a reserved output slot");
                let _ = self.emit(output);
            }
            (None, _) => {}
        }
    }

    /// Moves the epoch manager to `new_view`'s epoch in one step and returns
    /// the EpochTransition to emit, if any.
    ///
    /// Epoch numbers follow fixed view ranges even when validator membership
    /// is unchanged, so every crossed boundary counts (live execution,
    /// snapshot recovery and strict future-TC verification agree on the
    /// number). A staged set activates at the first boundary; the rest carry
    /// the current set forward. The target epoch is computed, not stepped
    /// to: a QC jump across millions of views costs the same as one view.
    ///
    /// An EpochTransition is returned only when membership changed (a staged
    /// set activated): an unchanged set gives the orchestrator nothing to
    /// rebind, and it reads the epoch number from the engine on ViewChanged
    /// and at every commit.
    fn advance_epochs_through_view(&mut self, new_view: ViewNumber) -> Option<EngineOutput> {
        let target_epoch = self.epoch_manager.epoch_for_view(new_view);
        let advance = self.epoch_manager.advance_to_epoch(target_epoch)?;
        let new_epoch = advance.to_epoch;
        let validator_count = self.validator_set().len();

        match self
            .epoch_manager
            .current_validator_set()
            .index_of_public_key(&self.local_public_key)
        {
            Some(new_index) if new_index != self.my_index => {
                tracing::info!(
                    target: "n42::cl::engine",
                    old_index = self.my_index,
                    new_index,
                    new_epoch,
                    "updated local validator index for new epoch"
                );
                self.my_index = new_index;
            }
            Some(_) => {}
            None if advance.membership_changed => {
                tracing::error!(
                    target: "n42::cl::engine",
                    new_epoch,
                    validator_count,
                    "local validator NOT in new epoch's validator set — \
                     consensus participation disabled; node continues syncing blocks"
                );
            }
            None => {}
        }

        tracing::info!(
            target: "n42::cl::engine",
            from_epoch = advance.from_epoch,
            new_epoch,
            epochs_crossed = new_epoch - advance.from_epoch,
            validator_count,
            membership_changed = advance.membership_changed,
            view = new_view,
            "epoch transition at view boundary"
        );

        advance
            .membership_changed
            .then_some(EngineOutput::EpochTransition {
                new_epoch,
                validator_count,
            })
    }

    /// Moves to `new_view`. All-or-nothing: the one output it may emit (an
    /// EpochTransition when a staged set activates) is reserved before any
    /// state changes, so a full output channel leaves the engine in the
    /// view it was in.
    pub(super) fn advance_to_view(&mut self, new_view: ViewNumber) -> ConsensusResult<()> {
        if new_view <= self.round_state.current_view() {
            return Ok(());
        }
        let epoch_permit = self.reserve_epoch_transition_output(new_view)?;
        self.advance_to_view_reserved(new_view, epoch_permit);
        Ok(())
    }

    /// Reserves what a view advance that ends in `ViewChanged` sends: the
    /// EpochTransition slot (see [`Self::reserve_epoch_transition_output_if`])
    /// and the ViewChanged slot. Callers that raise the lock or commit
    /// before advancing take this first, so a full output channel leaves
    /// lock, commit, epoch and view all where they were.
    pub(super) fn reserve_view_advance(
        &self,
        new_view: ViewNumber,
        may_stage: bool,
    ) -> ConsensusResult<ViewAdvanceReservation> {
        Ok(ViewAdvanceReservation {
            epoch: self.reserve_epoch_transition_output_if(new_view, may_stage)?,
            view_changed: self.reserve_output("ViewChanged")?,
        })
    }

    /// Advances to `new_view` and sends `ViewChanged` for the view reached
    /// (buffered-message replay may push it further), through the slots
    /// [`Self::reserve_view_advance`] reserved. Cannot fail.
    pub(super) fn finish_view_advance(
        &mut self,
        new_view: ViewNumber,
        reservation: ViewAdvanceReservation,
    ) {
        self.advance_to_view_reserved(new_view, reservation.epoch);
        let actual_view = self.round_state.current_view();
        reservation.view_changed.send(EngineOutput::ViewChanged {
            new_view: actual_view,
        });
    }

    /// [`Self::advance_to_view`] once its output slot is reserved; cannot
    /// fail. Work is independent of `new_view - current_view`.
    fn advance_to_view_reserved(
        &mut self,
        new_view: ViewNumber,
        epoch_permit: Option<mpsc::OwnedPermit<EngineOutput>>,
    ) {
        // Monotonicity guard: never regress the view. This can happen when buffered-message
        // replay triggers a nested advance_to_view (e.g., a replayed Decide).
        if new_view <= self.round_state.current_view() {
            return;
        }
        let closing_view = self.round_state.current_view();

        // Save current PrepareQC for piggybacking into the next Proposal (chained mode).
        self.previous_prepare_qc = self.prepare_qc.take();
        // A commit vote held for this node's execution belongs to the view
        // being left.
        self.held_prepare_qc = None;
        self.held_self_commit_vote = None;
        self.committed_head_held = None;

        let epoch_transition = self.advance_epochs_through_view(new_view);

        self.round_state.advance_view(new_view);
        self.arm_entry_timer(new_view);
        self.vote_collector = None;
        self.commit_collector = None;
        self.timeout_collector = None;
        self.future_timeout_collectors.retain(|view, _| {
            *view > new_view && *view <= new_view.saturating_add(FUTURE_VIEW_WINDOW)
        });
        self.prepare_qc = None;
        self.pending_proposal = None;
        // Import evidence (a block and its parent) is kept across view
        // changes on every profile, bounded by its FIFO: a new leader
        // commonly reproposes the same uncommitted block, an import can
        // complete before the proposal that enters its view, and reth will
        // not emit a second import completion for either. Every Round-1 vote
        // needs it (the extends rule, n42-52 ruling 2026-12-09).
        // The closing view's trackers stay checkable for a few views: a
        // commit vote that arrives after the CommitQC is otherwise never
        // compared with the one already counted.
        let votes = std::mem::take(&mut self.equivocation_tracker);
        let commit_votes = std::mem::take(&mut self.commit_equivocation_tracker);
        let proposals = std::mem::take(&mut self.proposal_equivocation_tracker);
        self.late_evidence
            .close_view(closing_view, new_view, votes, commit_votes, proposals);

        // Defense-in-depth: re-derive my_index from the current set on every view
        // advance. The epoch-boundary branch above only fires for live consensus
        // transitions; nodes that joined via block sync, snapshot recovery, or any
        // path that mutates epoch_manager outside of advance_to_view would otherwise
        // keep their stale `my_index = 0` observer default and fail BLS verification
        // on every signed message they emit.
        let _ = self.sync_local_validator_index();
        // Preserve timing from committed view for external reading.
        if self.view_timing.commit_qc_formed.is_some() {
            self.last_committed_timing = Some(self.view_timing.clone());
        }
        self.view_timing = ViewTiming::new();

        // The epoch transition goes out after the state change and before
        // any output of the replayed messages.
        self.send_epoch_transition(epoch_transition, epoch_permit);

        // The near views moved with the view: proposals held for them name
        // their blocks now.
        self.first_signed_proposals = self.first_signed_proposals.split_off(&new_view);
        self.name_near_proposals();

        // Replay buffered messages for the new view; re-buffer those still in window.
        let drained: Vec<(ViewNumber, ConsensusMessage)> =
            std::mem::take(&mut self.future_msg_buffer);
        let mut to_replay = Vec::new();
        for (view, msg) in drained {
            if view == new_view {
                to_replay.push(msg);
            } else if view > new_view && view <= new_view.saturating_add(FUTURE_VIEW_WINDOW) {
                self.future_msg_buffer.push((view, msg));
            }
            // else: expired — discard silently
        }

        if !to_replay.is_empty() {
            tracing::debug!(target: "n42::cl::engine", view = new_view, replaying = to_replay.len(), "replaying buffered future-view messages");
        }

        // The first signed proposal of the view goes first, so the one the
        // engine takes is the one that named its block.
        if let Some((first, _)) = self.first_signed_proposals.get(&new_view) {
            to_replay.sort_by_key(
                |msg| matches!(msg, ConsensusMessage::Proposal(p) if p.block_hash != *first),
            );
        }

        for msg in to_replay {
            if let Err(e) = self.dispatch_message(msg, None) {
                tracing::debug!(target: "n42::cl::engine", view = new_view, error = %e, "buffered message replay failed");
            }
        }

        tracing::debug!(target: "n42::cl::engine", view = new_view, "advanced to new view");
    }

    pub(super) fn validator_set(&self) -> &ValidatorSet {
        self.epoch_manager.current_validator_set()
    }

    /// Gives the pacemaker the committee size its AM33 backoff group comes
    /// from: the validator set held now on Profile 1, none (group 1, the
    /// pre-AM33 rule) on the other lines. Profile 1 also pins the base
    /// timeout to the genesis `baseTimeoutMs` (no adaptive base): its config
    /// digest commits to the timeouts every member arms.
    pub(super) fn sync_backoff_group(&mut self) {
        self.pacemaker.set_base_pinned(self.vote_rules.profile1);
        let committee_size = if self.vote_rules.profile1 {
            self.validator_set().len() as usize
        } else {
            0
        };
        self.pacemaker.set_committee_size(committee_size);
    }

    /// Starts `view`'s timer at `timeout(c)` with `c` as it stands. On
    /// Profile 1 the backoff group comes from the validator set held now
    /// (AM33: `g = min(f + 1, 3)`); the other lines keep group 1.
    pub(super) fn arm_view_timer(&mut self, view: ViewNumber) {
        self.sync_backoff_group();
        self.pacemaker
            .reset_for_view(view, self.round_state.consecutive_timeouts());
    }

    /// Arms the first timer of the view a restart resumes in. Profile 1
    /// (AM46a item 1): `max(now + base_eff, anchor + m(0))` with `entry` =
    /// now, whatever the restored count `c`, in all three clients; `c` is
    /// kept and sizes the timers of later views. Without an installed
    /// anchor, `now + base_eff`.
    /// Liveness only: no vote, lock, floor or TC rule reads the timer or
    /// `c`. The other lines keep `timeout(c)` from now.
    pub(super) fn arm_restart_timer(&mut self, view: ViewNumber) {
        if self.vote_rules.profile1 {
            self.sync_backoff_group();
            let anchor = self.view_timer_slot_anchor(view, "restart");
            self.pacemaker.reset_for_restart_anchored(view, anchor);
        } else {
            self.arm_view_timer(view);
        }
    }

    /// The leader's start-up quorum re-check in `view` (at most 1: it waits
    /// for its validator peers before the first proposal). Off Profile 1 the
    /// view timer restarts at the base from now, so the wait does not time
    /// view 1 out. Profile 1 (n42-52 ruling M1 on AM46): view 1 on a fresh
    /// genesis is anchored by the same rule as every other view, with P = G
    /// (sP = 0) and no special case; the arm the start made stands.
    pub fn rearm_startup_recheck_timer(&mut self, view: ViewNumber) {
        if self.vote_rules.profile1 {
            return;
        }
        self.pacemaker.reset_for_view(view, 0);
    }

    /// The leader's start-up warmup floor before the first proposal, in
    /// whatever view the node starts as leader. Off Profile 1 it pushes the
    /// view timer out by `warmup`. Profile 1 (ruling M1 on AM46): the start
    /// view keeps its anchored deadline, view 1 on a fresh genesis and a
    /// restart's view alike (AM46a's restart arm, not `+ warmup`).
    pub fn extend_startup_warmup(&mut self, warmup: std::time::Duration) {
        if self.vote_rules.profile1 {
            return;
        }
        self.pacemaker.extend_deadline(warmup);
    }

    /// Arms the timer of a view entered by a QC or TC. Profile 1 (AM46a
    /// item 1): `max(entry + timeout(c), anchor + m(c))` for a view this
    /// member has not timed out in. A view it already sent Timeout(v) in (a stale restart catching up
    /// to its journal) arms `now + base_eff`, unanchored, as the Timeout
    /// repeat does (n42-52 ruling on AM46): the timer only paces re-sends
    /// there; `c` is unchanged. The other lines: `now + timeout(c)`.
    pub(super) fn arm_entry_timer(&mut self, view: ViewNumber) {
        if !self.vote_rules.profile1 {
            self.arm_view_timer(view);
        } else if self.round_state.last_timeout_view() < view {
            self.sync_backoff_group();
            let anchor = self.view_timer_slot_anchor(view, "view entry");
            self.pacemaker.reset_for_view_anchored(
                view,
                self.round_state.consecutive_timeouts(),
                anchor,
            );
        } else {
            self.sync_backoff_group();
            self.pacemaker.reset_for_timeout_repeat(view);
        }
    }

    /// AM46: the slot anchor (`anchor − now` and `I`) for an arm in `view`
    /// now, from the highQC (the lock this engine holds, which a leader of
    /// the view builds on); none without an installed anchor.
    fn view_timer_slot_anchor(
        &self,
        view: ViewNumber,
        arm: &'static str,
    ) -> super::pacemaker::SlotAnchor {
        let Some(anchor) = self.view_timer_anchor.as_ref() else {
            return super::pacemaker::SlotAnchor::NONE;
        };
        let high_qc = self.round_state.locked_qc();
        let point = anchor.anchor_now(&high_qc.block_hash);
        tracing::debug!(target: "n42::cl::pacemaker",
            view,
            arm,
            high_qc_view = high_qc.view,
            entry_ms = point.entry_ms,
            parent_time = ?point.parent_time,
            anchor_ms = point.anchor_ms,
            "AM46: view timer anchored"
        );
        super::pacemaker::SlotAnchor {
            delay: point.delay(),
            block_interval_ms: anchor.block_interval_ms(),
        }
    }

    /// AM46: installs the slot grid the view timer anchors on (Profile 1
    /// with `I > 0`). Call before the engine processes its first event, and
    /// before [`Self::restore_timeout_count`] so the restart arm is
    /// anchored.
    pub fn set_view_timer_anchor(&mut self, anchor: super::view_timer_anchor::ViewTimerAnchor) {
        self.view_timer_anchor = Some(anchor);
    }

    /// Re-arms `view`'s timer after this node's Timeout for it: on Profile 1
    /// the Timeout is re-sent every base (`base_eff`) until the view has a
    /// TC, independent of the back-off; `c` is not touched, so the next
    /// view's timer still follows `timeout(c)`. The other lines keep
    /// `timeout(c)`.
    pub(super) fn arm_timeout_repeat_timer(&mut self, view: ViewNumber) {
        if self.vote_rules.profile1 {
            self.sync_backoff_group();
            self.pacemaker.reset_for_timeout_repeat(view);
        } else {
            self.arm_view_timer(view);
        }
    }

    pub(super) fn validator_set_for_view(&self, view: ViewNumber) -> &ValidatorSet {
        self.epoch_manager.validator_set_for_view(view)
    }

    /// Resolves the validator set authorized for a QC's exact view.
    ///
    /// A valid BLS signature proves only that the selected keys signed the message;
    /// it does not prove that those keys were authorized for the claimed view. Never
    /// substitute another known set merely because its length matches the bitmap.
    pub(super) fn resolve_qc_validator_set(
        &self,
        qc: &n42_primitives::consensus::QuorumCertificate,
    ) -> ConsensusResult<&ValidatorSet> {
        let Some(authorized) = self.epoch_manager.known_validator_set_for_view(qc.view) else {
            return Err(ConsensusError::InvalidQC {
                view: qc.view,
                reason: "validator set unavailable for certificate view".into(),
            });
        };
        if authorized.len() as usize != qc.signers.len() {
            return Err(ConsensusError::InvalidQC {
                view: qc.view,
                reason: format!(
                    "signer bitmap length {} does not match authorized validator set length {}",
                    qc.signers.len(),
                    authorized.len()
                ),
            });
        }
        Ok(authorized)
    }

    pub(super) fn leader_index_for_view(&self, view: ViewNumber) -> u32 {
        self.leader_in_set(view, self.validator_set_for_view(view))
    }

    /// The leader of `view` within `validator_set` under this engine's tenure.
    pub(super) fn leader_in_set(&self, view: ViewNumber, validator_set: &ValidatorSet) -> u32 {
        LeaderSelector::leader_for_view_with_tenure(
            view,
            validator_set,
            self.leader_schedule.tenure,
        )
    }

    /// The view entered on a TC for `tc_view` (sync standard section 10.2):
    /// `tc_view + 1`, or the next tenure window under rotate-on-timeout.
    pub(super) fn view_after_tc(&self, tc_view: ViewNumber) -> ViewNumber {
        self.leader_schedule
            .view_after_tc(tc_view, self.epoch_manager.epoch_length())
    }

    pub(super) fn local_validator_index_for_view(&self, view: ViewNumber) -> Option<u32> {
        self.validator_set_for_view(view)
            .index_of_public_key(&self.local_public_key)
    }

    /// Returns the cached `validator_changes_hash` for `block_hash`, or
    /// `B256::ZERO` (the canonical "no changes" sentinel from
    /// `EpochManager::hash_changes`) when the proposal isn't in the cache.
    /// Used by every R2 commit-vote signing/verification path.
    pub(super) fn cached_changes_hash(&self, block_hash: &B256) -> B256 {
        self.pending_changes_hashes
            .get(block_hash)
            .copied()
            .unwrap_or_default()
    }

    /// Verifies a QC that may use either the prepare or commit signing domain.
    ///
    /// An exact QC already held as the local lock/commit is trusted: it was
    /// verified before entering safety-critical state and is restored as such
    /// from the crash-safe snapshot. This matters for a CommitQC over a validator
    /// change, whose signing domain includes a non-zero changes hash that the
    /// bounded runtime cache intentionally does not persist. Requiring that
    /// ephemeral cache after restart would make every follower reject the first
    /// proposal extending its own persisted CommitQC.
    pub(super) fn verify_qc_any_domain_or_known(
        &self,
        qc: &QuorumCertificate,
    ) -> ConsensusResult<()> {
        #[cfg(test)]
        count_verification();
        // AM50 items 3 and 7a: a lock or CommitQC unverified at restore is
        // never trusted as held.
        if (qc == self.round_state.locked_qc() || qc == self.round_state.last_committed_qc())
            && !self.unverified_at_restore(qc)
        {
            return Ok(());
        }

        let changes_hash = self.cached_changes_hash(&qc.block_hash);
        super::quorum::verify_qc_any_domain_with_profile(
            qc,
            self.resolve_qc_validator_set(qc)?,
            &changes_hash,
            self.signing_profile,
        )
    }

    /// Reserves one slot in the output channel, with the same bounded
    /// retry as [`Self::emit`]. A caller that must not change state unless
    /// its outputs go out reserves them first and sends through the permit,
    /// which cannot fail. Dropping the permit releases the slot.
    pub(super) fn reserve_output(
        &self,
        output_kind: &'static str,
    ) -> ConsensusResult<mpsc::OwnedPermit<EngineOutput>> {
        use tokio::sync::mpsc::error::TrySendError;

        for attempt in 0..=MAX_OUTPUT_SEND_RETRIES {
            if attempt > 0 {
                // See `emit`: a short synchronous wait for the consumer.
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
            match self.output_tx.clone().try_reserve_owned() {
                Ok(permit) => return Ok(permit),
                Err(TrySendError::Closed(_)) => {
                    tracing::error!(
                        target: "n42::cl::engine",
                        output = output_kind,
                        attempt,
                        "consensus output channel closed"
                    );
                    return Err(crate::error::ConsensusError::OutputChannelClosed);
                }
                Err(TrySendError::Full(_)) => {}
            }
        }
        tracing::error!(
            target: "n42::cl::engine",
            output = output_kind,
            retries = MAX_OUTPUT_SEND_RETRIES,
            "consensus output channel remained full after retries; state unchanged"
        );
        Err(crate::error::ConsensusError::OutputChannelClosed)
    }

    pub(super) fn emit(&self, output: EngineOutput) -> ConsensusResult<()> {
        // Treat bounded-channel backpressure as recoverable. Only a closed channel
        // is immediately fatal to consensus.
        let is_block_committed = matches!(output, EngineOutput::BlockCommitted { .. });
        let output_kind = match &output {
            EngineOutput::BroadcastMessage(_) => "BroadcastMessage",
            EngineOutput::SendToValidator(_, _) => "SendToValidator",
            EngineOutput::ExecuteBlock(_) => "ExecuteBlock",
            EngineOutput::BlockCommitted { .. } => "BlockCommitted",
            EngineOutput::CommittedLate { .. } => "CommittedLate",
            EngineOutput::CommittedBlockValidatorChangesRecovered { .. } => {
                "CommittedBlockValidatorChangesRecovered"
            }
            EngineOutput::ViewChanged { .. } => "ViewChanged",
            EngineOutput::SyncRequired { .. } => "SyncRequired",
            EngineOutput::EquivocationDetected { .. } => "EquivocationDetected",
            EngineOutput::EpochTransition { .. } => "EpochTransition",
        };

        match self.output_tx.try_send(output) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                tracing::error!(
                    target: "n42::cl::engine",
                    output = output_kind,
                    "consensus output channel closed"
                );
                Err(crate::error::ConsensusError::OutputChannelClosed)
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(output)) => {
                let mut pending = output;

                for attempt in 1..=MAX_OUTPUT_SEND_RETRIES {
                    // Brief sleep to give the channel consumer a chance to drain.
                    // 500µs × 3 retries = 1.5ms max blocking per emit() call.
                    // This is acceptable: channel backpressure is rare (capacity 64-1024),
                    // and 1.5ms is negligible relative to the 8-second slot target.
                    // std::thread::sleep is used deliberately here rather than tokio::time::sleep
                    // because emit() is a sync fn; the short duration minimises worker stall.
                    std::thread::sleep(std::time::Duration::from_micros(500));
                    match self.output_tx.try_send(pending) {
                        Ok(()) => {
                            if is_block_committed {
                                tracing::warn!(
                                    target: "n42::cl::engine",
                                    attempt,
                                    "BlockCommitted delivered after retry"
                                );
                            } else {
                                tracing::warn!(
                                    target: "n42::cl::engine",
                                    output = output_kind,
                                    attempt,
                                    "consensus output delivered after retry"
                                );
                            }
                            return Ok(());
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            tracing::error!(
                                target: "n42::cl::engine",
                                output = output_kind,
                                attempt,
                                "consensus output channel closed during retry"
                            );
                            return Err(crate::error::ConsensusError::OutputChannelClosed);
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(output)) => {
                            pending = output;
                        }
                    }
                }

                if is_block_committed {
                    tracing::error!(
                        target: "n42::cl::engine",
                        "CRITICAL: BlockCommitted lost after {} retries",
                        MAX_OUTPUT_SEND_RETRIES
                    );
                } else {
                    tracing::error!(
                        target: "n42::cl::engine",
                        output = output_kind,
                        retries = MAX_OUTPUT_SEND_RETRIES,
                        "consensus output channel remained full after retries"
                    );
                }

                Err(crate::error::ConsensusError::OutputChannelClosed)
            }
        }
    }
}

impl std::fmt::Debug for ConsensusEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsensusEngine")
            .field("my_index", &self.my_index)
            .field("view", &self.round_state.current_view())
            .field("phase", &self.round_state.phase())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A follower's proposal delivery: the proposal, then the import that
    /// reports its block with the parent, the justify QC's block (the extends
    /// rule needs it before any Round-1 vote, on every profile).
    pub(super) fn deliver_proposal(
        engine: &mut ConsensusEngine,
        proposal: Proposal,
    ) -> ConsensusResult<()> {
        let (block_hash, parent_hash) = (proposal.block_hash, proposal.justify_qc.block_hash);
        engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal,
        )))?;
        engine.process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash,
            parent_hash,
        })
    }

    use alloy_primitives::Address;
    use n42_chainspec::ValidatorInfo;
    use n42_primitives::consensus::{
        CommitVote, Decide, Proposal, TimeoutMessage, ValidatorChange, Vote,
    };

    fn test_key(seed: u8) -> n42_primitives::BlsSecretKey {
        n42_primitives::BlsSecretKey::key_gen(&[seed; 32])
            .expect("deterministic test key should be valid")
    }

    fn make_engine_with_output_capacity(
        n: usize,
        my_index: u32,
        output_capacity: usize,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        let sks: Vec<_> = (0..n).map(|i| test_key(0x10 + i as u8)).collect();
        let infos: Vec<_> = sks
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let f = ((n as u32).saturating_sub(1)) / 3;
        let vs = ValidatorSet::new(&infos, f);

        let (output_tx, output_rx) = mpsc::channel(output_capacity);
        let engine = ConsensusEngine::new(
            my_index,
            sks[my_index as usize].clone(),
            vs.clone(),
            60000,
            120000,
            output_tx,
        );

        (engine, sks, vs, output_rx)
    }

    fn make_engine(
        n: usize,
        my_index: u32,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        make_engine_with_output_capacity(n, my_index, 1024)
    }

    fn build_test_commit_qc(
        view: ViewNumber,
        block_hash: B256,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
        signers: &[u32],
    ) -> QuorumCertificate {
        build_test_commit_qc_with_changes(view, block_hash, sks, vs, signers, &B256::ZERO)
    }

    fn build_test_commit_qc_with_changes(
        view: ViewNumber,
        block_hash: B256,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
        signers: &[u32],
        changes_hash: &B256,
    ) -> QuorumCertificate {
        use crate::protocol::quorum::{VoteCollector, commit_signing_message};
        let mut collector = VoteCollector::new(view, block_hash, vs.len());
        for &i in signers {
            let msg = commit_signing_message(view, &block_hash, changes_hash);
            collector.add_vote(i, sks[i as usize].sign(&msg)).unwrap();
        }
        collector
            .build_qc_with_message(vs, &commit_signing_message(view, &block_hash, changes_hash))
            .unwrap()
    }

    fn build_test_prepare_qc(
        view: ViewNumber,
        block_hash: B256,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
        signers: &[u32],
    ) -> QuorumCertificate {
        use crate::protocol::quorum::{VoteCollector, signing_message};
        let mut collector = VoteCollector::new(view, block_hash, vs.len());
        for &i in signers {
            let msg = signing_message(view, &block_hash);
            collector.add_vote(i, sks[i as usize].sign(&msg)).unwrap();
        }
        collector.build_qc(vs).unwrap()
    }

    fn signed_test_proposal(
        view: ViewNumber,
        block_hash: B256,
        proposer: u32,
        signer: &n42_primitives::BlsSecretKey,
    ) -> Proposal {
        let msg = crate::protocol::quorum::proposal_signing_message(view, &block_hash, &None);
        Proposal {
            view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer,
            signature: signer.sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        }
    }

    fn signed_h2_test_proposal(
        engine: &ConsensusEngine,
        view: ViewNumber,
        block_hash: B256,
        proposer: u32,
        signer: &n42_primitives::BlsSecretKey,
    ) -> Proposal {
        let validator_changes = None;
        let message = engine
            .signing_profile
            .proposal_message(view, block_hash, &validator_changes);
        Proposal {
            view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer,
            signature: engine.signing_profile.sign(signer, &message),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes,
        }
    }

    /// The genesis hash of [`enable_test_h2`]'s chain identity.
    const TEST_H2_GENESIS: B256 = B256::repeat_byte(0x42);

    fn enable_test_h2(engine: &mut ConsensusEngine) {
        engine.enable_h2_v4_signing(H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: TEST_H2_GENESIS,
        });
    }

    #[test]
    fn test_recovered_commit_qc_with_changes_can_justify_first_proposal() {
        let (fresh, sks, vs, _fresh_rx) = make_engine(4, 0);
        let committed_hash = B256::repeat_byte(0xC8);
        let changes_hash = B256::repeat_byte(0xA8);
        let commit_qc = build_test_commit_qc_with_changes(
            1,
            committed_hash,
            &sks,
            &vs,
            &[0, 1, 2],
            &changes_hash,
        );

        let (output_tx, _output_rx) = mpsc::channel(64);
        let mut recovered = ConsensusEngine::with_recovered_state(
            0,
            sks[0].clone(),
            fresh.epoch_manager,
            60_000,
            120_000,
            output_tx,
            2,
            commit_qc.clone(),
            commit_qc.clone(),
            0,
            1,
        );
        assert_eq!(
            recovered.cached_changes_hash(&committed_hash),
            B256::ZERO,
            "the bounded changes-hash cache is intentionally empty after restart"
        );

        let view = recovered.current_view();
        let proposer = recovered.leader_index_for_view(view);
        let block_hash = B256::repeat_byte(0xC9);
        let signing_message =
            crate::protocol::quorum::proposal_signing_message(view, &block_hash, &None);
        let proposal = Proposal {
            view,
            block_hash,
            justify_qc: commit_qc,
            proposer,
            signature: sks[proposer as usize].sign(&signing_message),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        recovered
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("the first post-restart proposal must extend the persisted CommitQC");
    }

    #[test]
    fn test_epoch_transition_updates_local_validator_index() {
        let sks: Vec<_> = (0..4).map(|i| test_key(0x30 + i as u8)).collect();
        let infos_epoch_0: Vec<_> = sks
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let infos_epoch_1 = vec![
            infos_epoch_0[1].clone(),
            infos_epoch_0[2].clone(),
            infos_epoch_0[0].clone(),
            infos_epoch_0[3].clone(),
        ];

        let mut epoch_manager =
            EpochManager::with_epoch_length(ValidatorSet::new(&infos_epoch_0, 1), 2);
        epoch_manager
            .stage_next_epoch(&infos_epoch_1, 1)
            .expect("next epoch should stage");

        let (output_tx, mut output_rx) = mpsc::channel(16);
        let mut engine = ConsensusEngine::with_epoch_manager(
            0,
            sks[0].clone(),
            epoch_manager,
            60000,
            120000,
            output_tx,
        );

        engine
            .advance_to_view(3)
            .expect("epoch transition should succeed");

        assert_eq!(engine.epoch_manager.current_epoch(), 1);
        assert_eq!(engine.my_index, 2);
        assert!(matches!(
            output_rx.try_recv(),
            Ok(EngineOutput::EpochTransition {
                new_epoch: 1,
                validator_count: 4,
            })
        ));
    }

    #[test]
    fn test_epoch_boundaries_advance_without_membership_changes() {
        let (mut engine, _, vs, mut output_rx) = make_engine(4, 0);
        engine.epoch_manager = EpochManager::with_epoch_length(vs, 10);

        engine
            .advance_to_view(25)
            .expect("multi-boundary view advance should succeed");

        assert_eq!(engine.current_view(), 25);
        assert_eq!(engine.epoch_manager.current_epoch(), 2);
        assert_eq!(engine.epoch_manager.historical_epoch_count(), 2);
        assert!(
            engine
                .epoch_manager
                .known_validator_set_for_view(25)
                .is_some()
        );
        let transitions = std::iter::from_fn(|| output_rx.try_recv().ok())
            .filter(|output| matches!(output, EngineOutput::EpochTransition { .. }))
            .count();
        // Unchanged membership emits no EpochTransition: the epoch number
        // advances in the engine and the orchestrator reads it from there.
        assert_eq!(transitions, 0);
    }

    /// A node that imports committed blocks by range catch-up does not move
    /// its view. Before the fix it stayed in epoch 0, so the first live QC
    /// past a boundary named an unresolvable epoch and the node never voted
    /// again (CU1, epochLength 10800). Imported blocks now cross the
    /// boundaries without touching the view, and the live path that follows
    /// does not cross them twice.
    #[test]
    fn test_catch_up_crosses_epoch_boundaries_without_moving_the_view() {
        let (mut engine, keys, vs, mut output_rx) = make_engine(4, 0);
        engine.epoch_manager = EpochManager::with_epoch_length(vs.clone(), 10);
        let live_qc = build_test_commit_qc(25, B256::repeat_byte(0x25), &keys, &vs, &[0, 1, 2]);
        assert!(matches!(
            engine.resolve_qc_validator_set(&live_qc),
            Err(ConsensusError::InvalidQC { .. })
        ));

        // Committed blocks at views 1..=25 imported by catch-up.
        for view in 1..=25 {
            engine.advance_epochs_for_committed_view(view).unwrap();
        }
        assert_eq!(engine.current_view(), 1);
        assert_eq!(engine.epoch_manager.current_epoch(), 2);
        assert!(engine.resolve_qc_validator_set(&live_qc).is_ok());
        // Idempotent, and a stale view never moves the epoch back.
        engine.advance_epochs_for_committed_view(25).unwrap();
        engine.advance_epochs_for_committed_view(3).unwrap();
        assert_eq!(engine.epoch_manager.current_epoch(), 2);

        // The live path then enters view 26 in the same epoch: no further
        // transition, and the local index is unchanged.
        engine.advance_to_view(26).unwrap();
        assert_eq!(engine.current_view(), 26);
        assert_eq!(engine.epoch_manager.current_epoch(), 2);
        assert_eq!(engine.my_index(), 0);
        let transitions = std::iter::from_fn(|| output_rx.try_recv().ok())
            .filter(|output| matches!(output, EngineOutput::EpochTransition { .. }))
            .count();
        assert_eq!(transitions, 0, "unchanged membership emits no transition");
    }

    #[test]
    fn test_qc_resolver_rejects_old_committee_for_future_view() {
        let (mut engine, old_keys, old_set, _output_rx) = make_engine(4, 0);
        engine.epoch_manager = EpochManager::with_epoch_length(old_set.clone(), 10);

        let mut next_infos = vec![ValidatorInfo {
            address: Address::with_last_byte(0),
            bls_public_key: old_keys[0].public_key(),
            p2p_peer_id: None,
        }];
        next_infos.extend((0..4).map(|i| {
            let key = test_key(0x90 + i);
            ValidatorInfo {
                address: Address::with_last_byte(0x90 + i),
                bls_public_key: key.public_key(),
                p2p_peer_id: None,
            }
        }));
        engine
            .epoch_manager
            .stage_next_epoch(&next_infos, 1)
            .unwrap();
        engine.advance_to_view(11).unwrap();

        // The removed epoch-0 committee can produce a cryptographically valid
        // certificate over arbitrary future-view bytes. It is not authorized at
        // view 11, and its four-bit bitmap must not select it over the active
        // five-validator committee.
        let forged =
            build_test_commit_qc(11, B256::repeat_byte(0xA7), &old_keys, &old_set, &[0, 1, 2]);
        assert!(matches!(
            engine.resolve_qc_validator_set(&forged),
            Err(ConsensusError::InvalidQC { .. })
        ));
    }

    /// Tests that `sync_local_validator_index` correctly updates `my_index`
    /// after an external epoch advance (simulating the sync path).
    #[test]
    fn test_sync_local_validator_index_after_epoch_advance() {
        // Create 3 validators for epoch 0.
        let sks: Vec<_> = (0..4).map(|i| test_key(0x50 + i as u8)).collect();
        let infos_epoch_0: Vec<ValidatorInfo> = sks[..3]
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();

        // New validator #3 will be added in epoch 1.
        let new_validator_info = ValidatorInfo {
            address: Address::with_last_byte(3),
            bls_public_key: sks[3].public_key(),
            p2p_peer_id: None,
        };

        // Build engine for the NEW validator with my_index=0 (observer default,
        // simulating a node that started before being added to the set).
        let epoch_manager =
            EpochManager::with_epoch_length(ValidatorSet::new(&infos_epoch_0, 0), 5);
        let (output_tx, _rx) = mpsc::channel(16);
        let mut engine = ConsensusEngine::with_epoch_manager(
            0,              // wrong index — simulates observer default
            sks[3].clone(), // but uses validator #3's secret key
            epoch_manager,
            60000,
            120000,
            output_tx,
        );

        // Before epoch advance: sync_local_validator_index returns None
        // because validator #3 is not in the 3-validator set.
        assert_eq!(engine.sync_local_validator_index(), None);
        assert_eq!(engine.my_index(), 0); // still observer

        // Simulate sync path: stage next epoch with the new validator added.
        let mut infos_epoch_1 = infos_epoch_0.clone();
        infos_epoch_1.push(new_validator_info);
        engine
            .epoch_manager_mut()
            .stage_next_epoch(&infos_epoch_1, 1)
            .unwrap();
        engine.epoch_manager_mut().advance_epoch();

        // Now sync_local_validator_index should find our key and update my_index.
        let new_idx = engine.sync_local_validator_index();
        assert!(new_idx.is_some(), "validator #3 should be in the new set");
        assert_eq!(
            engine.my_index(),
            new_idx.unwrap(),
            "my_index should be updated to the correct position in the new set"
        );
        // Verify it's not still 0 (unless it actually IS index 0 in the new set).
        let actual_idx = engine
            .epoch_manager()
            .current_validator_set()
            .index_of_public_key(&sks[3].public_key())
            .unwrap();
        assert_eq!(engine.my_index(), actual_idx);
    }

    /// Tests that a newly-added validator's votes are accepted by the leader
    /// after epoch transition (validates the voting.rs fix).
    #[test]
    fn test_new_validator_votes_accepted_after_epoch() {
        // Start with 3 validators, epoch_length=5.
        let sks: Vec<_> = (0..4).map(|i| test_key(0x60 + i as u8)).collect();
        let infos_epoch_0: Vec<ValidatorInfo> = sks[..3]
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();

        let new_validator_info = ValidatorInfo {
            address: Address::with_last_byte(3),
            bls_public_key: sks[3].public_key(),
            p2p_peer_id: None,
        };

        let mut infos_epoch_1 = infos_epoch_0.clone();
        infos_epoch_1.push(new_validator_info);

        // Create 4 engines: 3 original + 1 new validator.
        let epoch_length = 5u64;
        let mut engines = Vec::new();
        let mut rxs = Vec::new();

        for i in 0..4usize {
            let my_index = if i < 3 { i as u32 } else { 0 }; // new validator starts as observer
            let epoch_manager =
                EpochManager::with_epoch_length(ValidatorSet::new(&infos_epoch_0, 0), epoch_length);
            let (tx, rx) = mpsc::channel(1024);
            let engine = ConsensusEngine::with_epoch_manager(
                my_index,
                sks[i].clone(),
                epoch_manager,
                60000,
                120000,
                tx,
            );
            engines.push(engine);
            rxs.push(rx);
        }

        // Stage next epoch on all engines: add validator #3.
        for engine in &mut engines {
            engine
                .epoch_manager_mut()
                .stage_next_epoch(&infos_epoch_1, 1)
                .unwrap();
        }

        // Advance all engines to view 6 (epoch boundary for epoch_length=5).
        // This triggers advance_epoch on the live consensus path.
        for engine in &mut engines {
            engine.advance_to_view(epoch_length + 1).unwrap();
        }
        // Drain EpochTransition outputs.
        for rx in &mut rxs {
            while rx.try_recv().is_ok() {}
        }

        // After epoch transition, the new validator (engine[3]) should have
        // its my_index updated to its correct position.
        let new_idx = engines[3]
            .epoch_manager()
            .current_validator_set()
            .index_of_public_key(&sks[3].public_key())
            .unwrap();
        assert_eq!(
            engines[3].my_index(),
            new_idx,
            "new validator my_index should be updated after epoch transition"
        );

        // Now test that the new validator can vote and the leader accepts it.
        let view = epoch_length + 1; // view 6
        let vs_epoch_1 = ValidatorSet::new(&infos_epoch_1, 1);
        let leader = LeaderSelector::leader_for_view(view, &vs_epoch_1);

        // Leader proposes a block.
        let block_hash = B256::repeat_byte(0xAB);
        engines[leader as usize]
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("leader BlockReady should succeed");

        // Get the proposal.
        let mut proposal = None;
        while let Ok(o) = rxs[leader as usize].try_recv() {
            if let EngineOutput::BroadcastMessage(msg @ ConsensusMessage::Proposal(_)) = o {
                proposal = Some(msg);
            }
        }
        let proposal = proposal.expect("leader should broadcast Proposal");

        // All non-leader validators process the proposal and vote.
        for i in 0..4 {
            if i as u32 != leader {
                engines[i]
                    .process_event(ConsensusEvent::Message(proposal.clone()))
                    .expect("should accept Proposal");
                if let ConsensusMessage::Proposal(p) = &proposal {
                    engines[i]
                        .process_event(ConsensusEvent::BlockImportedWithParent {
                            block_hash: p.block_hash,
                            parent_hash: p.justify_qc.block_hash,
                        })
                        .expect("should accept the import");
                }
            }
        }

        // Collect votes from all non-leaders (including the new validator #3)
        // and send them to the leader.
        for i in 0..4 {
            if i as u32 != leader {
                while let Ok(o) = rxs[i].try_recv() {
                    if let EngineOutput::SendToValidator(target, msg) = o {
                        if target == leader {
                            engines[leader as usize]
                                .process_event(ConsensusEvent::Message(msg))
                                .expect("leader should accept vote from any validator including new one");
                        }
                    }
                }
            }
        }

        // Leader should have formed a PrepareQC (quorum reached with 4 validators).
        let mut has_prepare_qc = false;
        while let Ok(o) = rxs[leader as usize].try_recv() {
            if matches!(
                o,
                EngineOutput::BroadcastMessage(ConsensusMessage::PrepareQC(_))
            ) {
                has_prepare_qc = true;
            }
        }
        assert!(
            has_prepare_qc,
            "leader should form PrepareQC with votes from all 4 validators (including newly added)"
        );
    }

    /// Builds an observer engine: 3 validators in the active set, plus a 4th secret
    /// key used as the local key (not in the set). `my_index` defaults to 0, but the
    /// local key is at no valid index — exactly the post-join hazard the guard targets.
    fn make_observer_engine(seed_base: u8) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
        let sks: Vec<_> = (0..4).map(|i| test_key(seed_base + i as u8)).collect();
        let infos: Vec<ValidatorInfo> = sks[..3]
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();

        let (output_tx, output_rx) = mpsc::channel(64);
        let engine = ConsensusEngine::new(
            0,
            sks[3].clone(),
            ValidatorSet::new(&infos, 0),
            60_000,
            120_000,
            output_tx,
        );
        (engine, output_rx)
    }

    /// Regression: observer-mode node (local key not in the set) must not broadcast
    /// a timeout. Otherwise it signs with its own key under sender=0, every receiver
    /// fails BLS verification, and on_timeout's self-process call returns
    /// InvalidSignature, stalling the node.
    #[test]
    fn test_observer_does_not_broadcast_timeout() {
        let (mut engine, mut output_rx) = make_observer_engine(0x70);
        assert!(!engine.is_local_validator_active_for_view(engine.current_view()));

        engine
            .on_timeout()
            .expect("on_timeout must succeed for observer");

        let broadcast_count = std::iter::from_fn(|| output_rx.try_recv().ok())
            .filter(|o| {
                matches!(
                    o,
                    EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(_))
                )
            })
            .count();
        assert_eq!(
            broadcast_count, 0,
            "observer must not broadcast Timeout messages"
        );
    }

    /// Regression: same observer guard for vote broadcast.
    #[test]
    fn test_observer_does_not_send_vote() {
        let (mut engine, mut output_rx) = make_observer_engine(0x80);

        engine
            .send_vote(engine.current_view(), B256::repeat_byte(0xCC))
            .expect("send_vote must succeed for observer (silent skip)");

        let vote_count = std::iter::from_fn(|| output_rx.try_recv().ok())
            .filter(|o| {
                matches!(
                    o,
                    EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                )
            })
            .count();
        assert_eq!(vote_count, 0, "observer must not send Vote messages");
    }

    #[test]
    fn test_engine_creation() {
        let (engine, _, _, _rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);
        assert_eq!(engine.current_phase(), Phase::WaitingForProposal);
    }

    #[test]
    fn test_engine_is_leader() {
        let (engine, _, _, _rx) = make_engine(4, 1);
        assert!(
            engine.is_current_leader(),
            "validator 1 should be leader at view 1"
        );

        let (engine, _, _, _rx) = make_engine(4, 0);
        assert!(
            !engine.is_current_leader(),
            "validator 0 should NOT be leader at view 1"
        );
    }

    #[test]
    fn test_is_leader_for_view_uses_staged_next_epoch_index() {
        let sks: Vec<_> = (0..4).map(|i| test_key(0x40 + i as u8)).collect();
        let infos_epoch_0: Vec<_> = sks
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let infos_epoch_1 = vec![
            infos_epoch_0[1].clone(),
            infos_epoch_0[2].clone(),
            infos_epoch_0[0].clone(),
            infos_epoch_0[3].clone(),
        ];

        let mut epoch_manager =
            EpochManager::with_epoch_length(ValidatorSet::new(&infos_epoch_0, 1), 1);
        epoch_manager
            .stage_next_epoch(&infos_epoch_1, 1)
            .expect("next epoch should stage");

        let (output_tx, _output_rx) = mpsc::channel(16);
        let engine = ConsensusEngine::with_epoch_manager(
            0,
            sks[0].clone(),
            epoch_manager,
            60000,
            120000,
            output_tx,
        );

        assert!(
            !engine.is_current_leader(),
            "validator 0 should not be leader in current epoch view 1"
        );
        assert!(
            engine.is_leader_for_view(2),
            "staged next epoch should make validator 0 leader for view 2 after re-indexing"
        );
    }

    #[test]
    fn test_engine_debug() {
        let (engine, _, _, _rx) = make_engine(1, 0);
        let debug_str = format!("{:?}", engine);
        assert!(debug_str.contains("ConsensusEngine"));
        assert!(debug_str.contains("my_index"));
    }

    /// Queued outputs remain ordered after a full channel drains. Synchronize
    /// the consumer rather than relying on OS scheduling within the retry
    /// deadline; the separate bounded-retry test covers an undrained channel.
    #[test]
    fn test_emit_preserves_order_after_a_full_channel_drains() {
        let (engine, _, _, mut rx) = make_engine_with_output_capacity(1, 0, 1);

        engine
            .emit(EngineOutput::ExecuteBlock(B256::repeat_byte(0xAB)))
            .expect("first output should fill the channel");

        let (drained_tx, drained_rx) = std::sync::mpsc::channel();
        let drain = std::thread::spawn(move || {
            let first = rx.blocking_recv().expect("expected first output");
            drained_tx.send(()).expect("notify first drain");
            let second = rx.blocking_recv().expect("expected second output");
            (first, second)
        });

        drained_rx.recv().expect("consumer drained the full channel");
        engine
            .emit(EngineOutput::ViewChanged { new_view: 2 })
            .expect("second output should preserve ordering");

        let (first, second) = drain.join().expect("drain thread should complete");
        assert!(
            matches!(first, EngineOutput::ExecuteBlock(hash) if hash == B256::repeat_byte(0xAB))
        );
        assert!(matches!(second, EngineOutput::ViewChanged { new_view: 2 }));
    }

    /// The retry budget is bounded: a consumer that never drains must not stall
    /// the engine forever. This is the deterministic half of the pair above —
    /// nothing drains, so the outcome does not depend on scheduling at all.
    #[test]
    fn test_emit_gives_up_when_the_consumer_never_drains() {
        let (engine, _, _, _rx) = make_engine_with_output_capacity(1, 0, 1);

        engine
            .emit(EngineOutput::ExecuteBlock(B256::repeat_byte(0xAB)))
            .expect("first output should fill the channel");

        let started = std::time::Instant::now();
        let result = engine.emit(EngineOutput::ViewChanged { new_view: 2 });
        let elapsed = started.elapsed();

        assert!(
            result.is_err(),
            "emit must give up rather than block the engine indefinitely"
        );
        // 3 retries x 500us of sleep. Asserted only as an upper bound, and a
        // generous one, so a loaded machine cannot fail it.
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "emit blocked for {elapsed:?}, far beyond its retry budget"
        );
    }

    #[test]
    fn test_try_form_tc_and_advance_uses_next_epoch_local_index_for_new_view() {
        use crate::protocol::quorum::TimeoutCollector;
        use crate::protocol::quorum::timeout_signing_message;

        let sks: Vec<_> = (0..4).map(|i| test_key(0x50 + i as u8)).collect();
        let infos_epoch_0: Vec<_> = sks
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let infos_epoch_1 = vec![
            infos_epoch_0[1].clone(),
            infos_epoch_0[2].clone(),
            infos_epoch_0[0].clone(),
            infos_epoch_0[3].clone(),
        ];

        let mut epoch_manager =
            EpochManager::with_epoch_length(ValidatorSet::new(&infos_epoch_0, 1), 1);
        epoch_manager
            .stage_next_epoch(&infos_epoch_1, 1)
            .expect("next epoch should stage");

        let (output_tx, mut output_rx) = mpsc::channel(16);
        let mut engine = ConsensusEngine::with_epoch_manager(
            0,
            sks[0].clone(),
            epoch_manager,
            60000,
            120000,
            output_tx,
        );

        let mut collector = TimeoutCollector::new(1, 4);
        let msg = timeout_signing_message(1);
        for signer in [0u32, 1, 2] {
            collector
                .add_verified_timeout(
                    signer,
                    sks[signer as usize].sign(&msg),
                    QuorumCertificate::genesis(),
                )
                .expect("timeout should add");
        }
        engine.timeout_collector = Some(collector);

        engine
            .try_form_tc_and_advance(1, 2)
            .expect("TC should form and advance");

        let outputs: Vec<_> = std::iter::from_fn(|| output_rx.try_recv().ok()).collect();
        let emitted_new_view = outputs.iter().find_map(|output| match output {
            EngineOutput::BroadcastMessage(ConsensusMessage::NewView(nv)) => Some(nv.clone()),
            _ => None,
        });

        assert_eq!(engine.epoch_manager.current_epoch(), 1);
        assert_eq!(engine.my_index, 2);
        assert!(matches!(
            emitted_new_view,
            Some(nv) if nv.view == 2 && nv.leader == 2
        ));
    }

    #[test]
    fn test_engine_block_ready_non_leader() {
        let (mut engine, _, _, _rx) = make_engine(4, 0);
        engine
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xAA), None))
            .expect("non-leader block ready should succeed");
        assert_eq!(engine.current_phase(), Phase::WaitingForProposal);
    }

    #[test]
    fn test_engine_block_ready_as_leader() {
        let (mut engine, _, _, mut rx) = make_engine(1, 0);
        let block_hash = B256::repeat_byte(0xBB);

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("leader block ready should succeed");

        // Single-validator: consensus completes in one call, advancing to view 2.
        assert_eq!(engine.current_view(), 2);
        assert_eq!(engine.current_phase(), Phase::WaitingForProposal);

        let mut outputs = vec![];
        while let Ok(output) = rx.try_recv() {
            outputs.push(output);
        }

        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
        )));
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::PrepareQC(_))
        )));
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Decide(_))
        )));
        assert!(outputs.iter().any(
            |o| matches!(o, EngineOutput::BlockCommitted { block_hash: h, .. } if *h == block_hash)
        ));
    }

    #[test]
    fn test_engine_proposal_wrong_view() {
        let (mut engine, sks, _, _rx) = make_engine(4, 0);

        use crate::protocol::quorum::signing_message;
        let msg = signing_message(0, &B256::repeat_byte(0xCC));
        let sig = sks[1].sign(&msg);
        let proposal = n42_primitives::consensus::Proposal {
            view: 0,
            block_hash: B256::repeat_byte(0xCC),
            justify_qc: QuorumCertificate::genesis(),
            proposer: 1,
            signature: sig,
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        // View 0 is no view of the protocol: its only justify would be the
        // genesis QC, which is not for an earlier view (AM36 item 5).
        let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal,
        )));
        assert!(matches!(
            result,
            Err(ConsensusError::InvalidQC { view: 0, .. })
        ));
    }

    #[test]
    fn test_engine_proposal_wrong_proposer() {
        use crate::protocol::quorum::signing_message;
        let (mut engine, sks, _, _rx) = make_engine(4, 0);

        let msg = signing_message(1, &B256::repeat_byte(0xDD));
        let sig = sks[0].sign(&msg);
        let proposal = n42_primitives::consensus::Proposal {
            view: 1,
            block_hash: B256::repeat_byte(0xDD),
            justify_qc: QuorumCertificate::genesis(),
            proposer: 0,
            signature: sig,
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal,
        )));
        assert!(result.is_err());
        match result.unwrap_err() {
            crate::error::ConsensusError::InvalidProposer {
                expected, actual, ..
            } => {
                assert_eq!(expected, 1);
                assert_eq!(actual, 0);
            }
            other => panic!("expected InvalidProposer, got: {:?}", other),
        }
    }

    #[test]
    fn test_engine_valid_proposal_votes_immediately() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);

        let block_hash = B256::repeat_byte(0xEE);
        let msg = crate::protocol::quorum::proposal_signing_message(1, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: 1,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 1,
            signature: sks[1].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        deliver_proposal(&mut engine, proposal).expect("valid proposal should be accepted");

        assert_eq!(engine.current_phase(), Phase::Voting);

        let mut outputs = vec![];
        while let Ok(output) = rx.try_recv() {
            outputs.push(output);
        }

        // Optimistic Voting: vote is sent immediately with the Proposal, no BlockData wait.
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::ExecuteBlock(h) if *h == block_hash))
        );
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
        )));
    }

    #[test]
    fn test_signed_double_proposal_emits_evidence_in_both_arrival_orders() {
        let hash_a = B256::repeat_byte(0xA1);
        let hash_b = B256::repeat_byte(0xB2);

        for (first_hash, second_hash) in [(hash_a, hash_b), (hash_b, hash_a)] {
            let (mut engine, sks, _, mut rx) = make_engine(4, 0);

            deliver_proposal(&mut engine, signed_test_proposal(1, first_hash, 1, &sks[1]))
                .expect("first signed proposal should be accepted");

            let mut first_outputs = Vec::new();
            while let Ok(output) = rx.try_recv() {
                first_outputs.push(output);
            }
            assert_eq!(
                first_outputs
                    .iter()
                    .filter(|output| matches!(
                        output,
                        EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                    ))
                    .count(),
                1,
                "the first valid proposal must produce exactly one R1 vote"
            );
            assert!(
                !first_outputs
                    .iter()
                    .any(|output| matches!(output, EngineOutput::EquivocationDetected { .. }))
            );

            deliver_proposal(
                &mut engine,
                signed_test_proposal(1, second_hash, 1, &sks[1]),
            )
            .expect("second signed proposal should be recorded as equivocation");

            let mut second_outputs = Vec::new();
            while let Ok(output) = rx.try_recv() {
                second_outputs.push(output);
            }
            assert!(second_outputs.iter().any(|output| matches!(
                output,
                EngineOutput::EquivocationDetected {
                    view: 1,
                    validator: 1,
                    hash1,
                    hash2,
                    ..
                } if *hash1 == first_hash && *hash2 == second_hash
            )));
            assert_equivocation_proof_verifies(&second_outputs, EquivocationKind::Proposal);
            assert!(
                !second_outputs.iter().any(|output| matches!(
                    output,
                    EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                        | EngineOutput::ExecuteBlock(_)
                )),
                "an equivocating second proposal must not trigger execution or another vote"
            );
        }
    }

    #[test]
    fn test_same_block_different_validator_changes_is_proposal_equivocation() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xA5);
        let first_changes = Some(vec![ValidatorChange::Remove {
            address: Address::with_last_byte(2),
        }]);
        let second_changes = Some(vec![ValidatorChange::Remove {
            address: Address::with_last_byte(3),
        }]);
        let make_proposal = |changes: Option<Vec<ValidatorChange>>| {
            let message =
                crate::protocol::quorum::proposal_signing_message(1, &block_hash, &changes);
            Proposal {
                view: 1,
                block_hash,
                justify_qc: QuorumCertificate::genesis(),
                proposer: 1,
                signature: sks[1].sign(&message),
                prepare_qc: None,
                tx_root_hash: None,
                validator_changes: changes,
            }
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                make_proposal(first_changes),
            )))
            .expect("first signed proposal should be accepted");
        while rx.try_recv().is_ok() {}

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                make_proposal(second_changes),
            )))
            .expect("different signed changes for the same block are equivocation");

        let mut outputs = Vec::new();
        while let Ok(output) = rx.try_recv() {
            outputs.push(output);
        }
        assert!(outputs.iter().any(|output| matches!(
            output,
            EngineOutput::EquivocationDetected {
                view: 1,
                validator: 1,
                hash1,
                hash2,
                ..
            } if hash1 != hash2
        )));
        assert!(!outputs.iter().any(|output| matches!(
            output,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                | EngineOutput::ExecuteBlock(_)
        )));
    }

    #[test]
    fn test_forged_proposal_is_rejected_without_poisoning_equivocation_tracker() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        let forged_hash = B256::repeat_byte(0xF0);
        let valid_hash = B256::repeat_byte(0xA1);

        let forged = signed_test_proposal(1, forged_hash, 1, &sks[2]);
        assert!(matches!(
            deliver_proposal(&mut engine, forged),
            Err(crate::error::ConsensusError::InvalidSignature {
                view: 1,
                validator_index: 1,
            })
        ));
        assert!(
            rx.try_recv().is_err(),
            "a forged proposal must emit nothing"
        );

        deliver_proposal(&mut engine, signed_test_proposal(1, valid_hash, 1, &sks[1]))
            .expect("a valid proposal after a forgery should still be accepted");

        let mut outputs = Vec::new();
        while let Ok(output) = rx.try_recv() {
            outputs.push(output);
        }
        assert!(outputs.iter().any(|output| matches!(
            output,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote))
                if vote.block_hash == valid_hash
        )));
        assert!(
            !outputs
                .iter()
                .any(|output| matches!(output, EngineOutput::EquivocationDetected { .. }))
        );
    }

    #[test]
    fn test_engine_block_imported_before_proposal() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xEE);

        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash,
                parent_hash: B256::repeat_byte(0x01),
            })
            .expect("BlockImported before proposal should succeed");

        assert!(engine.imported_blocks.contains(&block_hash));

        let msg = crate::protocol::quorum::proposal_signing_message(1, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: 1,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 1,
            signature: sks[1].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("valid proposal should be accepted");

        let mut outputs = vec![];
        while let Ok(output) = rx.try_recv() {
            outputs.push(output);
        }

        // Optimistic Voting: vote sent immediately regardless of BlockData status.
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
        )));
    }

    #[test]
    fn test_h2_vote_refuses_a_proposal_that_does_not_extend_its_justify() {
        // A justify QC at view 1 certifies `certified`; view 2's proposal has
        // to be its child. A sibling (same parent as `certified`) is what a
        // leader proposes from a head that never imported `certified`.
        let genesis = B256::repeat_byte(0x42);
        let certified = B256::repeat_byte(0xA1);
        let vote_after = |block: B256, parent: B256| {
            let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
            enable_test_h2(&mut engine);
            let mut proposal = signed_h2_test_proposal(&engine, 2, block, 2, &sks[2]);
            // Signed under the H2 profile, as the fleet's QCs are.
            let mut collector = crate::protocol::quorum::VoteCollector::new(1, certified, vs.len());
            let message = engine.signing_profile.vote_message(1, certified);
            for i in [0u32, 1, 2] {
                collector
                    .add_vote(i, engine.signing_profile.sign(&sks[i as usize], &message))
                    .unwrap();
            }
            proposal.justify_qc = collector
                .build_qc_with_profile_message(&vs, &message, engine.signing_profile)
                .unwrap();
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                    proposal,
                )))
                .expect("the proposal itself is valid");
            assert_eq!(
                engine.current_view(),
                2,
                "the justify QC carries the engine to view 2"
            );
            engine
                .process_event(ConsensusEvent::BlockImportedWithParent {
                    block_hash: block,
                    parent_hash: parent,
                })
                .expect("import is reported");
            std::iter::from_fn(|| rx.try_recv().ok()).any(|output| {
                matches!(
                    output,
                    EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                )
            })
        };
        assert!(
            !vote_after(B256::repeat_byte(0xB2), genesis),
            "a sibling of the certified block must not get a vote"
        );
        assert!(
            vote_after(B256::repeat_byte(0xC3), certified),
            "a child of the certified block gets one"
        );
    }

    #[test]
    fn test_h2_vote_waits_for_execution_import() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        enable_test_h2(&mut engine);
        let block_hash = B256::repeat_byte(0xE1);
        let proposal = signed_h2_test_proposal(&engine, 1, block_hash, 1, &sks[1]);

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("H2 proposal should be accepted");

        let before_import: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(before_import.iter().any(
            |output| matches!(output, EngineOutput::ExecuteBlock(hash) if *hash == block_hash)
        ));
        assert!(!before_import.iter().any(|output| matches!(
            output,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
        )));

        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash,
                parent_hash: TEST_H2_GENESIS,
            })
            .expect("execution-valid import should release the H2 vote");
        let after_import: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(after_import.iter().any(|output| matches!(
            output,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote))
                if vote.block_hash == block_hash && vote.view == 1
        )));
    }

    #[test]
    fn test_h2_import_before_proposal_still_checks_justify_parent() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        enable_test_h2(&mut engine);
        let certified = B256::repeat_byte(0xA1);
        let sibling = B256::repeat_byte(0xB2);
        let stale_parent = B256::repeat_byte(0x42);

        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: sibling,
                parent_hash: stale_parent,
            })
            .expect("early import should be cached with its parent");

        let mut proposal = signed_h2_test_proposal(&engine, 2, sibling, 2, &sks[2]);
        let mut collector = crate::protocol::quorum::VoteCollector::new(1, certified, vs.len());
        let message = engine.signing_profile.vote_message(1, certified);
        for i in [0u32, 1, 2] {
            collector
                .add_vote(i, engine.signing_profile.sign(&sks[i as usize], &message))
                .unwrap();
        }
        proposal.justify_qc = collector
            .build_qc_with_profile_message(&vs, &message, engine.signing_profile)
            .unwrap();
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("the proposal itself is valid");

        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok()).any(|output| matches!(
                output,
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
            )),
            "an early imported sibling must not bypass extends-justify"
        );
    }

    #[test]
    fn test_h2_import_before_proposal_votes_immediately() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        enable_test_h2(&mut engine);
        let block_hash = B256::repeat_byte(0xE2);
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash,
                parent_hash: TEST_H2_GENESIS,
            })
            .expect("early execution-valid import should be cached");
        let proposal = signed_h2_test_proposal(&engine, 1, block_hash, 1, &sks[1]);

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("H2 proposal should use prior import evidence");

        assert!(
            std::iter::from_fn(|| rx.try_recv().ok()).any(|output| matches!(
                output,
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote))
                    if vote.block_hash == block_hash && vote.view == 1
            ))
        );
    }

    #[test]
    fn test_h2_import_evidence_survives_view_change() {
        let (mut engine, _, _, mut rx) = make_engine(4, 0);
        enable_test_h2(&mut engine);
        let block_hash = B256::repeat_byte(0xE3);
        engine
            .process_event(ConsensusEvent::BlockImported(block_hash))
            .expect("import should be cached");
        engine.advance_to_view(2).expect("view should advance");
        while rx.try_recv().is_ok() {}

        assert!(engine.imported_blocks.contains(&block_hash));
        assert_eq!(engine.imported_block_fifo.front(), Some(&block_hash));
    }

    #[test]
    fn test_engine_timeout_clears_state() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xEE);

        let msg = crate::protocol::quorum::proposal_signing_message(1, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: 1,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 1,
            signature: sks[1].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("proposal should succeed");
        while rx.try_recv().is_ok() {}

        // The timeout clears the proposal; import evidence is kept.
        engine.on_timeout().expect("timeout should succeed");
        assert!(engine.pending_proposal.is_none());
    }

    #[test]
    fn test_engine_timeout() {
        let (mut engine, _, _, mut rx) = make_engine(4, 0);

        engine.on_timeout().expect("timeout should succeed");

        assert_eq!(engine.current_phase(), Phase::TimedOut);
        let output = rx.try_recv().expect("should have timeout output");
        assert!(matches!(
            output,
            EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(_))
        ));
    }

    #[test]
    fn test_engine_vote_non_leader_ignored() {
        use crate::protocol::quorum::signing_message;
        let (mut engine, sks, _, _rx) = make_engine(4, 0);

        let msg = signing_message(1, &B256::repeat_byte(0xAA));
        let vote = Vote {
            view: 1,
            block_hash: B256::repeat_byte(0xAA),
            voter: 1,
            signature: sks[1].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
            .expect("vote to non-leader should not error");
    }

    #[test]
    fn test_engine_pacemaker_accessible() {
        let (engine, _, _, _rx) = make_engine(1, 0);
        assert!(!engine.pacemaker().is_timed_out());
    }

    #[test]
    fn test_full_consensus_4_validators() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        let (mut engine, sks, _vs, mut rx) = make_engine(4, 1);
        let block_hash = B256::repeat_byte(0xF1);
        let view = 1u64;

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("block ready should succeed");

        assert_eq!(engine.current_phase(), Phase::Voting);
        while rx.try_recv().is_ok() {}

        // Two more validators vote (leader already has 1 self-vote).
        for i in [0u32, 2] {
            let msg = signing_message(view, &block_hash);
            let vote = Vote {
                view,
                block_hash,
                voter: i,
                signature: sks[i as usize].sign(&msg),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                .expect("vote should succeed");
        }

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::PrepareQC(_))
        )));

        // Two commit votes (leader already self-voted for Round 2).
        for i in [0u32, 2] {
            let msg = commit_signing_message(view, &block_hash, &alloy_primitives::B256::ZERO);
            let cv = CommitVote {
                view,
                block_hash,
                voter: i,
                signature: sks[i as usize].sign(&msg),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(cv)))
                .expect("commit vote should succeed");
        }

        assert_eq!(engine.current_view(), 2);
        assert_eq!(engine.current_phase(), Phase::WaitingForProposal);

        outputs.clear();
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Decide(_))
        )));
        assert!(outputs.iter().any(|o| matches!(o, EngineOutput::BlockCommitted { block_hash: h, view: v, .. } if *h == block_hash && *v == view)));
    }

    #[test]
    fn test_duplicate_commit_vote_ignored() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        let (mut engine, sks, _vs, mut rx) = make_engine(4, 1);
        let block_hash = B256::repeat_byte(0xF4);
        let view = 1u64;

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("block ready should succeed");
        while rx.try_recv().is_ok() {}

        for i in [0u32, 2] {
            let msg = signing_message(view, &block_hash);
            let vote = Vote {
                view,
                block_hash,
                voter: i,
                signature: sks[i as usize].sign(&msg),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                .expect("vote should succeed");
        }
        while rx.try_recv().is_ok() {}

        let msg = commit_signing_message(view, &block_hash, &alloy_primitives::B256::ZERO);
        let dup_sig = sks[0].sign(&msg);
        let dup_commit_vote = CommitVote {
            view,
            block_hash,
            voter: 0,
            signature: dup_sig.clone(),
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(
                dup_commit_vote.clone(),
            )))
            .expect("first commit vote should succeed");
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(
                dup_commit_vote,
            )))
            .expect("duplicate commit vote delivery should be ignored");

        let cv = CommitVote {
            view,
            block_hash,
            voter: 2,
            signature: sks[2].sign(&msg),
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(cv)))
            .expect("distinct commit vote should succeed");

        assert_eq!(engine.current_view(), 2);
        assert_eq!(engine.current_phase(), Phase::WaitingForProposal);
    }

    #[test]
    fn test_validator_receives_prepare_qc() {
        use crate::protocol::quorum::{VoteCollector, signing_message};

        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xF2);
        let view = 1u64;

        let prop_msg = crate::protocol::quorum::proposal_signing_message(view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 1,
            signature: sks[1].sign(&prop_msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("proposal should succeed");
        engine
            .process_event(ConsensusEvent::BlockImported(block_hash))
            .expect("BlockImported should succeed");
        while rx.try_recv().is_ok() {}

        let mut collector = VoteCollector::new(view, block_hash, vs.len());
        for i in 0..3u32 {
            let msg = signing_message(view, &block_hash);
            collector.add_vote(i, sks[i as usize].sign(&msg)).unwrap();
        }
        let qc = collector.build_qc(&vs).unwrap();

        let prepare_qc = n42_primitives::consensus::PrepareQC {
            view,
            block_hash,
            qc,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                prepare_qc.clone(),
            )))
            .expect("PrepareQC should succeed");
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                prepare_qc,
            )))
            .expect("duplicate PrepareQC should be safely suppressed");

        assert_eq!(engine.current_phase(), Phase::PreCommit);

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        let commit_vote_count = outputs
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    EngineOutput::SendToValidator(1, ConsensusMessage::CommitVote(cv))
                    if cv.view == view && cv.block_hash == block_hash
                )
            })
            .count();
        assert_eq!(
            commit_vote_count, 1,
            "validator must send at most one CommitVote in a view"
        );
    }

    #[derive(Debug, Default)]
    struct RecordingVoteLog(std::sync::Mutex<Vec<String>>);

    impl VoteLogWriter for RecordingVoteLog {
        fn record_vote(&self, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("vote:{view}"));
            Ok(())
        }

        fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("commit:{view}"));
            Ok(())
        }

        fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("timeout:{view}"));
            Ok(())
        }

        fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("floor:{view}"));
            Ok(())
        }

        fn record_lock(&self, qc: &QuorumCertificate) -> ConsensusResult<()> {
            self.0.lock().unwrap().push(format!("lock:{}", qc.view));
            Ok(())
        }

        fn ensure_block_durable(
            &self,
            view: u64,
            _block_hash: B256,
        ) -> ConsensusResult<crate::BlockDurability> {
            self.0.lock().unwrap().push(format!("block:{view}"));
            Ok(crate::BlockDurability::Durable)
        }
    }

    /// A vote log standing in for the AM35 block journal. It owns the
    /// engine's output receiver and drains it on every call, so the event
    /// list shows exactly which outputs left the engine before each durable
    /// write: an R2 vote emitted before the journal fsync would appear before
    /// `block:durable`.
    #[derive(Debug)]
    struct OrderingVoteLog {
        events: std::sync::Mutex<Vec<String>>,
        outputs: std::sync::Mutex<mpsc::Receiver<EngineOutput>>,
        available: std::sync::atomic::AtomicBool,
    }

    impl OrderingVoteLog {
        fn new(outputs: mpsc::Receiver<EngineOutput>, available: bool) -> Self {
            Self {
                events: Default::default(),
                outputs: std::sync::Mutex::new(outputs),
                available: std::sync::atomic::AtomicBool::new(available),
            }
        }

        fn push(&self, event: String) {
            self.drain();
            self.events.lock().unwrap().push(event);
        }

        fn drain(&self) {
            let mut outputs = self.outputs.lock().unwrap();
            while let Ok(output) = outputs.try_recv() {
                let label = match output {
                    EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(cv)) => {
                        format!("out:commit_vote:{}", cv.view)
                    }
                    EngineOutput::BroadcastMessage(ConsensusMessage::PrepareQC(pqc)) => {
                        format!("out:prepare_qc:{}", pqc.view)
                    }
                    EngineOutput::BroadcastMessage(ConsensusMessage::Decide(d)) => {
                        format!("out:decide:{}", d.view)
                    }
                    EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) => {
                        format!("out:timeout:{}", t.view)
                    }
                    _ => continue,
                };
                self.events.lock().unwrap().push(label);
            }
        }

        fn events(&self) -> Vec<String> {
            self.drain();
            self.events.lock().unwrap().clone()
        }
    }

    impl VoteLogWriter for OrderingVoteLog {
        fn record_vote(&self, view: u64) -> ConsensusResult<()> {
            self.push(format!("vote:{view}"));
            Ok(())
        }

        fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
            self.push(format!("commit:{view}"));
            Ok(())
        }

        fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
            self.push(format!("timeout:{view}"));
            Ok(())
        }

        fn record_timeout_count(&self, view: u64, count: u32) -> ConsensusResult<()> {
            self.push(format!("count:{view}:{count}"));
            Ok(())
        }

        fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
            self.push(format!("floor:{view}"));
            Ok(())
        }

        fn record_lock(&self, qc: &QuorumCertificate) -> ConsensusResult<()> {
            self.push(format!("lock:{}", qc.view));
            Ok(())
        }

        fn ensure_block_durable(
            &self,
            view: u64,
            block_hash: B256,
        ) -> ConsensusResult<crate::BlockDurability> {
            if self.available.load(std::sync::atomic::Ordering::SeqCst) {
                self.push(format!("block:durable:{view}"));
                Ok(crate::BlockDurability::Durable)
            } else {
                self.push(format!("block:unavailable:{view}"));
                Ok(crate::BlockDurability::Unavailable { missing: block_hash })
            }
        }
    }

    /// AM35: a follower's R2 vote leaves the engine only after the block is
    /// durable, then the lock, then the R2 vote-log record. While the block
    /// data is missing the vote is held; staging the data releases it.
    #[test]
    fn test_follower_r2_never_leaves_before_block_journal_fsync() {
        let (_fresh_engine, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, output_rx) = mpsc::channel(64);
        let log = Arc::new(OrderingVoteLog::new(output_rx, false));
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            0,
            sks[0].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log.clone(),
        );
        let block_hash = B256::repeat_byte(0xD1);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 1,
                    block_hash,
                    qc: build_test_prepare_qc(1, block_hash, &sks, &vs, &[0, 1, 2]),
                },
            )))
            .unwrap();
        assert_eq!(log.events(), ["block:unavailable:1"]);
        assert!(engine.holds_commit_vote_for(block_hash));
        assert_eq!(engine.last_commit_voted_view(), 0, "no R2 recorded while held");

        // Staging another block's data changes nothing.
        engine
            .process_event(ConsensusEvent::BlockDataStaged(B256::repeat_byte(0xEE)))
            .unwrap();
        assert_eq!(log.events(), ["block:unavailable:1"]);

        log.available.store(true, std::sync::atomic::Ordering::SeqCst);
        engine
            .process_event(ConsensusEvent::BlockDataStaged(block_hash))
            .unwrap();
        assert_eq!(
            log.events(),
            [
                "block:unavailable:1",
                "block:durable:1",
                "lock:1",
                "commit:1",
                "out:commit_vote:1"
            ]
        );
        assert!(!engine.holds_commit_vote_for(block_hash));
        assert!(engine.view_timing.r2_persist_us.is_some());
    }

    /// AM35: the leader's own R2 counts toward the CommitQC quorum, so it is
    /// gated exactly like a follower's: no lock, no R2 record and no self
    /// signature until the block is durable.
    #[test]
    fn test_leader_r2_self_vote_is_gated_on_block_durability() {
        use crate::protocol::quorum::signing_message;

        let (_fresh_engine, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, output_rx) = mpsc::channel(64);
        let log = Arc::new(OrderingVoteLog::new(output_rx, false));
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            1,
            sks[1].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log.clone(),
        );
        let block_hash = B256::repeat_byte(0xD2);
        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .unwrap();
        for voter in [0u32, 2] {
            let vote = Vote {
                view: 1,
                block_hash,
                voter,
                signature: sks[voter as usize].sign(&signing_message(1, &block_hash)),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                .unwrap();
        }
        assert_eq!(
            log.events(),
            ["vote:1", "out:prepare_qc:1", "block:unavailable:1"],
            "PrepareQC goes out, the self R2 waits"
        );
        assert!(engine.holds_commit_vote_for(block_hash));
        assert_eq!(engine.last_commit_voted_view(), 0);

        log.available.store(true, std::sync::atomic::Ordering::SeqCst);
        engine
            .process_event(ConsensusEvent::BlockDataStaged(block_hash))
            .unwrap();
        assert_eq!(
            log.events(),
            [
                "vote:1",
                "out:prepare_qc:1",
                "block:unavailable:1",
                "block:durable:1",
                "lock:1",
                "commit:1"
            ]
        );
        assert_eq!(engine.last_commit_voted_view(), 1);
        assert!(!engine.holds_commit_vote_for(block_hash));
    }

    /// A CommitVote can help commit a block, so the lock it rests on must be
    /// durable first; otherwise a restart accepts a conflicting proposal.
    #[test]
    fn test_follower_makes_lock_durable_before_commit_vote() {
        let (_fresh_engine, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, mut output_rx) = mpsc::channel(32);
        let log = Arc::new(RecordingVoteLog::default());
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            0,
            sks[0].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log.clone(),
        );
        let block_hash = B256::repeat_byte(0xC8);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 1,
                    block_hash,
                    qc: build_test_prepare_qc(1, block_hash, &sks, &vs, &[0, 1, 2]),
                },
            )))
            .unwrap();

        assert_eq!(*log.0.lock().unwrap(), ["block:1", "lock:1", "commit:1"]);
        assert!(output_rx.try_recv().is_ok());
    }

    #[test]
    fn test_leader_makes_lock_durable_before_commit_self_vote() {
        use crate::protocol::quorum::signing_message;

        let (_fresh_engine, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, mut output_rx) = mpsc::channel(32);
        let log = Arc::new(RecordingVoteLog::default());
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            1,
            sks[1].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log.clone(),
        );
        let block_hash = B256::repeat_byte(0xC9);
        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .unwrap();
        for voter in [0u32, 2] {
            let vote = Vote {
                view: 1,
                block_hash,
                voter,
                signature: sks[voter as usize].sign(&signing_message(1, &block_hash)),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                .unwrap();
        }

        assert_eq!(*log.0.lock().unwrap(), ["vote:1", "block:1", "lock:1", "commit:1"]);
        assert!(output_rx.try_recv().is_ok());
    }

    /// AM50 1b source (b): the lock extension of a CommitQC a native leader
    /// forms itself carries that QC's changes hash (its own CommitQC is an
    /// authoritative source, 1c (ii)).
    #[test]
    fn test_leader_commit_writes_its_changes_hash_with_the_lock() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        #[derive(Debug, Default)]
        struct ExtLog(std::sync::Mutex<Vec<(u64, Option<crate::DurableLockExt>)>>);
        impl VoteLogWriter for ExtLog {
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
            fn record_lock_ext(
                &self,
                qc: &QuorumCertificate,
                ext: Option<&crate::DurableLockExt>,
            ) -> ConsensusResult<()> {
                self.0.lock().unwrap().push((qc.view, ext.copied()));
                Ok(())
            }
        }

        let (_fresh_engine, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, mut output_rx) = mpsc::channel(64);
        let log = Arc::new(ExtLog::default());
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            1,
            sks[1].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log.clone(),
        );
        let block_hash = B256::repeat_byte(0xCA);
        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .unwrap();
        for voter in [0u32, 2] {
            let vote = Vote {
                view: 1,
                block_hash,
                voter,
                signature: sks[voter as usize].sign(&signing_message(1, &block_hash)),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                .unwrap();
        }
        for voter in [0u32, 2] {
            let commit_vote = CommitVote {
                view: 1,
                block_hash,
                voter,
                signature: sks[voter as usize].sign(&commit_signing_message(
                    1,
                    &block_hash,
                    &B256::ZERO,
                )),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(
                    commit_vote,
                )))
                .unwrap();
        }
        while output_rx.try_recv().is_ok() {}

        assert_eq!(engine.last_committed_qc().view, 1, "the leader committed");
        // Its own R2 made the prepare QC(1) the durable lock (no hash: a
        // prepare-domain lock needs none), so the CommitQC(1) is not
        // rewritten here; when the leader's lock is below the view (no own
        // R2, E7a) `advance_durable_lock_on_commit` writes the CommitQC with
        // this extension.
        let writes = log.0.lock().unwrap().clone();
        assert_eq!(writes.len(), 1, "{writes:?}");
        let commit_qc = engine.last_committed_qc().clone();
        assert_eq!(
            engine
                .durable_lock_ext(&commit_qc)
                .and_then(|ext| ext.changes_hash),
            Some(B256::ZERO)
        );
    }

    /// A follower that never sent R2 (its import was too slow) still commits
    /// on the Decide; its durable lock must follow the CommitQC, or every
    /// snapshot is refused for `last_committed_qc.view > locked_qc.view`.
    #[test]
    fn test_decide_without_own_commit_vote_advances_durable_lock() {
        let (_fresh_engine, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, _output_rx) = mpsc::channel(32);
        let log = Arc::new(RecordingVoteLog::default());
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            3,
            sks[3].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log.clone(),
        );
        let block_hash = B256::repeat_byte(0xDA);
        let commit_qc = build_test_commit_qc(1, block_hash, &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                view: 1,
                block_hash,
                commit_qc,
                validator_changes_hash: B256::ZERO,
            })))
            .unwrap();

        assert_eq!(engine.last_committed_qc().view, 1);
        assert_eq!(engine.durable_locked_qc().view, 1);
        assert_eq!(engine.durable_locked_qc().block_hash, block_hash);
        // Persisted as the durable lock; no R2 was recorded for this node.
        assert_eq!(*log.0.lock().unwrap(), ["lock:1"]);
    }

    /// devlog-283: the committed-head marker journal of a test engine;
    /// `fail` makes every marker write fail.
    #[derive(Debug, Default)]
    struct MarkerLog {
        marks: std::sync::Mutex<Vec<(u64, B256)>>,
        fail: bool,
    }
    impl VoteLogWriter for MarkerLog {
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
        fn record_committed_head(&self, qc: &QuorumCertificate) -> ConsensusResult<()> {
            if self.fail {
                return Err(ConsensusError::VoteLogFsync("disk full".into()));
            }
            self.marks.lock().unwrap().push((qc.view, qc.block_hash));
            Ok(())
        }
    }

    fn follower_with(log: Arc<MarkerLog>) -> (ConsensusEngine, Vec<BlsSecretKey>, ValidatorSet) {
        let (_fresh_engine, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, output_rx) = mpsc::channel(64);
        std::mem::forget(output_rx);
        let engine = ConsensusEngine::with_recovered_state_and_vote_log(
            3,
            sks[3].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log,
        );
        (engine, sks, vs)
    }

    fn decide(engine: &mut ConsensusEngine, sks: &[BlsSecretKey], vs: &ValidatorSet, view: u64) {
        let block_hash = B256::repeat_byte(view as u8);
        let commit_qc = build_test_commit_qc(view, block_hash, sks, vs, &[0, 1, 2]);
        let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
            view,
            block_hash,
            commit_qc,
            validator_changes_hash: B256::ZERO,
        })));
    }

    /// devlog-283: every commit writes the marker C, in view order; a
    /// repeated Decide does not rewrite it.
    #[test]
    fn test_commit_writes_the_committed_head_marker() {
        let log = Arc::new(MarkerLog::default());
        let (mut engine, sks, vs) = follower_with(log.clone());
        decide(&mut engine, &sks, &vs, 1);
        decide(&mut engine, &sks, &vs, 1);
        assert_eq!(engine.last_committed_qc().view, 1);
        assert_eq!(*log.marks.lock().unwrap(), [(1, B256::repeat_byte(1))]);
        assert!(!engine.round_state.commit_marker_failed());
    }

    /// devlog-283 point 2: a failed marker write is fail-closed: no Round-1
    /// vote, no CommitVote and no proposal afterwards, in any later view.
    #[test]
    fn test_failed_committed_head_write_stops_votes_and_proposals() {
        let log = Arc::new(MarkerLog {
            fail: true,
            ..Default::default()
        });
        let (mut engine, sks, vs) = follower_with(log);
        decide(&mut engine, &sks, &vs, 1);
        assert_eq!(engine.last_committed_qc().view, 1, "the view still follows");
        assert!(engine.round_state.commit_marker_failed());
        // Said when it fails, and again each minute, on the tick.
        assert!(!engine.tell_failed_marker());
        for _ in 0..2 {
            let minute = std::time::Duration::from_secs(60);
            engine.round_state.age_commit_marker_line(minute);
            assert!(engine.tell_failed_marker());
            assert!(!engine.tell_failed_marker());
            engine.round_state.age_commit_marker_line(minute);
            engine.enter_known_commit().unwrap();
            assert!(!engine.tell_failed_marker());
        }
        for view in [2, 3, 50] {
            assert!(!engine.round_state.may_vote_in(view), "{view}");
            assert!(!engine.round_state.may_commit_vote_in(view), "{view}");
        }
        // The proposal refusal is checked on a leader in propose_gate.rs.
        engine.round_state.set_votes_suspended(false);
        assert!(
            !engine.round_state.may_vote_in(4),
            "a rejoin does not clear it"
        );
    }

    /// devlog-283 step 3: a resolver whose verdicts the test sets.
    #[derive(Debug)]
    struct Scripted {
        vote: std::sync::Mutex<crate::committed_head::Verdict>,
        child: std::sync::Mutex<crate::committed_head::Verdict>,
    }

    impl Scripted {
        fn new(verdict: crate::committed_head::Verdict) -> Arc<Self> {
            Arc::new(Self {
                vote: std::sync::Mutex::new(verdict),
                child: std::sync::Mutex::new(verdict),
            })
        }
        fn set(&self, verdict: crate::committed_head::Verdict) {
            *self.vote.lock().unwrap() = verdict;
            *self.child.lock().unwrap() = verdict;
        }
    }

    /// A fork was found.
    #[derive(Debug)]
    struct Halted;

    impl crate::committed_head::CommittedHeadResolver for Halted {
        fn verdict(&self, _: B256, _: Option<B256>) -> crate::committed_head::Verdict {
            crate::committed_head::Verdict::Allow
        }
        fn child_verdict(&self, _: B256) -> crate::committed_head::Verdict {
            crate::committed_head::Verdict::Allow
        }
        fn diverged(&self) -> bool {
            true
        }
    }

    impl crate::committed_head::CommittedHeadResolver for Scripted {
        fn verdict(&self, _block: B256, _parent: Option<B256>) -> crate::committed_head::Verdict {
            *self.vote.lock().unwrap()
        }
        fn child_verdict(&self, _parent: B256) -> crate::committed_head::Verdict {
            *self.child.lock().unwrap()
        }
    }

    const REFUSE: crate::committed_head::Verdict =
        crate::committed_head::Verdict::Refuse(crate::committed_head::Refuse::ConflictsWithHead);
    const WAIT: crate::committed_head::Verdict =
        crate::committed_head::Verdict::Wait(crate::committed_head::Wait::MissingLink);
    const ALLOW: crate::committed_head::Verdict = crate::committed_head::Verdict::Allow;

    fn votes_out(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<(u64, B256)> {
        let mut out = Vec::new();
        while let Ok(output) = rx.try_recv() {
            if let EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v)) = output {
                out.push((v.view, v.block_hash));
            }
        }
        out
    }

    /// The R2 shape at Round 1: a refused block gets no vote, now or later.
    #[test]
    fn test_committed_head_refuse_withholds_the_round1_vote_for_good() {
        let (mut engine, _sks, _vs, mut rx) = make_engine(4, 3);
        let resolver = Scripted::new(REFUSE);
        engine.set_committed_head_resolver(resolver.clone());
        let block = B256::repeat_byte(0x51);
        engine.send_vote(1, block).unwrap();
        assert!(votes_out(&mut rx).is_empty());
        assert!(
            engine.committed_head_held.is_none(),
            "a refusal is not held"
        );
        resolver.set(ALLOW);
        engine.recheck_committed_head().unwrap();
        assert!(votes_out(&mut rx).is_empty(), "nothing to re-check");
        assert_eq!(
            engine.round_state.last_voted_view(),
            0,
            "no watermark either"
        );
    }

    /// A wait holds the vote; only the verdict releases it, through the
    /// vote path again; a view change drops it.
    #[test]
    fn test_committed_head_wait_holds_the_round1_vote_until_the_verdict_allows() {
        let (mut engine, _sks, _vs, mut rx) = make_engine(4, 3);
        let resolver = Scripted::new(WAIT);
        engine.set_committed_head_resolver(resolver.clone());
        let block = B256::repeat_byte(0x52);
        engine.pending_proposal = Some(PendingProposal {
            view: 1,
            block_hash: block,
            justify_block: B256::ZERO,
            justify_view: 0,
            alt_justifies: Vec::new(),
        });
        engine.send_vote(1, block).unwrap();
        assert!(votes_out(&mut rx).is_empty());
        engine.recheck_committed_head().unwrap();
        assert!(votes_out(&mut rx).is_empty(), "still waiting: still held");
        assert!(engine.committed_head_held.is_some());
        resolver.set(ALLOW);
        engine.recheck_committed_head().unwrap();
        assert_eq!(votes_out(&mut rx), vec![(1, block)]);
        assert!(engine.committed_head_held.is_none());

        // A wait in view 2 is dropped by the move to view 3.
        resolver.set(WAIT);
        engine.advance_to_view(2).unwrap();
        let block2 = B256::repeat_byte(0x53);
        engine.send_vote(2, block2).unwrap();
        assert!(engine.committed_head_held.is_some());
        engine.advance_to_view(3).unwrap();
        assert!(engine.committed_head_held.is_none());
        resolver.set(ALLOW);
        engine.recheck_committed_head().unwrap();
        assert!(votes_out(&mut rx).is_empty());
    }

    /// Round 2: a follower's CommitVote on a refused block is not sent; a
    /// wait holds the PrepareQC and the re-check sends it.
    #[test]
    fn test_committed_head_gates_the_commit_vote() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 3);
        let resolver = Scripted::new(REFUSE);
        engine.set_committed_head_resolver(resolver.clone());
        let block = B256::repeat_byte(0x54);
        let pqc = PrepareQC {
            view: 1,
            block_hash: block,
            qc: build_test_prepare_qc(1, block, &sks, &vs, &[0, 1, 2]),
        };
        let commit_votes = |rx: &mut mpsc::Receiver<EngineOutput>| {
            let mut n = 0;
            while let Ok(output) = rx.try_recv() {
                if matches!(
                    output,
                    EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(_))
                ) {
                    n += 1;
                }
            }
            n
        };
        engine.process_prepare_qc(pqc.clone()).unwrap();
        assert_eq!(commit_votes(&mut rx), 0);
        assert!(engine.committed_head_held.is_none());
        resolver.set(WAIT);
        engine.process_prepare_qc(pqc).unwrap();
        assert_eq!(commit_votes(&mut rx), 0);
        resolver.set(ALLOW);
        engine.recheck_committed_head().unwrap();
        assert_eq!(commit_votes(&mut rx), 1);
    }

    /// Profile 1 (execution-gated Round 1): a vote held by the rule at the
    /// import-gated release, or again at the rejoin's standing-proposal
    /// revisit, is released by the re-check through
    /// `release_import_gated_vote` (second review, finding 5).
    #[test]
    fn test_committed_head_held_profile1_vote_is_released_by_the_recheck() {
        let (mut engine, _sks, _vs, mut rx) = make_engine(4, 3);
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
        let resolver = Scripted::new(WAIT);
        engine.set_committed_head_resolver(resolver.clone());
        let parent = B256::repeat_byte(0x60);
        let block = B256::repeat_byte(0x61);
        engine.pending_proposal = Some(PendingProposal {
            view: 1,
            block_hash: block,
            justify_block: parent,
            justify_view: 0,
            alt_justifies: Vec::new(),
        });
        engine.on_block_imported(block, Some(parent)).unwrap();
        engine.on_block_checked(block, parent).unwrap();
        assert!(votes_out(&mut rx).is_empty());
        assert!(
            matches!(
                engine.committed_head_held,
                Some(HeadHeld::Round1 { view: 1, block: b }) if b == block
            ),
            "the import-gated vote is held"
        );
        // The rejoin's revisit reaches the gate again and holds it again.
        engine.revisit_standing_proposal().unwrap();
        assert!(votes_out(&mut rx).is_empty());
        assert!(engine.committed_head_held.is_some());
        resolver.set(ALLOW);
        engine.recheck_committed_head().unwrap();
        assert_eq!(votes_out(&mut rx), vec![(1, block)]);
        assert!(engine.committed_head_held.is_none());
    }

    /// The leader's own CommitVote: refused is not held and leaves no R2
    /// watermark; a wait is held and the re-check passes the gate.
    #[test]
    fn test_committed_head_gates_the_leader_commit_vote() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 0);
        let view = (1..20).find(|v| engine.is_leader_for_view(*v)).unwrap();
        if view > 1 {
            engine.advance_to_view(view).unwrap();
        }
        let block = B256::repeat_byte(0x62);
        engine.prepare_qc = Some(build_test_prepare_qc(view, block, &sks, &vs, &[0, 1, 2]));
        let resolver = Scripted::new(REFUSE);
        engine.set_committed_head_resolver(resolver.clone());
        engine.cast_leader_commit_self_vote(view, block).unwrap();
        assert!(
            engine.committed_head_held.is_none(),
            "a refusal is not held"
        );
        assert_eq!(engine.round_state.last_commit_voted_view(), 0);
        assert!(engine.held_self_commit_vote.is_none());

        resolver.set(WAIT);
        engine.cast_leader_commit_self_vote(view, block).unwrap();
        assert!(matches!(
            engine.committed_head_held,
            Some(HeadHeld::LeaderCommit { view: v, block: b }) if v == view && b == block
        ));
        assert_eq!(engine.round_state.last_commit_voted_view(), 0);

        resolver.set(ALLOW);
        engine.recheck_committed_head().unwrap();
        assert!(engine.committed_head_held.is_none());
        assert!(
            engine.round_state.last_commit_voted_view() == view
                || engine.held_self_commit_vote == Some((view, block)),
            "past the gate: commit-voted, or held for the block data (AM35)"
        );
    }

    /// A leader proposes no block that would not extend C (refuse or wait).
    #[test]
    fn test_committed_head_gates_the_proposal() {
        let (mut engine, _sks, _vs, _rx) = make_engine(4, 0);
        let view = (1..20).find(|v| engine.is_leader_for_view(*v)).unwrap();
        if view > 1 {
            engine.advance_to_view(view).unwrap();
        }
        assert_eq!(engine.may_propose(view), Ok(()));
        let resolver = Scripted::new(REFUSE);
        engine.set_committed_head_resolver(resolver.clone());
        assert_eq!(
            engine.may_propose(view),
            Err(crate::protocol::propose_gate::ProposeRefusal::CommittedHead(REFUSE))
        );
        resolver.set(WAIT);
        assert_eq!(
            engine.may_propose(view).map_err(|r| r.kind()),
            Err("committed_head_wait_dl283")
        );
        resolver.set(ALLOW);
        assert_eq!(engine.may_propose(view), Ok(()));
    }

    #[test]
    fn test_recovered_r2_vote_guard_suppresses_same_view_commit_vote() {
        let (_fresh_engine, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, mut output_rx) = mpsc::channel(32);
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            0,
            sks[0].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            1,
            Arc::new(NoopVoteLog),
        );
        let block_hash = B256::repeat_byte(0xC7);
        let prepare_qc = n42_primitives::consensus::PrepareQC {
            view: 1,
            block_hash,
            qc: build_test_prepare_qc(1, block_hash, &sks, &vs, &[0, 1, 2]),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                prepare_qc,
            )))
            .expect("valid PrepareQC should still update the recovered lock");

        assert_eq!(engine.last_commit_voted_view(), 1);
        assert!(
            output_rx.try_recv().is_err(),
            "restart must not emit a second CommitVote for the recovered view"
        );
    }

    #[test]
    fn test_prepare_qc_rejects_block_hash_mismatch_between_wrapper_and_qc() {
        use crate::protocol::quorum::{VoteCollector, signing_message};

        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xF2);
        let wrong_hash = B256::repeat_byte(0xF3);
        let view = 1u64;

        let prop_msg = crate::protocol::quorum::proposal_signing_message(view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 1,
            signature: sks[1].sign(&prop_msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("proposal should succeed");
        while rx.try_recv().is_ok() {}

        let mut collector = VoteCollector::new(view, block_hash, vs.len());
        for i in 0..3u32 {
            let msg = signing_message(view, &block_hash);
            collector.add_vote(i, sks[i as usize].sign(&msg)).unwrap();
        }
        let qc = collector.build_qc(&vs).unwrap();

        let prepare_qc = n42_primitives::consensus::PrepareQC {
            view,
            block_hash: wrong_hash,
            qc,
        };
        let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
            prepare_qc,
        )));

        assert!(matches!(
            result,
            Err(crate::error::ConsensusError::BlockHashMismatch {
                expected,
                got,
            }) if expected == wrong_hash && got == block_hash
        ));
        assert_eq!(engine.current_phase(), Phase::Voting);
        assert!(
            !matches!(
                rx.try_recv(),
                Ok(EngineOutput::SendToValidator(
                    _,
                    ConsensusMessage::CommitVote(_)
                ))
            ),
            "invalid PrepareQC must not trigger a CommitVote"
        );
    }

    #[test]
    fn test_prepare_qc_rejects_view_mismatch_between_wrapper_and_qc() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xF4);
        let view = 1u64;

        let prop_msg = crate::protocol::quorum::proposal_signing_message(view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 1,
            signature: sks[1].sign(&prop_msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("proposal should succeed");
        while rx.try_recv().is_ok() {}

        let qc = build_test_prepare_qc(2, block_hash, &sks, &vs, &[0, 1, 2]);
        let prepare_qc = n42_primitives::consensus::PrepareQC {
            view,
            block_hash,
            qc,
        };
        let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
            prepare_qc,
        )));

        assert!(matches!(
            result,
            Err(crate::error::ConsensusError::ViewMismatch {
                current,
                received,
            }) if current == view && received == 2
        ));
        assert_eq!(engine.current_phase(), Phase::Voting);
    }

    #[test]
    fn test_process_vote_rejects_invalid_signature() {
        use crate::protocol::quorum::signing_message;

        let (mut engine, sks, _, mut rx) = make_engine(4, 1);
        let block_hash = B256::repeat_byte(0xA1);
        let view = 1u64;

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("block ready should succeed");
        while rx.try_recv().is_ok() {}

        let wrong_msg = signing_message(99, &block_hash);
        let vote = Vote {
            view,
            block_hash,
            voter: 0,
            signature: sks[0].sign(&wrong_msg),
        };

        let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)));
        assert!(result.is_err());
        match result.unwrap_err() {
            crate::error::ConsensusError::InvalidSignature {
                view: v,
                validator_index,
            } => {
                assert_eq!(v, view);
                assert_eq!(validator_index, 0);
            }
            other => panic!("expected InvalidSignature, got: {:?}", other),
        }
    }

    #[test]
    fn test_authenticated_signer_accepts_valid_vote_signature() {
        use crate::protocol::quorum::signing_message;

        let (engine, sks, _, _) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xC1);
        let vote = Vote {
            view: 7,
            block_hash,
            voter: 2,
            signature: sks[2].sign(&signing_message(7, &block_hash)),
        };

        assert_eq!(
            engine.authenticated_signer(&ConsensusMessage::Vote(vote)),
            Some(2)
        );
    }

    #[test]
    fn test_authenticated_signer_rejects_invalid_vote_signature() {
        use crate::protocol::quorum::signing_message;

        let (engine, sks, _, _) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xC2);
        let vote = Vote {
            view: 7,
            block_hash,
            voter: 2,
            signature: sks[1].sign(&signing_message(7, &block_hash)),
        };

        assert_eq!(
            engine.authenticated_signer(&ConsensusMessage::Vote(vote)),
            None
        );
    }

    #[test]
    fn test_vote_batch_authentication_locates_invalid_signature() {
        let (engine, sks, _, _) = make_engine(4, 0);
        let view = 1;
        let block_hash = B256::repeat_byte(0xC3);
        let signing_message = signing_message(view, &block_hash);
        let messages = vec![
            ConsensusMessage::Vote(Vote {
                view,
                block_hash,
                voter: 0,
                signature: sks[0].sign(&signing_message),
            }),
            ConsensusMessage::Vote(Vote {
                view,
                block_hash,
                voter: 1,
                signature: sks[2].sign(&signing_message),
            }),
            ConsensusMessage::Vote(Vote {
                view,
                block_hash,
                voter: 2,
                signature: sks[2].sign(&signing_message),
            }),
        ];

        let authenticated = engine.authenticate_vote_batch(messages);
        assert_eq!(
            authenticated[0].as_ref().map(|message| message.signer()),
            Some(0)
        );
        assert!(
            authenticated[1].is_none(),
            "wrong-key signature must be isolated"
        );
        assert_eq!(
            authenticated[2].as_ref().map(|message| message.signer()),
            Some(2)
        );
    }

    #[test]
    fn test_authenticated_vote_batch_forms_qc_without_second_verification() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 1);
        let view = 1;
        let block_hash = B256::repeat_byte(0xC4);
        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("leader should initialize its vote collector");
        while rx.try_recv().is_ok() {}

        let signing_message = signing_message(view, &block_hash);
        let messages = [0u32, 2]
            .into_iter()
            .map(|voter| {
                ConsensusMessage::Vote(Vote {
                    view,
                    block_hash,
                    voter,
                    signature: sks[voter as usize].sign(&signing_message),
                })
            })
            .collect();
        let authenticated = engine.authenticate_vote_batch(messages);
        for message in authenticated.into_iter().flatten() {
            engine
                .process_authenticated_message(message)
                .expect("batch-authenticated vote should process");
        }

        assert!(
            std::iter::from_fn(|| rx.try_recv().ok()).any(|output| matches!(
                output,
                EngineOutput::BroadcastMessage(ConsensusMessage::PrepareQC(_))
            ))
        );
    }

    #[test]
    fn test_authenticated_commit_vote_rechecks_changed_signature_domain() {
        let (mut engine, sks, _, _) = make_engine(4, 1);
        let view = 1;
        let block_hash = B256::repeat_byte(0xC5);

        // Batch authentication runs before the orchestrator processes earlier
        // messages in the same drain. Without a cached proposal this token is
        // authenticated in the canonical no-validator-changes domain.
        let stale_message = commit_signing_message(view, &block_hash, &B256::ZERO);
        let mut authenticated =
            engine.authenticate_vote_batch(vec![ConsensusMessage::CommitVote(CommitVote {
                view,
                block_hash,
                voter: 0,
                signature: sks[0].sign(&stale_message),
            })]);
        let authenticated = authenticated
            .pop()
            .flatten()
            .expect("the stale-domain signature is valid at batch time");

        // Simulate an earlier Proposal in the same drain establishing the
        // actual validator-changes hash before this CommitVote is dispatched.
        engine
            .pending_changes_hashes
            .insert(block_hash, B256::repeat_byte(0x5A));

        assert!(matches!(
            engine.process_authenticated_message(authenticated),
            Err(crate::error::ConsensusError::InvalidSignature {
                view: 1,
                validator_index: 0,
            })
        ));
    }

    #[test]
    fn test_batch_rejected_commit_vote_can_pass_after_domain_is_established() {
        let (mut engine, sks, _, _) = make_engine(4, 1);
        let view = 1;
        let block_hash = B256::repeat_byte(0xC6);
        let changes_hash = B256::repeat_byte(0x6A);
        let message = ConsensusMessage::CommitVote(CommitVote {
            view,
            block_hash,
            voter: 0,
            signature: sks[0].sign(&commit_signing_message(view, &block_hash, &changes_hash)),
        });

        let mut authenticated = engine.authenticate_vote_batch(vec![message.clone()]);
        assert!(
            authenticated.pop().flatten().is_none(),
            "the non-zero-domain vote cannot authenticate before its Proposal"
        );

        engine
            .pending_changes_hashes
            .insert(block_hash, changes_hash);
        engine
            .process_event(ConsensusEvent::Message(message))
            .expect("canonical fallback should accept the now-established signature domain");
    }

    #[test]
    fn test_process_vote_ignores_wrong_block() {
        use crate::protocol::quorum::signing_message;

        let (mut engine, sks, _, mut rx) = make_engine(4, 1);
        let block_hash = B256::repeat_byte(0xA2);
        let wrong_block = B256::repeat_byte(0xFF);
        let view = 1u64;

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("block ready should succeed");
        while rx.try_recv().is_ok() {}

        let msg = signing_message(view, &wrong_block);
        let vote = Vote {
            view,
            block_hash: wrong_block,
            voter: 0,
            signature: sks[0].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
            .expect("vote for wrong block should be silently ignored");

        assert_eq!(engine.current_phase(), Phase::Voting);
    }

    /// Both rounds: a certificate counts only votes for one and the same block.
    #[test]
    fn a_vote_for_another_block_does_not_complete_a_certificate() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        // Quorum 3 of 4; the leader, member 1, votes for `block` itself.
        let (mut engine, sks, _, mut rx) = make_engine(4, 1);
        let (block, other) = (B256::repeat_byte(0xA2), B256::repeat_byte(0xFF));
        engine
            .process_event(ConsensusEvent::BlockReady(block, None))
            .expect("block ready");

        for (voter, block_hash, complete) in
            [(0u32, block, false), (3, other, false), (2, block, true)]
        {
            let signature = sks[voter as usize].sign(&signing_message(1, &block_hash));
            let vote = Vote {
                view: 1,
                block_hash,
                voter,
                signature,
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                .expect("a validly signed vote");
            assert_eq!(
                engine.prepare_qc.is_some(),
                complete,
                "round 1, voter {voter}"
            );
        }
        assert_eq!(
            engine.prepare_qc.as_ref().map(|qc| qc.block_hash),
            Some(block)
        );
        while rx.try_recv().is_ok() {}

        for (voter, block_hash, complete) in
            [(0u32, block, false), (3, other, false), (2, block, true)]
        {
            let message = commit_signing_message(1, &block_hash, &B256::ZERO);
            let signature = sks[voter as usize].sign(&message);
            let vote = CommitVote {
                view: 1,
                block_hash,
                voter,
                signature,
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(vote)))
                .expect("a validly signed commit vote");
            let committed = std::iter::from_fn(|| rx.try_recv().ok()).any(
                |output| matches!(output, EngineOutput::BlockCommitted { block_hash, .. } if block_hash == block),
            );
            assert_eq!(committed, complete, "round 2, voter {voter}");
        }
    }

    /// The emitted pair verifies on its own against the carried key (E15).
    fn assert_equivocation_proof_verifies(outputs: &[EngineOutput], kind: EquivocationKind) {
        let proof = outputs
            .iter()
            .find_map(|output| match output {
                EngineOutput::EquivocationDetected { proof, .. } => Some(proof),
                _ => None,
            })
            .expect("an equivocation output");
        assert_eq!(proof.kind, kind);
        assert_ne!(proof.first.signed, proof.second.signed);
        let key = n42_primitives::BlsPublicKey::from_bytes(&proof.public_key).expect("key");
        for side in [&proof.first, &proof.second] {
            let signature =
                n42_primitives::BlsSignature::from_bytes(&side.signature).expect("signature");
            key.verify(&side.signed, &signature)
                .expect("each side verifies against the validator key");
        }
    }

    #[test]
    fn test_r1_equivocation_evidence_is_arrival_order_independent() {
        use crate::protocol::quorum::signing_message;

        let expected_hash = B256::repeat_byte(0xA1);
        let sibling_hash = B256::repeat_byte(0xB2);
        let view = 1u64;

        for (first_hash, second_hash) in
            [(expected_hash, sibling_hash), (sibling_hash, expected_hash)]
        {
            let (mut engine, sks, _, mut rx) = make_engine(4, 1);
            engine
                .process_event(ConsensusEvent::BlockReady(expected_hash, None))
                .expect("leader should initialize the vote collector");
            while rx.try_recv().is_ok() {}

            for hash in [first_hash, second_hash] {
                let vote = Vote {
                    view,
                    block_hash: hash,
                    voter: 0,
                    signature: sks[0].sign(&signing_message(view, &hash)),
                };
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                    .expect("both authenticated votes should be processed");
            }

            let mut outputs = Vec::new();
            while let Ok(output) = rx.try_recv() {
                outputs.push(output);
            }
            assert!(outputs.iter().any(|output| matches!(
                output,
                EngineOutput::EquivocationDetected {
                    view: 1,
                    validator: 0,
                    hash1,
                    hash2,
                    ..
                } if *hash1 == first_hash && *hash2 == second_hash
            )));
            assert_equivocation_proof_verifies(&outputs, EquivocationKind::Vote);
        }
    }

    fn drain_outputs(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<EngineOutput> {
        let mut outputs = Vec::new();
        while let Ok(output) = rx.try_recv() {
            outputs.push(output);
        }
        outputs
    }

    fn equivocations(outputs: &[EngineOutput]) -> Vec<(u64, u32, B256, B256, EquivocationKind)> {
        outputs
            .iter()
            .filter_map(|output| match output {
                EngineOutput::EquivocationDetected {
                    view,
                    validator,
                    hash1,
                    hash2,
                    proof,
                } => Some((*view, *validator, *hash1, *hash2, proof.kind)),
                _ => None,
            })
            .collect()
    }

    /// Leader 1 of a four-validator set commits view 1 with votes of 0 and 2
    /// and moves to view 2; returns the engine past its CommitQC.
    fn leader_past_commit_qc(
        block_hash: B256,
    ) -> (
        ConsensusEngine,
        Vec<BlsSecretKey>,
        mpsc::Receiver<EngineOutput>,
    ) {
        use crate::protocol::quorum::{commit_signing_message, signing_message};
        let (mut engine, sks, _, mut rx) = make_engine(4, 1);
        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("leader initializes its collectors");
        for voter in [0u32, 2] {
            let vote = Vote {
                view: 1,
                block_hash,
                voter,
                signature: sks[voter as usize].sign(&signing_message(1, &block_hash)),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                .expect("R1 vote");
        }
        for voter in [0u32, 2] {
            let commit_vote = CommitVote {
                view: 1,
                block_hash,
                voter,
                signature: sks[voter as usize].sign(&commit_signing_message(
                    1,
                    &block_hash,
                    &B256::ZERO,
                )),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(
                    commit_vote,
                )))
                .expect("commit vote");
        }
        assert_eq!(engine.current_view(), 2, "the CommitQC moved the leader on");
        assert!(engine.commit_equivocation_tracker.is_empty());
        drain_outputs(&mut rx);
        (engine, sks, rx)
    }

    fn late_commit_vote(sk: &BlsSecretKey, voter: u32, block_hash: B256) -> ConsensusEvent {
        use crate::protocol::quorum::commit_signing_message;
        ConsensusEvent::Message(ConsensusMessage::CommitVote(CommitVote {
            view: 1,
            block_hash,
            voter,
            signature: sk.sign(&commit_signing_message(1, &block_hash, &B256::ZERO)),
        }))
    }

    fn late_vote(sk: &BlsSecretKey, voter: u32, block_hash: B256) -> ConsensusEvent {
        use crate::protocol::quorum::signing_message;
        ConsensusEvent::Message(ConsensusMessage::Vote(Vote {
            view: 1,
            block_hash,
            voter,
            signature: sk.sign(&signing_message(1, &block_hash)),
        }))
    }

    #[test]
    fn a_conflicting_commit_vote_after_the_commit_qc_is_evidence() {
        let block = B256::repeat_byte(0xC1);
        let twin = B256::repeat_byte(0xD2);
        let (mut engine, sks, mut rx) = leader_past_commit_qc(block);

        // Voter 0's counted commit vote is the first of the pair.
        engine
            .process_event(late_commit_vote(&sks[0], 0, twin))
            .unwrap();
        let outputs = drain_outputs(&mut rx);
        assert_eq!(
            equivocations(&outputs),
            vec![(1, 0, block, twin, EquivocationKind::CommitVote)]
        );
        assert_equivocation_proof_verifies(&outputs, EquivocationKind::CommitVote);

        // Voter 3 was outside the quorum: both of its commit votes are late,
        // in either order.
        engine
            .process_event(late_commit_vote(&sks[3], 3, twin))
            .unwrap();
        assert!(
            drain_outputs(&mut rx).is_empty(),
            "one late vote is no evidence"
        );
        engine
            .process_event(late_commit_vote(&sks[3], 3, block))
            .unwrap();
        let outputs = drain_outputs(&mut rx);
        assert_eq!(
            equivocations(&outputs),
            vec![(1, 3, twin, block, EquivocationKind::CommitVote)]
        );
        assert_equivocation_proof_verifies(&outputs, EquivocationKind::CommitVote);
        assert_eq!(
            engine.current_view(),
            2,
            "late messages never move the view"
        );
    }

    #[test]
    fn a_conflicting_r1_vote_after_the_view_closed_is_evidence() {
        let block = B256::repeat_byte(0xA1);
        let twin = B256::repeat_byte(0xB2);
        let (mut engine, sks, mut rx) = leader_past_commit_qc(block);

        engine.process_event(late_vote(&sks[2], 2, twin)).unwrap();
        let outputs = drain_outputs(&mut rx);
        assert_eq!(
            equivocations(&outputs),
            vec![(1, 2, block, twin, EquivocationKind::Vote)]
        );
        assert_equivocation_proof_verifies(&outputs, EquivocationKind::Vote);
    }

    #[test]
    fn honest_late_messages_produce_nothing() {
        let block = B256::repeat_byte(0xE1);
        let (mut engine, sks, mut rx) = leader_past_commit_qc(block);

        // Repeats of counted votes, and a late voter's matching pair.
        engine.process_event(late_vote(&sks[0], 0, block)).unwrap();
        engine
            .process_event(late_commit_vote(&sks[2], 2, block))
            .unwrap();
        engine.process_event(late_vote(&sks[3], 3, block)).unwrap();
        engine
            .process_event(late_commit_vote(&sks[3], 3, block))
            .unwrap();
        engine
            .process_event(late_commit_vote(&sks[3], 3, block))
            .unwrap();
        assert!(drain_outputs(&mut rx).is_empty());
    }

    #[test]
    fn a_forged_late_message_is_never_evidence() {
        let block = B256::repeat_byte(0xF1);
        let twin = B256::repeat_byte(0xF2);
        let (mut engine, sks, mut rx) = leader_past_commit_qc(block);

        // A commit vote for voter 3 signed by another key arrives first and is
        // kept unverified; voter 3's real vote does not convict it.
        engine
            .process_event(late_commit_vote(&sks[0], 3, twin))
            .unwrap();
        engine
            .process_event(late_commit_vote(&sks[3], 3, block))
            .unwrap();
        assert!(drain_outputs(&mut rx).is_empty());
        // A forged second against a verified first is not evidence either.
        engine
            .process_event(late_commit_vote(&sks[0], 2, twin))
            .unwrap();
        assert!(drain_outputs(&mut rx).is_empty());
        // The real one took the forged one's place: a real conflict still is.
        engine
            .process_event(late_commit_vote(&sks[3], 3, twin))
            .unwrap();
        assert_eq!(
            equivocations(&drain_outputs(&mut rx)),
            vec![(1, 3, block, twin, EquivocationKind::CommitVote)]
        );
    }

    /// A forged late message before, or between, two real conflicting ones
    /// does not hide them, whether it names another block or the block of the
    /// first real one.
    #[test]
    fn a_forged_late_message_does_not_hide_a_double_signature() {
        use crate::protocol::quorum::proposal_signing_message;
        let block = B256::repeat_byte(0xF3);
        let twin = B256::repeat_byte(0xF4);
        let other = B256::repeat_byte(0xF5);
        // The late signer: voter 3 for votes, leader 1's proposals below.
        type Make = fn(&BlsSecretKey, u32, B256) -> ConsensusEvent;
        let forged_blocks = [other, block, twin];
        for (kind, make) in [
            (EquivocationKind::Vote, late_vote as Make),
            (EquivocationKind::CommitVote, late_commit_vote as Make),
        ] {
            for forged in forged_blocks {
                for forged_first in [true, false] {
                    let (mut engine, sks, mut rx) = leader_past_commit_qc(B256::repeat_byte(0xF0));
                    let bad = make(&sks[0], 3, forged);
                    let mut events =
                        vec![make(&sks[3], 3, block), bad, make(&sks[3], 3, twin)];
                    if forged_first {
                        events.swap(0, 1);
                    }
                    for event in events {
                        engine.process_event(event).unwrap();
                    }
                    assert_eq!(
                        equivocations(&drain_outputs(&mut rx)),
                        vec![(1, 3, block, twin, kind)],
                        "{kind:?}, forged {forged}, first {forged_first}"
                    );
                }
            }
        }
        for forged in forged_blocks {
            for forged_first in [true, false] {
                let (mut engine, sks, _, mut rx) = make_engine(4, 0);
                engine.advance_to_view(2).unwrap();
                drain_outputs(&mut rx);
                let proposal = |key: usize, hash: B256| {
                    ConsensusEvent::Message(ConsensusMessage::Proposal(Proposal {
                        view: 1,
                        block_hash: hash,
                        justify_qc: QuorumCertificate::genesis(),
                        proposer: 1,
                        signature: sks[key].sign(&proposal_signing_message(1, &hash, &None)),
                        prepare_qc: None,
                        tx_root_hash: None,
                        validator_changes: None,
                    }))
                };
                let mut events = vec![proposal(1, block), proposal(0, forged), proposal(1, twin)];
                if forged_first {
                    events.swap(0, 1);
                }
                for event in events {
                    engine.process_event(event).unwrap();
                }
                assert_eq!(
                    equivocations(&drain_outputs(&mut rx)),
                    vec![(1, 1, block, twin, EquivocationKind::Proposal)],
                    "forged {forged}, first {forged_first}"
                );
            }
        }
    }

    #[test]
    fn late_messages_outside_the_window_are_ignored_and_dropped() {
        let block = B256::repeat_byte(0x71);
        let twin = B256::repeat_byte(0x72);
        let (mut engine, sks, mut rx) = leader_past_commit_qc(block);
        engine
            .process_event(late_commit_vote(&sks[3], 3, twin))
            .unwrap();
        assert_ne!(engine.late_evidence.retained(), (0, 0));

        engine
            .advance_to_view(1 + super::super::late_evidence::LATE_EVIDENCE_VIEWS + 1)
            .unwrap();
        assert_eq!(
            engine.late_evidence.retained(),
            (0, 0),
            "view 1 left the window"
        );
        drain_outputs(&mut rx);
        engine
            .process_event(late_commit_vote(&sks[0], 0, twin))
            .unwrap();
        engine
            .process_event(late_commit_vote(&sks[3], 3, block))
            .unwrap();
        engine.process_event(late_vote(&sks[2], 2, twin)).unwrap();
        assert!(equivocations(&drain_outputs(&mut rx)).is_empty());
        assert_eq!(engine.late_evidence.retained(), (0, 0));
    }

    #[test]
    fn a_conflicting_proposal_after_the_view_closed_is_evidence() {
        use crate::protocol::quorum::proposal_signing_message;
        let block = B256::repeat_byte(0x81);
        let twin = B256::repeat_byte(0x82);
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        let proposal = |hash: B256| n42_primitives::consensus::Proposal {
            view: 1,
            block_hash: hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 1,
            signature: sks[1].sign(&proposal_signing_message(1, &hash, &None)),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal(block),
            )))
            .expect("proposal");
        engine.advance_to_view(2).unwrap();
        drain_outputs(&mut rx);

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal(block),
            )))
            .unwrap();
        assert!(equivocations(&drain_outputs(&mut rx)).is_empty());
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal(twin),
            )))
            .unwrap();
        let outputs = drain_outputs(&mut rx);
        assert_eq!(
            equivocations(&outputs),
            vec![(1, 1, block, twin, EquivocationKind::Proposal)]
        );
        assert_equivocation_proof_verifies(&outputs, EquivocationKind::Proposal);
    }

    #[test]
    fn test_r2_equivocation_evidence_is_arrival_order_independent() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        let expected_hash = B256::repeat_byte(0xC1);
        let sibling_hash = B256::repeat_byte(0xD2);
        let view = 1u64;

        for (first_hash, second_hash) in
            [(expected_hash, sibling_hash), (sibling_hash, expected_hash)]
        {
            let (mut engine, sks, _, mut rx) = make_engine(4, 1);
            engine
                .process_event(ConsensusEvent::BlockReady(expected_hash, None))
                .expect("leader should initialize both collectors");
            while rx.try_recv().is_ok() {}

            for voter in [0u32, 2] {
                let vote = Vote {
                    view,
                    block_hash: expected_hash,
                    voter,
                    signature: sks[voter as usize].sign(&signing_message(view, &expected_hash)),
                };
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                    .expect("R1 vote should form PrepareQC");
            }
            while rx.try_recv().is_ok() {}

            for hash in [first_hash, second_hash] {
                let commit_vote = CommitVote {
                    view,
                    block_hash: hash,
                    voter: 0,
                    signature: sks[0].sign(&commit_signing_message(view, &hash, &B256::ZERO)),
                };
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(
                        commit_vote,
                    )))
                    .expect("both authenticated commit votes should be processed");
            }

            let mut outputs = Vec::new();
            while let Ok(output) = rx.try_recv() {
                outputs.push(output);
            }
            assert!(outputs.iter().any(|output| matches!(
                output,
                EngineOutput::EquivocationDetected {
                    view: 1,
                    validator: 0,
                    hash1,
                    hash2,
                    ..
                } if *hash1 == first_hash && *hash2 == second_hash
            )));
            assert_equivocation_proof_verifies(&outputs, EquivocationKind::CommitVote);
        }
    }

    #[test]
    fn test_process_commit_vote_rejects_invalid_signature() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        let (mut engine, sks, _vs, mut rx) = make_engine(4, 1);
        let block_hash = B256::repeat_byte(0xA3);
        let view = 1u64;

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("block ready");
        while rx.try_recv().is_ok() {}

        for i in [0u32, 2] {
            let msg = signing_message(view, &block_hash);
            let vote = Vote {
                view,
                block_hash,
                voter: i,
                signature: sks[i as usize].sign(&msg),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
                .expect("vote should succeed");
        }
        while rx.try_recv().is_ok() {}

        let wrong_msg = commit_signing_message(99, &block_hash, &alloy_primitives::B256::ZERO);
        let cv = CommitVote {
            view,
            block_hash,
            voter: 0,
            signature: sks[0].sign(&wrong_msg),
        };

        let result =
            engine.process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(cv)));
        assert!(result.is_err());
        match result.unwrap_err() {
            crate::error::ConsensusError::InvalidSignature {
                view: v,
                validator_index,
            } => {
                assert_eq!(v, view);
                assert_eq!(validator_index, 0);
            }
            other => panic!("expected InvalidSignature, got: {:?}", other),
        }
    }

    #[test]
    fn test_process_timeout_rejects_invalid_signature() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        let view = 1u64;

        engine.on_timeout().expect("timeout should succeed");
        while rx.try_recv().is_ok() {}

        let wrong_msg = timeout_signing_message(999);
        let timeout = TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: 2,
            signature: sks[2].sign(&wrong_msg),
        };

        let result =
            engine.process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)));
        assert!(result.is_err());
        match result.unwrap_err() {
            crate::error::ConsensusError::InvalidSignature {
                view: v,
                validator_index,
            } => {
                assert_eq!(v, view);
                assert_eq!(validator_index, 2);
            }
            other => panic!("expected InvalidSignature, got: {:?}", other),
        }
    }

    /// AM42 transport: a Timeout checked off the consensus loop skips the
    /// engine's own check of the sender signature only while the key that
    /// verified it is the sender's key in the view; any other key falls back
    /// to the engine's check.
    #[test]
    fn timeout_checked_off_loop_is_trusted_only_for_the_senders_key() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        let view = 1u64;
        engine.on_timeout().expect("timeout should succeed");
        while rx.try_recv().is_ok() {}

        // A signature over the wrong view, claimed checked against another
        // member's key: the engine checks it and refuses it.
        let bad = TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: 2,
            signature: sks[2].sign(&timeout_signing_message(999)),
        };
        let wrong_key = sks[3].public_key().to_bytes();
        let result =
            engine.process_authenticated_message(engine.timeout_checked_off_loop(bad, wrong_key));
        assert!(
            matches!(
                result,
                Err(crate::error::ConsensusError::InvalidSignature {
                    validator_index: 2,
                    ..
                })
            ),
            "{result:?}"
        );

        // A valid Timeout checked against the sender's own key is collected.
        let good = TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: 2,
            signature: sks[2].sign(&timeout_signing_message(view)),
        };
        let own_key = sks[2].public_key().to_bytes();
        let before = engine
            .timeout_collector
            .as_ref()
            .map_or(0, |collector| collector.timeout_count());
        engine
            .process_authenticated_message(engine.timeout_checked_off_loop(good, own_key))
            .expect("collected");
        let after = engine
            .timeout_collector
            .as_ref()
            .map_or(0, |collector| collector.timeout_count());
        assert_eq!(after, before + 1);
    }

    /// The off-loop proof names exactly the Timeout that was verified: the
    /// same proof on a Timeout with another signature or view is not
    /// trusted, and the engine's own check refuses it.
    #[test]
    fn timeout_checked_off_loop_is_bound_to_the_verified_message() {
        use n42_primitives::consensus::TimeoutMessage;

        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        engine.enable_h2_v4_signing(n42_primitives::consensus::H2V4ChainIdentity {
            chain_id: 94,
            genesis_hash: B256::repeat_byte(0x94),
        });
        let view = engine.current_view();
        while rx.try_recv().is_ok() {}
        let identity = n42_primitives::consensus::H2V4ChainIdentity {
            chain_id: 94,
            genesis_hash: B256::repeat_byte(0x94),
        };
        let signed = |signed_view: u64| {
            sks[2].sign_h2_v4(&n42_primitives::consensus::h2_v4_timeout_signing_message(
                identity,
                signed_view,
            ))
        };
        let verified = TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: 2,
            signature: signed(view),
        };
        let own_key = sks[2].public_key().to_bytes();

        // The proof of the verified Timeout, on a Timeout whose signature was
        // swapped for a bad one: checked here and refused.
        let mut swapped = engine.timeout_checked_off_loop(verified.clone(), own_key);
        if let ConsensusMessage::Timeout(t) = &mut swapped.message {
            t.signature = signed(view + 7);
        }
        let result = engine.process_authenticated_message(swapped);
        assert!(
            matches!(
                result,
                Err(crate::error::ConsensusError::InvalidSignature {
                    validator_index: 2,
                    ..
                })
            ),
            "{result:?}"
        );
        assert_eq!(engine.timeouts_held(view), 0);

        // The exact Timeout it was made for is collected.
        engine
            .process_authenticated_message(engine.timeout_checked_off_loop(verified, own_key))
            .expect("collected");
        assert_eq!(engine.timeouts_held(view), 1);
        assert!(engine.keeps_timeout(view, 2));
        assert!(!engine.keeps_timeout(view, 3));
    }

    #[test]
    fn test_consensus_succeeds_despite_invalid_votes() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        let (mut engine, sks, _vs, mut rx) = make_engine(4, 1);
        let block_hash = B256::repeat_byte(0xA5);
        let view = 1u64;

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("block ready");
        while rx.try_recv().is_ok() {}

        let msg = signing_message(view, &block_hash);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(Vote {
                view,
                block_hash,
                voter: 0,
                signature: sks[0].sign(&msg),
            })))
            .expect("valid vote from 0");

        // Invalid vote from validator 3
        let bad_msg = signing_message(99, &block_hash);
        let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Vote(Vote {
            view,
            block_hash,
            voter: 3,
            signature: sks[3].sign(&bad_msg),
        })));
        assert!(result.is_err());

        // Valid vote from validator 2 → quorum (leader + 0 + 2 = 3)
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(Vote {
                view,
                block_hash,
                voter: 2,
                signature: sks[2].sign(&msg),
            })))
            .expect("valid vote from 2");

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::PrepareQC(_))
        )));

        for i in [0u32, 2] {
            let msg = commit_signing_message(view, &block_hash, &alloy_primitives::B256::ZERO);
            let cv = CommitVote {
                view,
                block_hash,
                voter: i,
                signature: sks[i as usize].sign(&msg),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(cv)))
                .expect("commit vote should succeed");
        }

        assert_eq!(engine.current_view(), 2);
        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Decide(_))
        )));
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::BlockCommitted { .. }))
        );
    }

    #[test]
    fn test_decide_advances_follower() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xD1);
        let view = 1u64;

        let commit_qc = build_test_commit_qc(view, block_hash, &sks, &vs, &[0, 1, 2]);
        let decide = Decide {
            view,
            block_hash,
            commit_qc,
            validator_changes_hash: alloy_primitives::B256::ZERO,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(decide)))
            .expect("valid Decide should succeed");

        assert_eq!(engine.current_view(), 2);
        assert_eq!(engine.current_phase(), Phase::WaitingForProposal);

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        let has_committed = outputs.iter().any(|o| {
            matches!(
                o,
                EngineOutput::BlockCommitted { block_hash: h, view: v, .. }
                if *h == block_hash && *v == view
            )
        });
        assert!(has_committed);
    }

    #[test]
    fn test_decide_missing_validator_changes_requests_resync_for_committed_view() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xD9);
        let view = 2u64;

        // The commit_qc must be signed under the same changes_hash that the
        // Decide carries (Plan #2: R2 signing message binds to changes_hash).
        let changes_hash = B256::repeat_byte(0x42);
        let commit_qc = build_test_commit_qc_with_changes(
            view,
            block_hash,
            &sks,
            &vs,
            &[0, 1, 2],
            &changes_hash,
        );
        let decide = Decide {
            view,
            block_hash,
            commit_qc,
            validator_changes_hash: changes_hash,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(decide)))
            .expect("decide with missed validator changes should still commit");

        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SyncRequired {
                local_view: 1,
                target_view: 2,
            }
        )));
    }

    /// Changes left from a timed-out or equivocating proposal must not be staged
    /// by a Decide whose CommitQC signed a different changes hash.
    #[test]
    fn test_decide_never_stages_pending_changes_with_another_hash() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xDA);
        let view = 2u64;
        let stale = [n42_primitives::consensus::ValidatorChange::Remove {
            address: Address::repeat_byte(0x77),
        }];
        engine.epoch_manager.replace_pending_from_proposal(&stale);

        let changes_hash = B256::repeat_byte(0x42);
        let commit_qc = build_test_commit_qc_with_changes(
            view,
            block_hash,
            &sks,
            &vs,
            &[0, 1, 2],
            &changes_hash,
        );
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                view,
                block_hash,
                commit_qc,
                validator_changes_hash: changes_hash,
            })))
            .expect("decide with mismatching pending changes should still commit");

        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BlockCommitted {
                validator_changes: None,
                ..
            }
        )));
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SyncRequired {
                local_view: 1,
                target_view: 2,
            }
        )));
        assert!(engine.epoch_manager.has_pending_changes());
    }

    /// A Decide whose validator changes cannot be staged (here: they would
    /// leave no quorum overlap) is refused as a whole: the lock, the commit,
    /// the view and the outputs stay as they were, so the block is never
    /// committed in memory without its BlockCommitted.
    #[test]
    fn test_decide_with_unstageable_changes_commits_nothing() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xDB);
        let view = 1u64;
        let changes: Vec<_> = (0..2)
            .map(|i| n42_primitives::consensus::ValidatorChange::Remove {
                address: *vs.get_address(i).unwrap(),
            })
            .collect();
        engine.epoch_manager.replace_pending_from_proposal(&changes);
        let changes_hash = engine.epoch_manager.pending_changes_hash();
        assert_ne!(changes_hash, B256::ZERO);
        let commit_qc = build_test_commit_qc_with_changes(
            view,
            block_hash,
            &sks,
            &vs,
            &[0, 1, 2],
            &changes_hash,
        );
        let locked_before = engine.locked_qc().view;
        let result =
            engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                view,
                block_hash,
                commit_qc,
                validator_changes_hash: changes_hash,
            })));
        assert!(result.is_err(), "the transition is refused");
        assert_eq!(engine.current_view(), 1);
        assert_eq!(engine.last_committed_qc().view, 0, "nothing committed");
        assert_eq!(engine.locked_qc().view, locked_before, "lock unchanged");
        assert!(engine.epoch_manager.has_pending_changes());
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            !outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::BlockCommitted { .. }))
        );
    }

    /// The leader's side of [`test_decide_with_unstageable_changes_commits_nothing`]:
    /// a CommitQC whose changes cannot be staged commits nothing, sends no
    /// Decide and no BlockCommitted.
    #[test]
    fn test_commit_qc_with_unstageable_changes_commits_nothing() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        let (mut engine, sks, vs, mut rx) = make_engine(4, 1);
        let block_hash = B256::repeat_byte(0xDC);
        let view = 1u64;
        let changes: Vec<_> = (0..2)
            .map(|i| n42_primitives::consensus::ValidatorChange::Remove {
                address: *vs.get_address(i).unwrap(),
            })
            .collect();
        engine.epoch_manager.replace_pending_from_proposal(&changes);
        let changes_hash = engine.epoch_manager.pending_changes_hash();
        assert_ne!(changes_hash, B256::ZERO);

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("block ready");
        let msg = signing_message(view, &block_hash);
        for voter in [0u32, 2] {
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(Vote {
                    view,
                    block_hash,
                    voter,
                    signature: sks[voter as usize].sign(&msg),
                })))
                .expect("valid vote");
        }
        while rx.try_recv().is_ok() {}

        let msg = commit_signing_message(view, &block_hash, &changes_hash);
        let mut refused = false;
        for voter in [0u32, 2] {
            let cv = CommitVote {
                view,
                block_hash,
                voter,
                signature: sks[voter as usize].sign(&msg),
            };
            refused |= engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(cv)))
                .is_err();
        }
        assert!(refused, "the transition is refused at the CommitQC");
        assert_eq!(engine.current_view(), 1);
        assert_eq!(engine.last_committed_qc().view, 0, "nothing committed");
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(!outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BlockCommitted { .. }
                | EngineOutput::BroadcastMessage(ConsensusMessage::Decide(_))
        )));
    }

    /// #172 review LOW-1: a native leader that commits a block with
    /// validator changes persists exactly the changes hash its CommitQC
    /// signs; a decided entry the QC does not verify under is not persisted
    /// (a wrong same-record hash would FAIL an honest node at restart).
    #[test]
    fn test_leader_commit_with_changes_persists_the_signed_hash() {
        use crate::protocol::quorum::{commit_signing_message, signing_message};

        let (mut engine, sks, _vs, mut rx) = make_engine(4, 1);
        let block_hash = B256::repeat_byte(0xDE);
        let view = 1u64;
        let changes = vec![ValidatorChange::Add {
            address: Address::with_last_byte(0xA5),
            bls_public_key: test_key(0xA5).public_key(),
            p2p_peer_id: None,
        }];
        engine.epoch_manager.replace_pending_from_proposal(&changes);
        let changes_hash = engine.epoch_manager.pending_changes_hash();
        assert_ne!(changes_hash, B256::ZERO);

        engine
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .expect("block ready");
        let msg = signing_message(view, &block_hash);
        for voter in [0u32, 2] {
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(Vote {
                    view,
                    block_hash,
                    voter,
                    signature: sks[voter as usize].sign(&msg),
                })))
                .expect("valid vote");
        }
        let msg = commit_signing_message(view, &block_hash, &changes_hash);
        for voter in [0u32, 2] {
            let cv = CommitVote {
                view,
                block_hash,
                voter,
                signature: sks[voter as usize].sign(&msg),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::CommitVote(cv)))
                .expect("valid commit vote");
        }
        while rx.try_recv().is_ok() {}
        let commit_qc = engine.last_committed_qc().clone();
        assert_eq!(commit_qc.view, 1, "the leader committed");
        assert_eq!(
            engine
                .durable_lock_ext(&commit_qc)
                .and_then(|ext| ext.changes_hash),
            Some(changes_hash)
        );
        // A decided entry the QC does not verify under is never persisted.
        engine
            .decided_changes_hashes
            .insert(block_hash, B256::repeat_byte(0x77));
        assert_eq!(
            engine
                .durable_lock_ext(&commit_qc)
                .and_then(|ext| ext.changes_hash),
            None
        );
    }

    #[test]
    fn test_late_committed_proposal_recovers_validator_changes_before_boundary() {
        use crate::protocol::quorum::proposal_signing_message;
        use crate::validator::LeaderSelector;

        let sks: Vec<_> = (0..4).map(|i| test_key(0x30 + i as u8)).collect();
        let infos_epoch_0: Vec<_> = sks
            .iter()
            .take(3)
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let vs_epoch_0 = ValidatorSet::new(&infos_epoch_0, 0);
        let epoch_manager = EpochManager::with_epoch_length(vs_epoch_0.clone(), 2);
        let (output_tx, mut output_rx) = mpsc::channel(128);
        let mut engine = ConsensusEngine::with_epoch_manager(
            1,
            sks[1].clone(),
            epoch_manager,
            60000,
            120000,
            output_tx,
        );

        let add_change = ValidatorChange::Add {
            address: Address::with_last_byte(3),
            bls_public_key: sks[3].public_key(),
            p2p_peer_id: None,
        };
        let changes = vec![add_change];
        let changes_hash = EpochManager::hash_changes(&changes);

        let block_hash_1 = B256::repeat_byte(0xE1);
        let decide_1 = Decide {
            view: 1,
            block_hash: block_hash_1,
            commit_qc: build_test_commit_qc_with_changes(
                1,
                block_hash_1,
                &sks,
                &vs_epoch_0,
                &[0, 1, 2],
                &changes_hash,
            ),
            validator_changes_hash: changes_hash,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(decide_1)))
            .expect("decide should succeed even when proposal changes were missed");

        assert_eq!(engine.current_view(), 2);
        assert!(!engine.epoch_manager().has_staged_next());

        let proposer = LeaderSelector::leader_for_view(1, &vs_epoch_0);
        let proposal = Proposal {
            view: 1,
            block_hash: block_hash_1,
            justify_qc: QuorumCertificate::genesis(),
            proposer,
            signature: sks[proposer as usize].sign(&proposal_signing_message(
                1,
                &block_hash_1,
                &Some(changes.clone()),
            )),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: Some(changes),
        };
        // Not after a found fork.
        engine.set_committed_head_resolver(Arc::new(Halted));
        assert!(!engine.recover_late_committed_proposal(&proposal).unwrap());
        assert!(!engine.epoch_manager().has_staged_next());
        engine.set_committed_head_resolver(Arc::new(crate::committed_head::AllowAll));
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("late committed proposal should recover validator changes");

        assert!(engine.epoch_manager().has_staged_next());

        let block_hash_2 = B256::repeat_byte(0xE2);
        let decide_2 = Decide {
            view: 2,
            block_hash: block_hash_2,
            commit_qc: build_test_commit_qc(2, block_hash_2, &sks, &vs_epoch_0, &[0, 1, 2]),
            validator_changes_hash: B256::ZERO,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(decide_2)))
            .expect("next decide should cross the epoch boundary");

        assert_eq!(engine.epoch_manager().current_epoch(), 1);
        assert_eq!(engine.epoch_manager().current_validator_set().len(), 4);

        let outputs: Vec<_> = std::iter::from_fn(|| output_rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::CommittedBlockValidatorChangesRecovered {
                view: 1,
                block_hash,
                validator_changes,
            } if *block_hash == block_hash_1 && validator_changes.len() == 1
        )));
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::EpochTransition {
                new_epoch: 1,
                validator_count: 4,
            }
        )));
    }

    #[test]
    fn test_decide_stale_ignored() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xD2);

        for v in 1u64..=4 {
            let bh = B256::repeat_byte(v as u8);
            let cqc = build_test_commit_qc(v, bh, &sks, &vs, &[0, 1, 2]);
            let _ =
                engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                    view: v,
                    block_hash: bh,
                    commit_qc: cqc,
                    validator_changes_hash: alloy_primitives::B256::ZERO,
                })));
            while rx.try_recv().is_ok() {}
        }
        assert_eq!(engine.current_view(), 5);

        let commit_qc = build_test_commit_qc(3, block_hash, &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                view: 3,
                block_hash,
                commit_qc,
                validator_changes_hash: alloy_primitives::B256::ZERO,
            })))
            .expect("stale Decide should be ignored without error");

        assert_eq!(engine.current_view(), 5);
    }

    #[test]
    fn test_decide_invalid_qc_rejected() {
        use bitvec::prelude::*;

        let (mut engine, sks, _vs, _rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xD3);
        let view = 1u64;

        let mut signers = bitvec![u8, Msb0; 0; 4];
        signers.set(0, true);
        signers.set(1, true);

        let weak_qc = QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: sks[0].sign(b"dummy"),
            signers,
        };

        let result =
            engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                view,
                block_hash,
                commit_qc: weak_qc,
                validator_changes_hash: alloy_primitives::B256::ZERO,
            })));
        assert!(result.is_err());
        match result.unwrap_err() {
            crate::error::ConsensusError::InsufficientVotes { have, need, .. } => {
                assert_eq!(have, 2);
                assert_eq!(need, 3);
            }
            other => panic!("expected InsufficientVotes, got: {:?}", other),
        }
    }

    #[test]
    fn test_decide_rejects_forged_signature() {
        use crate::protocol::quorum::signing_message;
        use bitvec::prelude::*;

        let (mut engine, sks, _vs, _rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xD4);
        let view = 1u64;

        let wrong_msg = signing_message(view, &block_hash);
        let sigs: Vec<_> = (0..3u32)
            .map(|i| sks[i as usize].sign(&wrong_msg))
            .collect();
        let sig_refs: Vec<_> = sigs.iter().collect();
        let agg_sig = n42_primitives::bls::AggregateSignature::aggregate(&sig_refs).unwrap();

        let mut signers = bitvec![u8, Msb0; 0; 4];
        signers.set(0, true);
        signers.set(1, true);
        signers.set(2, true);

        let forged_qc = QuorumCertificate {
            view,
            block_hash,
            aggregate_signature: agg_sig,
            signers,
        };
        let result =
            engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                view,
                block_hash,
                commit_qc: forged_qc,
                validator_changes_hash: alloy_primitives::B256::ZERO,
            })));
        assert!(result.is_err());
        match result.unwrap_err() {
            crate::error::ConsensusError::InvalidQC { view: v, reason } => {
                assert_eq!(v, view);
                assert!(reason.contains("commit QC"), "got: {reason}");
            }
            other => panic!("expected InvalidQC, got: {:?}", other),
        }
    }

    /// Plan #2 regression: a Byzantine leader cannot attach a fake
    /// `validator_changes_hash` to a Decide whose CommitQC was signed under
    /// a different changes_hash. The R2 commit-vote signing message now
    /// binds the hash, so the BLS aggregate verify catches the mismatch.
    #[test]
    fn test_decide_rejects_forged_changes_hash() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 0);
        let block_hash = B256::repeat_byte(0xCB);
        let view = 1u64;

        // Honest commit_qc — signed under ZERO (no validator changes).
        let honest_commit_qc = build_test_commit_qc(view, block_hash, &sks, &vs, &[0, 1, 2]);
        // Byzantine leader keeps the same commit_qc but swaps the
        // changes_hash to something nonzero, hoping followers will commit
        // their local pending changes.
        let forged_decide = Decide {
            view,
            block_hash,
            commit_qc: honest_commit_qc,
            validator_changes_hash: B256::repeat_byte(0xEE),
        };
        let err = engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
                forged_decide,
            )))
            .expect_err("forged changes_hash must fail commit_qc verification");
        match err {
            crate::error::ConsensusError::InvalidQC { reason, .. } => {
                assert!(reason.contains("commit QC"), "got: {reason}");
            }
            other => panic!("expected InvalidQC, got: {other:?}"),
        }
    }

    #[test]
    fn test_block_imported_caches_hash() {
        let (mut engine, _sks, _, _rx) = make_engine(4, 0);
        let hash = B256::repeat_byte(0xBB);

        engine
            .process_event(ConsensusEvent::BlockImported(hash))
            .expect("BlockImported should succeed");

        // Block data without its parent is tracked as evidence only.
        assert!(engine.imported_blocks.contains(&hash));
    }

    #[test]
    fn test_imported_blocks_capacity_bound() {
        let (mut engine, _sks, _, _rx) = make_engine(4, 0);

        for i in 0..64u8 {
            engine
                .process_event(ConsensusEvent::BlockImported(B256::repeat_byte(i)))
                .expect("BlockImported should succeed");
        }
        assert_eq!(engine.imported_blocks.len(), 64);

        engine
            .process_event(ConsensusEvent::BlockImported(B256::repeat_byte(0xFF)))
            .expect("BlockImported at capacity should succeed");
        assert_eq!(engine.imported_blocks.len(), 64);
        assert!(engine.imported_blocks.contains(&B256::repeat_byte(0xFF)));
        assert!(!engine.imported_blocks.contains(&B256::repeat_byte(0)));
    }

    #[test]
    fn imported_parent_cache_follows_import_evidence_eviction() {
        let (mut engine, _sks, _, _rx) = make_engine(4, 0);

        for i in 0..=64u8 {
            engine
                .process_event(ConsensusEvent::BlockImportedWithParent {
                    block_hash: B256::repeat_byte(i),
                    parent_hash: B256::repeat_byte(i.wrapping_sub(1)),
                })
                .expect("authenticated import should succeed");
        }

        assert_eq!(engine.imported_blocks.len(), 64);
        assert_eq!(engine.imported_parents.len(), 64);
        assert!(!engine.imported_parents.contains_key(&B256::ZERO));
        assert!(
            engine
                .imported_parents
                .keys()
                .all(|hash| engine.imported_blocks.contains(hash)),
            "parent metadata must never outlive its import evidence"
        );
    }

    #[test]
    fn native_timeout_keeps_parent_metadata_with_import_evidence() {
        let (mut engine, _sks, _, _rx) = make_engine(4, 0);
        assert!(!engine.signing_profile.is_gov5());
        for i in 0..8u8 {
            engine
                .process_event(ConsensusEvent::BlockImportedWithParent {
                    block_hash: B256::repeat_byte(i),
                    parent_hash: B256::repeat_byte(i.wrapping_sub(1)),
                })
                .expect("authenticated import should succeed");
        }
        assert_eq!(engine.imported_parents.len(), 8);

        engine.on_timeout().expect("timeout should succeed");
        // Every profile keeps import evidence across views (the next view's
        // Round-1 vote may need it); parent edges stay bound to it and
        // leave with it under the FIFO bound.
        assert_eq!(engine.imported_blocks.len(), 8);
        assert_eq!(engine.imported_parents.len(), 8);
        assert!(
            engine
                .imported_parents
                .keys()
                .all(|hash| engine.imported_blocks.contains(hash))
        );
    }

    /// A deferred H2 vote waits on one specific hash, and catching up imports
    /// enough blocks to evict it. The awaited entry must survive: the
    /// orchestrator never re-emits `BlockImported` for a hash reth already
    /// executed, so evicting it would strand the vote for the whole view.
    #[test]
    fn imported_block_eviction_keeps_the_hash_a_deferred_vote_waits_on() {
        let (mut engine, _sks, _, _rx) = make_engine(4, 0);
        let awaited = B256::repeat_byte(0x01);

        engine
            .process_event(ConsensusEvent::BlockImported(awaited))
            .expect("BlockImported should succeed");
        engine.pending_proposal = Some(PendingProposal {
            view: engine.current_view(),
            block_hash: awaited,
            justify_block: B256::ZERO,
            justify_view: 0,
            alt_justifies: Vec::new(),
        });

        for index in 0..128u64 {
            let mut bytes = [0x7f; 32];
            bytes[24..].copy_from_slice(&index.to_be_bytes());
            engine
                .process_event(ConsensusEvent::BlockImported(B256::from(bytes)))
                .expect("BlockImported should succeed");
        }

        assert!(
            engine.imported_blocks.contains(&awaited),
            "the awaited hash must not be evicted while a vote is deferred on it"
        );
        assert!(
            engine.imported_blocks.len() <= 65,
            "keeping the live hash must not unbound the cache: {}",
            engine.imported_blocks.len()
        );
        assert_eq!(
            engine.imported_blocks.len(),
            engine.imported_block_fifo.len()
        );
    }

    #[test]
    fn test_far_future_proposal_triggers_view_jump() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xF0);
        let justify_qc = build_test_prepare_qc(99, B256::repeat_byte(0xEF), &sks, &vs, &[0, 1, 2]);

        let msg = crate::protocol::quorum::proposal_signing_message(far_view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: far_view,
            block_hash,
            justify_qc,
            proposer: 0,
            signature: sks[0].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("far-future proposal with valid QC should trigger view jump");

        assert_eq!(engine.current_view(), far_view);

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SyncRequired {
                local_view: 1,
                target_view: 100
            }
        )));
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::ViewChanged { new_view: 100 }))
        );
    }

    #[test]
    fn test_far_future_proposal_with_commit_qc_triggers_view_jump() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xF5);
        let justify_qc = build_test_commit_qc(99, B256::repeat_byte(0xF4), &sks, &vs, &[0, 1, 2]);

        let msg = crate::protocol::quorum::proposal_signing_message(far_view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: far_view,
            block_hash,
            justify_qc,
            proposer: 0,
            signature: sks[0].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("far-future proposal with commit QC should trigger view jump");

        assert_eq!(engine.current_view(), far_view);

        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SyncRequired {
                local_view: 1,
                target_view: 100
            }
        )));
    }

    #[test]
    fn test_message_view_cannot_jump_past_qc_successor() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let qc_view = 99u64;
        let forged_message_view = qc_view + 1_000;
        let block_hash = B256::repeat_byte(0xF6);
        let justify_qc =
            build_test_prepare_qc(qc_view, B256::repeat_byte(0xF7), &sks, &vs, &[0, 1, 2]);
        let msg = crate::protocol::quorum::proposal_signing_message(
            forged_message_view,
            &block_hash,
            &None,
        );
        // The signature covers the view, so its leader must have signed it.
        let leader = engine.leader_index_for_view(forged_message_view);
        let proposal = n42_primitives::consensus::Proposal {
            view: forged_message_view,
            block_hash,
            justify_qc,
            proposer: leader,
            signature: sks[leader as usize].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("valid QC should justify only its successor view");

        assert_eq!(engine.current_view(), qc_view + 1);
        assert!(engine.future_msg_buffer.is_empty());
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SyncRequired {
                local_view: 1,
                target_view: 100
            }
        )));
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::ViewChanged { new_view: 100 }))
        );
    }

    #[test]
    fn test_far_future_timeout_jumps_only_to_prepare_qc_successor() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let far_view = 200u64;
        let high_qc = build_test_prepare_qc(190, B256::repeat_byte(0xBE), &sks, &vs, &[0, 1, 2]);

        let msg = timeout_signing_message(far_view);
        let timeout = TimeoutMessage {
            view: far_view,
            high_qc,
            sender: 2,
            signature: sks[2].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
            .expect("far-future timeout with valid QC should trigger view jump");

        assert_eq!(engine.current_view(), 191);
        assert_eq!(engine.future_msg_buffer.len(), 1);
        assert_eq!(engine.future_msg_buffer[0].0, far_view);
        while rx.try_recv().is_ok() {}
    }

    #[test]
    fn test_far_future_timeout_jumps_only_to_commit_qc_successor() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let far_view = 200u64;
        let high_qc = build_test_commit_qc(190, B256::repeat_byte(0xBD), &sks, &vs, &[0, 1, 2]);

        let msg = timeout_signing_message(far_view);
        let timeout = TimeoutMessage {
            view: far_view,
            high_qc,
            sender: 2,
            signature: sks[2].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
            .expect("far-future timeout with commit QC should trigger view jump");

        assert_eq!(engine.current_view(), 191);
        assert_eq!(engine.future_msg_buffer.len(), 1);
        assert_eq!(engine.future_msg_buffer[0].0, far_view);
        while rx.try_recv().is_ok() {}
    }

    #[test]
    fn test_far_future_vote_without_qc_is_dropped() {
        use crate::protocol::quorum::signing_message;

        let (mut engine, sks, _, _rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xAA);
        let msg = signing_message(far_view, &block_hash);
        let vote = Vote {
            view: far_view,
            block_hash,
            voter: 2,
            signature: sks[2].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
            .expect("far-future vote should be silently dropped");

        assert_eq!(engine.current_view(), 1);
    }

    #[test]
    fn test_far_future_invalid_qc_is_dropped() {
        use crate::protocol::quorum::signing_message;
        use bitvec::prelude::*;

        let (mut engine, sks, _, _rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xBB);

        let wrong_msg = signing_message(99, &B256::repeat_byte(0xFF));
        let sigs: Vec<_> = (0..3u32)
            .map(|i| sks[i as usize].sign(&wrong_msg))
            .collect();
        let sig_refs: Vec<_> = sigs.iter().collect();
        let agg_sig = n42_primitives::bls::AggregateSignature::aggregate(&sig_refs).unwrap();

        let mut signers = bitvec![u8, Msb0; 0; 4];
        signers.set(0, true);
        signers.set(1, true);
        signers.set(2, true);

        let forged_qc = QuorumCertificate {
            view: 99,
            block_hash: B256::repeat_byte(0xEE),
            aggregate_signature: agg_sig,
            signers,
        };

        let msg = crate::protocol::quorum::proposal_signing_message(far_view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: far_view,
            block_hash,
            justify_qc: forged_qc,
            proposer: 0,
            signature: sks[0].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("far-future proposal with invalid QC should be silently dropped");

        assert_eq!(engine.current_view(), 1);
    }

    #[test]
    fn test_far_future_genesis_qc_is_dropped() {
        let (mut engine, sks, _, _rx) = make_engine(4, 0);
        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xCC);

        let msg = crate::protocol::quorum::proposal_signing_message(far_view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: far_view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 0,
            signature: sks[0].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("far-future proposal with genesis QC should be silently dropped");

        assert_eq!(engine.current_view(), 1);
    }

    #[test]
    fn test_view_jump_resets_consecutive_timeouts() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);

        engine.on_timeout().expect("timeout");
        while rx.try_recv().is_ok() {}
        assert!(engine.consecutive_timeouts() >= 1);

        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xDD);
        let justify_qc = build_test_prepare_qc(99, B256::repeat_byte(0xDE), &sks, &vs, &[0, 1, 2]);

        let msg = crate::protocol::quorum::proposal_signing_message(far_view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: far_view,
            block_hash,
            justify_qc,
            proposer: 0,
            signature: sks[0].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("should trigger view jump");

        assert_eq!(engine.current_view(), 100);
        assert_eq!(engine.consecutive_timeouts(), 0);
    }

    #[test]
    fn test_view_jump_updates_locked_qc() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.locked_qc().view, 0);

        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xEE);
        let justify_qc = build_test_prepare_qc(95, B256::repeat_byte(0x95), &sks, &vs, &[0, 1, 2]);

        let msg = crate::protocol::quorum::proposal_signing_message(far_view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: far_view,
            block_hash,
            justify_qc,
            proposer: 0,
            signature: sks[0].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("should trigger view jump");

        while rx.try_recv().is_ok() {}
        assert_eq!(engine.locked_qc().view, 95);
    }

    #[test]
    fn test_view_jump_does_not_downgrade_locked_qc() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);

        let commit_qc = build_test_commit_qc(1, B256::repeat_byte(0x01), &sks, &vs, &[0, 1, 2]);
        let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
            view: 1,
            block_hash: B256::repeat_byte(0x01),
            commit_qc,
            validator_changes_hash: alloy_primitives::B256::ZERO,
        })));
        while rx.try_recv().is_ok() {}

        let commit_qc2 = build_test_commit_qc(2, B256::repeat_byte(0x02), &sks, &vs, &[0, 1, 2]);
        let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
            view: 2,
            block_hash: B256::repeat_byte(0x02),
            commit_qc: commit_qc2,
            validator_changes_hash: alloy_primitives::B256::ZERO,
        })));
        while rx.try_recv().is_ok() {}

        let high_qc = build_test_prepare_qc(50, B256::repeat_byte(0x50), &sks, &vs, &[0, 1, 2]);
        engine.round_state.update_locked_qc(&high_qc);
        assert_eq!(engine.locked_qc().view, 50);

        let far_view = 200u64;
        let low_qc = build_test_prepare_qc(30, B256::repeat_byte(0x30), &sks, &vs, &[0, 1, 2]);
        let msg = timeout_signing_message(far_view);
        let timeout = TimeoutMessage {
            view: far_view,
            high_qc: low_qc,
            sender: 2,
            signature: sks[2].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
            .expect("should trigger view jump via timeout");

        while rx.try_recv().is_ok() {}
        assert_eq!(engine.current_view(), 31);
        assert_eq!(
            engine.locked_qc().view,
            50,
            "locked_qc should NOT downgrade from 50 to 30"
        );
    }

    #[test]
    fn test_increased_future_view_window_buffers_50() {
        use crate::protocol::quorum::signing_message;

        let (mut engine, sks, _, _rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let view = 51u64;
        let block_hash = B256::repeat_byte(0xFF);
        let msg = signing_message(view, &block_hash);
        let vote = Vote {
            view,
            block_hash,
            voter: 2,
            signature: sks[2].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
            .expect("vote at view 51 should be buffered");

        assert_eq!(engine.future_msg_buffer.len(), 1);
        assert_eq!(engine.future_msg_buffer[0].0, 51);
    }

    #[test]
    fn test_decide_bypasses_view_jump_path() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xAB);
        let commit_qc = build_test_commit_qc(far_view, block_hash, &sks, &vs, &[0, 1, 2]);
        let decide = Decide {
            view: far_view,
            block_hash,
            commit_qc,
            validator_changes_hash: alloy_primitives::B256::ZERO,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(decide)))
            .expect("Decide should use direct bypass path");

        assert_eq!(engine.current_view(), 101);

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::SyncRequired { .. }))
        );
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::BlockCommitted { .. }))
        );
    }

    #[test]
    fn test_on_timeout_repeat_rebroadcasts() {
        // Repeat on_timeout() calls intentionally re-broadcast the Timeout message so
        // validators who missed the first message (network jitter, late join) can still
        // collect our vote for TC formation. The consecutive_timeouts counter must NOT
        // increment on repeats (pacemaker backoff should not compound).
        let (mut engine, _, _, mut rx) = make_engine(4, 0);

        engine.on_timeout().expect("first timeout");
        let t1 = engine.consecutive_timeouts();
        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        let broadcast_count_1 = outputs
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(_))
                )
            })
            .count();
        assert_eq!(broadcast_count_1, 1);

        engine.on_timeout().expect("repeat timeout");
        // consecutive_timeouts must not increment on repeat (no double backoff).
        assert_eq!(engine.consecutive_timeouts(), t1);
        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        let broadcast_count_2 = outputs
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(_))
                )
            })
            .count();
        // Repeat timeout re-broadcasts to help late/slow validators collect our vote.
        assert_eq!(broadcast_count_2, 1);
    }

    #[test]
    fn test_verified_repeat_timeout_is_relayed_to_next_leader_once() {
        // View 1's next leader is validator 2 in a four-validator set. Validator 0
        // has already timed out and receives validator 1's vote. The first verified
        // copy is relayed, while redundant H2-v4 transport copies must not be fanned
        // out again or they form a positive feedback loop.
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        engine.on_timeout().expect("local timeout");
        while rx.try_recv().is_ok() {}

        let timeout = TimeoutMessage {
            view: 1,
            high_qc: QuorumCertificate::genesis(),
            sender: 1,
            signature: sks[1].sign(&timeout_signing_message(1)),
        };

        for expected_relays in [1, 0] {
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                    timeout.clone(),
                )))
                .expect("verified timeout should be accepted or deduplicated");

            let relays = std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|output| {
                    matches!(
                        output,
                        EngineOutput::SendToValidator(
                            2,
                            ConsensusMessage::Timeout(relayed)
                        ) if relayed.sender == 1 && relayed.view == 1
                    )
                })
                .count();
            assert_eq!(
                relays, expected_relays,
                "only the first verified timeout copy may be relayed"
            );
        }
    }

    #[test]
    fn test_single_timeout_at_window_boundary_is_buffered() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let boundary_view = 1 + FUTURE_VIEW_WINDOW;
        let msg = timeout_signing_message(boundary_view);
        let timeout = TimeoutMessage {
            view: boundary_view,
            high_qc: QuorumCertificate::genesis(),
            sender: 2,
            signature: sks[2].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
            .expect("timeout at window boundary should be buffered");

        assert_eq!(engine.current_view(), 1);
        assert_eq!(engine.future_msg_buffer.len(), 1);
        assert_eq!(engine.future_msg_buffer[0].0, boundary_view);
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            !outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::SyncRequired { .. })),
            "genesis high_qc should not trigger sync"
        );
    }

    #[test]
    fn test_observer_buffers_single_future_timeout_without_rebroadcast() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        let sks: Vec<_> = (0..4).map(|i| test_key(0x90 + i as u8)).collect();
        let infos: Vec<ValidatorInfo> = sks[..3]
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let vs = ValidatorSet::new(&infos, 0);
        let (output_tx, mut rx) = mpsc::channel(64);
        let mut engine =
            ConsensusEngine::new(3, sks[3].clone(), vs.clone(), 60_000, 120_000, output_tx);

        let timeout_view = 31u64;
        let high_qc = build_test_prepare_qc(29, B256::repeat_byte(0xAC), &sks, &vs, &[0, 1, 2]);
        let timeout = TimeoutMessage {
            view: timeout_view,
            high_qc,
            sender: 1,
            signature: sks[1].sign(&timeout_signing_message(timeout_view)),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
            .expect("observer should buffer a future timeout");

        assert_eq!(engine.current_view(), 30);
        assert_eq!(engine.future_msg_buffer.len(), 1);
        assert_eq!(engine.future_msg_buffer[0].0, timeout_view);

        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SyncRequired {
                local_view: 1,
                target_view: 30,
            }
        )));
        assert!(
            !outputs.iter().any(|o| matches!(
                o,
                EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(_))
            )),
            "observer must not rebroadcast timeout with a stale/provisional index"
        );
    }

    #[test]
    fn future_timeout_high_qc_recovers_lagging_cross_epoch_leader() {
        use crate::protocol::quorum::timeout_signing_message;

        let (fresh, sks, vs, _) = make_engine(4, 3);
        let (output_tx, mut output_rx) = mpsc::channel(64);
        let mut epoch_manager = EpochManager::from_epoch(vs.clone(), 30, 1);
        // Cross-epoch recovery is safe only when the target view's authority is
        // known exactly. A static schedule may explicitly stage the unchanged
        // committee; absence of a staged set must fail closed because the lagging
        // node cannot know whether remote governance rotated membership.
        epoch_manager
            .stage_next_epoch(&vs.validator_infos(), vs.fault_tolerance())
            .unwrap();
        let mut engine = ConsensusEngine::with_recovered_state(
            3,
            sks[3].clone(),
            epoch_manager,
            60_000,
            120_000,
            output_tx,
            59,
            fresh.locked_qc().clone(),
            fresh.last_committed_qc().clone(),
            0,
            0,
        );
        let timeout_view = 82;
        let high_qc = build_test_prepare_qc(81, B256::repeat_byte(0x82), &sks, &vs, &[0, 1, 2]);
        let timeout = TimeoutMessage {
            view: timeout_view,
            high_qc,
            sender: 0,
            signature: sks[0].sign(&timeout_signing_message(timeout_view)),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
            .expect("the quorum-authenticated high QC should recover the lagging leader");

        assert_eq!(engine.current_view(), timeout_view);
        assert_eq!(engine.epoch_manager.current_epoch(), 2);
        assert_eq!(
            engine
                .timeout_collector
                .as_ref()
                .expect("the current-view timeout should be collected")
                .timeout_count(),
            1
        );
        let outputs: Vec<_> = std::iter::from_fn(|| output_rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|output| matches!(
            output,
            EngineOutput::SyncRequired {
                local_view: 59,
                target_view: 82,
            }
        )));
    }

    #[test]
    fn test_process_timeout_beyond_window_dropped() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        let (mut engine, sks, _, _rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let beyond_view = 1 + FUTURE_VIEW_WINDOW + 1;
        let msg = timeout_signing_message(beyond_view);
        let timeout = TimeoutMessage {
            view: beyond_view,
            high_qc: QuorumCertificate::genesis(),
            sender: 2,
            signature: sks[2].sign(&msg),
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
            .expect("timeout beyond window should be silently dropped");

        assert_eq!(engine.current_view(), 1);
    }

    #[test]
    fn future_timeout_quorum_advances_only_with_a_valid_tc() {
        use crate::protocol::quorum::timeout_signing_message;

        // For four validators, view 6's leader is validator 2. Start it far
        // behind at view 1 and deliver three distinct timeouts for view 5.
        let (mut engine, sks, _, mut rx) = make_engine(4, 2);
        let timeout_view = 5;
        let msg = timeout_signing_message(timeout_view);

        for sender in [0u32, 1] {
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                    TimeoutMessage {
                        view: timeout_view,
                        high_qc: QuorumCertificate::genesis(),
                        sender,
                        signature: sks[sender as usize].sign(&msg),
                    },
                )))
                .expect("valid future timeout should be collected");
            if sender == 0 {
                assert_eq!(engine.current_view(), 1, "one future report cannot synchronize");
            } else {
                // Two verified future reports plus our own timeout supply
                // all three signatures of this four-validator TC.
                assert_eq!(engine.current_view(), 6);
            }
        }

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                TimeoutMessage {
                    view: timeout_view,
                    high_qc: QuorumCertificate::genesis(),
                    sender: 2,
                    signature: sks[2].sign(&msg),
                },
            )))
            .expect("a verified future timeout quorum should form a TC");

        assert_eq!(engine.current_view(), 6);
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let new_view = outputs.iter().find_map(|output| match output {
            EngineOutput::BroadcastMessage(ConsensusMessage::NewView(new_view)) => Some(new_view),
            _ => None,
        });
        let new_view = new_view.expect("the next-view leader must broadcast the TC proof");
        assert_eq!(new_view.view, 6);
        assert_eq!(new_view.timeout_cert.view, timeout_view);
        crate::protocol::quorum::verify_tc(&new_view.timeout_cert, engine.validator_set())
            .expect("future recovery must produce a cryptographically valid TC");
    }

    /// A copy of a member's Timeout with an older true certificate came first.
    /// The member's own copy counts for nothing more, but its
    /// certificate raises the lock and is the one a TC would carry, in the
    /// current view and in a later one, and no lower copy takes it away.
    #[test]
    fn a_second_copy_of_a_timeout_brings_its_higher_certificate() {
        for ahead in [0, 1] {
            let (mut engine, sks, vs, _rx) = make_engine(AM33B_N, 0);
            engine.advance_to_view(5).unwrap();
            let view = 5 + ahead;
            let signers = [0, 1, 2, 3, 4];
            let qc = |v: u64| {
                build_test_prepare_qc(v, B256::repeat_byte(v as u8), &sks, &vs, &signers)
            };
            for (high_qc, highest) in [
                (QuorumCertificate::genesis(), 0),
                (qc(3), 3),
                (qc(2), 3),
                (qc(4), 4),
            ] {
                am33b_deliver(&mut engine, am33b_timeout_with_qc(view, 1, &sks, high_qc));
                assert_eq!(engine.timeouts_held(view), 1, "ahead {ahead}");
                let collector = match ahead {
                    0 => engine.timeout_collector.as_ref(),
                    _ => engine.future_timeout_collectors.get(&view),
                };
                assert_eq!(
                    collector.unwrap().high_qc_view(1),
                    Some(highest),
                    "ahead {ahead}"
                );
                assert_eq!(engine.locked_qc().view, highest, "ahead {ahead}");
            }
        }
    }

    /// The same for a NewView: a later copy whose TC has a higher certificate
    /// raises the lock after the view was entered on the first one.
    #[test]
    fn a_second_copy_of_a_new_view_brings_its_higher_certificate() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 0);
        engine.advance_to_view(5).unwrap();
        let next = engine.view_after_tc(5);
        let leader = engine.leader_index_for_view(next);
        let qc = |v: u64| {
            build_test_prepare_qc(v, B256::repeat_byte(v as u8), &sks, &vs, &[0, 1, 2])
        };
        for (high_qc, lock) in [
            (QuorumCertificate::genesis(), 0),
            (qc(3), 3),
            (qc(2), 3),
            (qc(4), 4),
        ] {
            let signed = crate::protocol::quorum::newview_signing_message(next);
            let message = ConsensusMessage::NewView(n42_primitives::consensus::NewView {
                view: next,
                timeout_cert: am38_tc(5, high_qc, &sks, &vs),
                leader,
                signature: sks[leader as usize].sign(&signed),
            });
            am33b_deliver(&mut engine, message);
            assert_eq!((engine.current_view(), engine.locked_qc().view), (next, lock));
        }
    }

    /// A member that is a view ahead may time out in the lower view as well: both
    /// its Timeouts count, each for its own view, whichever arrives first.
    #[test]
    fn a_timeout_counts_beside_a_higher_one_of_the_same_sender() {
        for higher_first in [false, true] {
            let (mut engine, sks, _vs, _rx) = make_engine(7, 0);
            let view = engine.current_view();
            let timeout = |view: u64, sender: u32| {
                ConsensusEvent::Message(ConsensusMessage::Timeout(TimeoutMessage {
                    view,
                    high_qc: QuorumCertificate::genesis(),
                    sender,
                    signature: sks[sender as usize].sign(&timeout_signing_message(view)),
                }))
            };
            let order = match higher_first {
                true => [view + 1, view],
                false => [view, view + 1],
            };
            for timed_out in order {
                engine.process_event(timeout(timed_out, 6)).unwrap();
            }
            let at = format!("higher first: {higher_first}");
            assert_eq!(engine.timeouts_held(view), 1, "{at}");
            assert_eq!(engine.timeouts_held(view + 1), 1, "{at}");
            for sender in 1..5 {
                engine.process_event(timeout(view, sender)).unwrap();
            }
            assert!(
                engine.current_view() > view,
                "{at}: five Timeouts, the ahead member's included, end the view"
            );
        }
    }

    #[test]
    fn future_timeout_quorum_rejects_unknown_epoch_set_fallback() {
        use crate::protocol::quorum::timeout_signing_message;

        // Epoch 1 begins at view 3, but no next set has been staged. The legacy
        // resolver would fall back to epoch 0's set; the recovery path must not.
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        engine.epoch_manager = EpochManager::with_epoch_length(vs, 2);
        let timeout_view = 3;
        let msg = timeout_signing_message(timeout_view);

        for sender in [0u32, 1, 2] {
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                    TimeoutMessage {
                        view: timeout_view,
                        high_qc: QuorumCertificate::genesis(),
                        sender,
                        signature: sks[sender as usize].sign(&msg),
                    },
                )))
                .expect("unknown-epoch timeout should be buffered without aggregation");
        }

        assert_eq!(engine.current_view(), 1);
        assert!(engine.future_timeout_collectors.is_empty());
        assert_eq!(engine.future_msg_buffer.len(), 3);
        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok()).any(|output| matches!(
                output,
                EngineOutput::BroadcastMessage(ConsensusMessage::NewView(_))
            ))
        );
    }

    #[test]
    fn test_tc_formation_from_external_timeouts() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        // View 1 leader = 1, next leader (view 2) = 2. Run on node 2.
        let (mut engine, sks, _, mut rx) = make_engine(4, 2);
        assert_eq!(engine.current_view(), 1);

        engine.on_timeout().expect("own timeout");
        while rx.try_recv().is_ok() {}

        let msg = timeout_signing_message(1);
        let timeout0 = TimeoutMessage {
            view: 1,
            high_qc: QuorumCertificate::genesis(),
            sender: 0,
            signature: sks[0].sign(&msg),
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout0)))
            .expect("timeout from 0");

        let timeout1 = TimeoutMessage {
            view: 1,
            high_qc: QuorumCertificate::genesis(),
            sender: 1,
            signature: sks[1].sign(&msg),
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout1)))
            .expect("timeout from 1 should form TC");

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::NewView(_))
        )));
        assert_eq!(engine.current_view(), 2);
    }

    #[test]
    fn test_duplicate_timeout_from_one_signer_cannot_form_tc() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        // Node 2 is the next leader and would form a TC if the duplicate were
        // incorrectly counted as the third distinct timeout.
        let (mut engine, sks, _, mut rx) = make_engine(4, 2);
        engine.on_timeout().expect("own timeout");
        while rx.try_recv().is_ok() {}

        let msg = timeout_signing_message(1);
        for _ in 0..2 {
            let duplicate = TimeoutMessage {
                view: 1,
                high_qc: QuorumCertificate::genesis(),
                sender: 0,
                signature: sks[0].sign(&msg),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                    duplicate,
                )))
                .expect("duplicate delivery should be ignored");
        }

        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(!outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::NewView(_))
        )));
        assert_eq!(engine.current_view(), 1);
        assert_eq!(
            engine
                .timeout_collector
                .as_ref()
                .expect("collector should exist")
                .timeout_count(),
            2,
            "only the local signer and one external signer may be counted"
        );
    }

    #[test]
    fn future_reports_synchronize_without_replacing_quorum_or_finality() {
        let (mut engine, sks, _, mut rx) = make_engine(7, 0);
        let view = 5;
        for sender in 1..=3 {
            let message = engine.signing_profile.timeout_message(view);
            engine.process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(TimeoutMessage {
                view,
                high_qc: QuorumCertificate::genesis(),
                sender,
                signature: engine.signing_profile.sign(&sks[sender as usize], &message),
            }))).unwrap();
            assert_eq!(engine.current_view(), if sender < 3 { 1 } else { view });
            assert_eq!(engine.round_state.locked_qc().view, 0);
            assert_eq!(engine.last_committed_qc().view, 0);
        }
        assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|o| matches!(o,
            EngineOutput::BroadcastMessage(ConsensusMessage::NewView(_)))));
        let message = engine.signing_profile.timeout_message(view);
        engine.process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender: 4,
            signature: engine.signing_profile.sign(&sks[4], &message),
        }))).unwrap();
        assert_eq!(engine.current_view(), 6, "only the full five-signature TC advances to the successor");
        assert_eq!(engine.last_committed_qc().view, 0);
    }

    #[test]
    fn verified_five_of_seven_timeouts_skip_two_offline_leaders() {
        for mode in 0..3 {
            let (mut engine, sks, _, mut rx) = make_engine(7, 0);
            if mode == 1 {
                engine.enable_gov5_legacy_signing();
            } else if mode == 2 {
                engine.enable_h2_v4_signing(n42_primitives::consensus::H2V4ChainIdentity {
                    chain_id: 94,
                    genesis_hash: B256::repeat_byte(0x11),
                });
            }
            engine.advance_to_view(4).unwrap();
            while rx.try_recv().is_ok() {}
            // Only validators 0..4 are online. Views 5 and 6 select dead leaders.
            for view in 4..=6 {
                engine.on_timeout().unwrap();
                for sender in 1..=4 {
                    if sender == 4 {
                        assert_eq!(engine.current_view(), view, "four signatures cannot advance");
                    }
                    let message = engine.signing_profile.timeout_message(view);
                    let timeout = TimeoutMessage {
                        view,
                        high_qc: QuorumCertificate::genesis(),
                        sender,
                        signature: engine.signing_profile.sign(&sks[sender as usize], &message),
                    };
                    engine.process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout))).unwrap();
                }
                assert_eq!(engine.current_view(), view + 1);
                while let Ok(output) = rx.try_recv() {
                    if let EngineOutput::BroadcastMessage(ConsensusMessage::NewView(nv)) = output {
                        assert_eq!(nv.view, 7, "non-leaders cannot announce NewView");
                        assert_eq!(nv.leader, 0);
                    }
                }
            }
        }
    }

    #[test]
    fn test_tc_non_leader_no_newview() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        // Next leader (view 2) = 2. Run on node 0 — NOT the next leader.
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);

        engine.on_timeout().expect("own timeout");
        while rx.try_recv().is_ok() {}

        let msg = timeout_signing_message(1);
        for &i in &[1u32, 2] {
            let timeout = TimeoutMessage {
                view: 1,
                high_qc: QuorumCertificate::genesis(),
                sender: i,
                signature: sks[i as usize].sign(&msg),
            };
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
                .expect("timeout should succeed");
        }

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }
        assert!(!outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::NewView(_))
        )));
        assert_eq!(engine.current_view(), 2);
    }

    #[test]
    fn test_advance_to_view_replays_buffered() {
        use crate::protocol::quorum::signing_message;

        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let view5_hash = B256::repeat_byte(0x55);
        let msg = signing_message(5, &view5_hash);
        let vote = Vote {
            view: 5,
            block_hash: view5_hash,
            voter: 2,
            signature: sks[2].sign(&msg),
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Vote(vote)))
            .expect("future Vote should be buffered");

        assert_eq!(engine.current_view(), 1);
        assert_eq!(engine.future_msg_buffer.len(), 1);
        assert_eq!(engine.future_msg_buffer[0].0, 5);

        for v in 1u64..=4 {
            let bh = B256::repeat_byte(v as u8);
            let cqc = build_test_commit_qc(v, bh, &sks, &vs, &[0, 1, 2]);
            let _ =
                engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                    view: v,
                    block_hash: bh,
                    commit_qc: cqc,
                    validator_changes_hash: alloy_primitives::B256::ZERO,
                })));
            while rx.try_recv().is_ok() {}
        }

        assert_eq!(engine.current_view(), 5);
        assert!(engine.future_msg_buffer.is_empty());
    }

    #[test]
    fn test_advance_to_view_monotonic() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);

        for v in 1u64..=9 {
            let bh = B256::repeat_byte(v as u8);
            let cqc = build_test_commit_qc(v, bh, &sks, &vs, &[0, 1, 2]);
            let _ =
                engine.process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                    view: v,
                    block_hash: bh,
                    commit_qc: cqc,
                    validator_changes_hash: alloy_primitives::B256::ZERO,
                })));
        }
        while rx.try_recv().is_ok() {}
        assert_eq!(engine.current_view(), 10);

        let _ = engine.advance_to_view(5);
        assert_eq!(engine.current_view(), 10);

        let _ = engine.advance_to_view(10);
        assert_eq!(engine.current_view(), 10);

        let _ = engine.advance_to_view(15);
        assert_eq!(engine.current_view(), 15);
    }

    #[test]
    fn test_buffer_eviction_removes_lowest_view() {
        use crate::protocol::quorum::signing_message;

        let (mut engine, sks, _, _rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        // Directly fill the buffer beyond MAX_FUTURE_MESSAGES to test eviction logic.
        // Using process_event is limited by FUTURE_VIEW_WINDOW, so populate directly.
        for v in 2u64..=(MAX_FUTURE_MESSAGES as u64 + 5) {
            let block_hash = B256::repeat_byte((v % 256) as u8);
            let msg = signing_message(v, &block_hash);
            let vote = Vote {
                view: v,
                block_hash,
                voter: 1,
                signature: sks[1].sign(&msg),
            };

            // Simulate the eviction logic from process_message
            if engine.future_msg_buffer.len() >= MAX_FUTURE_MESSAGES {
                if let Some(min_idx) = engine
                    .future_msg_buffer
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, (view, _))| *view)
                    .map(|(i, _)| i)
                {
                    engine.future_msg_buffer.swap_remove(min_idx);
                }
            }
            engine
                .future_msg_buffer
                .push((v, ConsensusMessage::Vote(vote)));
        }

        assert_eq!(engine.future_msg_buffer.len(), MAX_FUTURE_MESSAGES);

        let min_view = engine
            .future_msg_buffer
            .iter()
            .map(|(v, _)| *v)
            .min()
            .unwrap_or(0);
        assert!(
            min_view >= 3,
            "lowest view in buffer should be >= 3 after eviction, got {min_view}"
        );
    }

    #[test]
    fn test_qc_jump_emits_sync_required() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let far_view = 80u64;
        let block_hash = B256::repeat_byte(0xAB);
        let justify_qc = build_test_prepare_qc(79, B256::repeat_byte(0x79), &sks, &vs, &[0, 1, 2]);

        let msg = crate::protocol::quorum::proposal_signing_message(far_view, &block_hash, &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: far_view,
            block_hash,
            justify_qc,
            proposer: 0,
            signature: sks[0].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("far-future proposal should trigger QC jump");

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }

        let sync = outputs.iter().find_map(|o| match o {
            EngineOutput::SyncRequired {
                local_view,
                target_view,
            } => Some((*local_view, *target_view)),
            _ => None,
        });
        assert!(sync.is_some());
        let (local, target) = sync.unwrap();
        assert_eq!(local, 1);
        assert_eq!(target, 80);
    }

    #[test]
    fn test_stale_view_changed_prevented() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert_eq!(engine.current_view(), 1);

        let justify_qc = build_test_prepare_qc(79, B256::repeat_byte(0x79), &sks, &vs, &[0, 1, 2]);
        let msg =
            crate::protocol::quorum::proposal_signing_message(80, &B256::repeat_byte(0xAB), &None);
        let proposal = n42_primitives::consensus::Proposal {
            view: 80,
            block_hash: B256::repeat_byte(0xAB),
            justify_qc,
            proposer: 0,
            signature: sks[0].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("should trigger QC jump to view 80");

        let actual_view = engine.current_view();
        assert!(actual_view >= 80);

        let mut outputs = vec![];
        while let Ok(o) = rx.try_recv() {
            outputs.push(o);
        }

        let view_changed_values: Vec<ViewNumber> = outputs
            .iter()
            .filter_map(|o| match o {
                EngineOutput::ViewChanged { new_view } => Some(*new_view),
                _ => None,
            })
            .collect();

        assert!(!view_changed_values.is_empty());

        let last_vc = *view_changed_values.last().unwrap();
        assert_eq!(
            last_vc, actual_view,
            "ViewChanged should report actual current_view ({}), got {}",
            actual_view, last_vc
        );
    }

    // ── Rotate on timeout (sync standard section 10) ──

    fn rotation(active: bool) -> crate::validator::LeaderSchedule {
        crate::validator::LeaderSchedule {
            tenure: 4,
            rotate_on_timeout_from: active.then_some(0),
        }
    }

    /// A TC for `view` signed by `signers`.
    fn test_tc(
        view: ViewNumber,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
        signers: &[u32],
    ) -> n42_primitives::consensus::TimeoutCertificate {
        use crate::protocol::quorum::{TimeoutCollector, timeout_signing_message};
        let msg = timeout_signing_message(view);
        let mut collector = TimeoutCollector::new(view, vs.len());
        for &signer in signers {
            collector
                .add_verified_timeout(
                    signer,
                    sks[signer as usize].sign(&msg),
                    QuorumCertificate::genesis(),
                )
                .unwrap();
        }
        collector.build_tc(vs).unwrap()
    }

    fn test_new_view(
        view: ViewNumber,
        tc: n42_primitives::consensus::TimeoutCertificate,
        leader: u32,
        sks: &[n42_primitives::BlsSecretKey],
    ) -> ConsensusMessage {
        let message = ConsensusSigningProfile::Native.new_view_message(view);
        ConsensusMessage::NewView(n42_primitives::consensus::NewView {
            view,
            timeout_cert: tc,
            leader,
            signature: sks[leader as usize].sign(&message),
        })
    }

    /// Tenure 4 over 4 validators: views 0-3 are led by 0, 4-7 by 1. With
    /// validator 0 dead at view 1, the TC of view 1 hands the rest of the
    /// window to validator 1 (view 4) when the rule is active, and moves to
    /// view 2, still validator 0's, when it is not.
    #[test]
    fn a_tc_moves_to_the_next_tenure_window_only_when_rotation_is_active() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        for (active, expected_view, expected_leader) in [(true, 4, 1), (false, 2, 0)] {
            let (mut engine, sks, _, mut rx) = make_engine(4, 1);
            engine.set_leader_schedule(rotation(active));
            assert_eq!(engine.current_view(), 1);
            assert_eq!(engine.current_leader_index(), 0);

            engine.on_timeout().expect("own timeout");
            while rx.try_recv().is_ok() {}
            let msg = timeout_signing_message(1);
            for sender in [2u32, 3] {
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                        TimeoutMessage {
                            view: 1,
                            high_qc: QuorumCertificate::genesis(),
                            sender,
                            signature: sks[sender as usize].sign(&msg),
                        },
                    )))
                    .expect("timeout");
            }

            assert_eq!(engine.current_view(), expected_view, "active = {active}");
            assert_eq!(engine.current_leader_index(), expected_leader);
            let new_views: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|output| match output {
                    EngineOutput::BroadcastMessage(ConsensusMessage::NewView(nv)) => Some(nv),
                    _ => None,
                })
                .collect();
            if active {
                // Validator 1 leads view 4 and announces it with the TC.
                assert_eq!(new_views.len(), 1);
                assert_eq!(new_views[0].view, 4);
                assert_eq!(new_views[0].timeout_cert.view, 1);
                assert_eq!(new_views[0].leader, 1);
            } else {
                assert!(new_views.is_empty(), "view 2 is validator 0's");
            }
        }
    }

    #[test]
    fn new_view_must_name_the_view_its_tc_leads_to() {
        for active in [true, false] {
            let (rotated, classic) = (4, 2);
            let (accepted, rejected) = if active {
                ((rotated, 1), (classic, 0))
            } else {
                ((classic, 0), (rotated, 1))
            };

            let (mut engine, sks, vs, _rx) = make_engine(4, 2);
            engine.set_leader_schedule(rotation(active));
            let tc = test_tc(1, &sks, &vs, &[1, 2, 3]);
            let error = engine
                .process_event(ConsensusEvent::Message(test_new_view(
                    rejected.0,
                    tc.clone(),
                    rejected.1,
                    &sks,
                )))
                .expect_err("a NewView for another view than the TC leads to");
            assert!(
                matches!(error, ConsensusError::InvalidTC { view: 1, .. }),
                "active = {active}: {error:?}"
            );
            assert_eq!(engine.current_view(), 1);

            engine
                .process_event(ConsensusEvent::Message(test_new_view(
                    accepted.0, tc, accepted.1, &sks,
                )))
                .expect("the NewView the TC leads to");
            assert_eq!(engine.current_view(), accepted.0, "active = {active}");
        }
    }

    /// Activation from view A: a TC below A is classic, one at A rotates
    /// (vector S8 with tenure 4: TC(5) -> 6, TC(6) -> 8 with A = 6).
    #[test]
    fn rotation_applies_from_its_activation_view() {
        let (mut engine, ..) = make_engine(4, 0);
        engine.set_leader_schedule(crate::validator::LeaderSchedule {
            tenure: 4,
            rotate_on_timeout_from: Some(6),
        });
        assert_eq!(engine.view_after_tc(5), 6);
        assert_eq!(engine.view_after_tc(6), 8);
        // A QC still moves to the next view, and leaders are the grid.
        assert_eq!(engine.leader_index_for_view(6), 1);
        assert_eq!(engine.leader_index_for_view(8), 2);
    }

    // ── AM33: view-timeout backoff for consecutive absent leaders ──

    /// An engine for `n` validators with explicit timeouts, epoch length,
    /// tenure (rotate-on-timeout from genesis) and Profile-1 switch.
    #[allow(clippy::type_complexity)]
    fn am33_engine(
        n: usize,
        my_index: u32,
        (base_ms, max_ms): (u64, u64),
        epoch_length: u64,
        tenure: u64,
        profile1: bool,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        let sks: Vec<_> = (0..n).map(|i| test_key(0x10 + i as u8)).collect();
        let infos: Vec<_> = sks
            .iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let vs = ValidatorSet::new(&infos, ((n as u32).saturating_sub(1)) / 3);
        let epochs = if epoch_length > 0 {
            EpochManager::with_epoch_length(vs.clone(), epoch_length)
        } else {
            EpochManager::new(vs.clone())
        };
        let (output_tx, output_rx) = mpsc::channel(4096);
        let mut engine = ConsensusEngine::with_epoch_manager(
            my_index,
            sks[my_index as usize].clone(),
            epochs,
            base_ms,
            max_ms,
            output_tx,
        );
        if profile1 {
            // Profile 1 signs with H2-v4 only.
            enable_test_h2(&mut engine);
            engine.set_vote_rules(crate::VoteRules::PROFILE1);
        } else {
            engine.set_vote_rules(crate::VoteRules::TODAY);
        }
        engine.set_leader_schedule(crate::validator::LeaderSchedule {
            tenure,
            rotate_on_timeout_from: Some(0),
        });
        (engine, sks, vs, output_rx)
    }

    fn am33_timeout_message(
        engine: &ConsensusEngine,
        view: ViewNumber,
        sender: u32,
        sks: &[n42_primitives::BlsSecretKey],
    ) -> ConsensusEvent {
        let message = engine.signing_profile.timeout_message(view);
        ConsensusEvent::Message(ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc: QuorumCertificate::genesis(),
            sender,
            signature: engine.signing_profile.sign(&sks[sender as usize], &message),
        }))
    }

    /// A QC under the engine's signing profile: a commit QC (`commit`) or a
    /// prepare QC, signed by the first quorum of validators.
    fn am33_qc(
        engine: &ConsensusEngine,
        view: ViewNumber,
        block_hash: B256,
        commit: bool,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
    ) -> QuorumCertificate {
        use crate::protocol::quorum::VoteCollector;
        let profile = engine.signing_profile;
        let message = if commit {
            profile.commit_message(view, block_hash, B256::ZERO)
        } else {
            profile.vote_message(view, block_hash)
        };
        let mut collector = VoteCollector::new(view, block_hash, vs.len());
        for i in 0..vs.quorum_size() as u32 {
            collector
                .add_vote(i, profile.sign(&sks[i as usize], &message))
                .unwrap();
        }
        collector
            .build_qc_with_profile_message(vs, &message, profile)
            .unwrap()
    }

    /// A NewView for `view` from `leader`, carrying a TC for `tc_view` signed
    /// by the first quorum, under the engine's signing profile.
    fn am33_new_view(
        engine: &ConsensusEngine,
        view: ViewNumber,
        tc_view: ViewNumber,
        leader: u32,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
    ) -> ConsensusEvent {
        use crate::protocol::quorum::TimeoutCollector;
        let profile = engine.signing_profile;
        let message = profile.timeout_message(tc_view);
        let mut collector = TimeoutCollector::new(tc_view, vs.len());
        for i in 0..vs.quorum_size() as u32 {
            collector
                .add_verified_timeout(
                    i,
                    profile.sign(&sks[i as usize], &message),
                    QuorumCertificate::genesis(),
                )
                .unwrap();
        }
        let timeout_cert = collector.build_tc_with_profile(vs, profile).unwrap();
        ConsensusEvent::Message(ConsensusMessage::NewView(
            n42_primitives::consensus::NewView {
                view,
                timeout_cert,
                leader,
                signature: profile.sign(&sks[leader as usize], &profile.new_view_message(view)),
            },
        ))
    }

    /// The local timer fires in the current view, then the other validators'
    /// timeouts arrive until a TC forms and the engine leaves the view.
    fn am33_time_out_view(
        engine: &mut ConsensusEngine,
        sks: &[n42_primitives::BlsSecretKey],
        rx: &mut mpsc::Receiver<EngineOutput>,
    ) {
        let view = engine.current_view();
        engine.on_timeout().expect("own timeout");
        let me = engine.my_index;
        for sender in (0..sks.len() as u32).filter(|s| *s != me) {
            if engine.current_view() != view {
                break;
            }
            let event = am33_timeout_message(engine, view, sender, sks);
            engine.process_event(event).expect("timeout");
            while rx.try_recv().is_ok() {}
        }
        while rx.try_recv().is_ok() {}
        assert_ne!(
            engine.current_view(),
            view,
            "a TC must form for view {view}"
        );
    }

    /// A Decide (commit QC) for the current view.
    fn am33_decide_view(
        engine: &mut ConsensusEngine,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
        rx: &mut mpsc::Receiver<EngineOutput>,
    ) {
        let view = engine.current_view();
        let block_hash = B256::from(alloy_primitives::U256::from(view).to_be_bytes::<32>());
        let commit_qc = am33_qc(engine, view, block_hash, true, sks, vs);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                view,
                block_hash,
                commit_qc,
                validator_changes_hash: B256::ZERO,
            })))
            .expect("decide");
        while rx.try_recv().is_ok() {}
        assert!(engine.current_view() > view, "a Decide leaves view {view}");
    }

    fn am33_ms(duration: std::time::Duration) -> u64 {
        duration.as_millis() as u64
    }

    /// gov5's AM33 vector (`testdata/profile1/gov5/AM33/timeout_backoff.json`,
    /// all 29 runs) replayed on one Profile-1 engine that is none of the
    /// silent leaders: the silent views end in a TC formed from the other
    /// validators' timeouts, the live view in a Decide. On entering each view
    /// the engine holds the step's leader and `c`, and its timer is armed at
    /// the step's timeout; the TC views' timers sum to `gapMs`. The same runs
    /// on an engine of another line (no Profile 1) keep the pre-AM33 rule
    /// (`previousRuleGapMs`).
    #[test]
    fn am33_vector_runs_on_engine() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/profile1/gov5/AM33/timeout_backoff.json");
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).expect("AM33 vector")).expect("json");
        let num = |x: &serde_json::Value| x.as_u64().expect("number");
        let runs = v["runs"].as_array().expect("runs");
        assert_eq!(runs.len(), 29);
        for run in runs {
            let id = run["id"].as_str().expect("id");
            let n = num(&run["n"]) as usize;
            let dead: Vec<u64> = run["deadLeaders"]
                .as_array()
                .expect("dead")
                .iter()
                .map(num)
                .collect();
            let observer = (0..n as u64).find(|i| !dead.contains(i)).expect("observer") as u32;
            for profile1 in [true, false] {
                let rule = if profile1 { "AM33" } else { "previous" };
                let (mut engine, sks, vs, mut rx) = am33_engine(
                    n,
                    observer,
                    (num(&run["baseTimeoutMs"]), num(&run["maxTimeoutMs"])),
                    num(&run["epochLength"]),
                    num(&run["tenure"]),
                    profile1,
                );
                let start = num(&run["startView"]);
                if start > engine.current_view() {
                    engine.advance_to_view(start).expect("start view");
                }
                while rx.try_recv().is_ok() {}
                let group = if profile1 {
                    Pacemaker::backoff_group_size(n)
                } else {
                    1
                };
                let mut gap = 0;
                for (i, step) in run["steps"].as_array().expect("steps").iter().enumerate() {
                    let what = format!("{id} ({rule}) step {i}");
                    assert_eq!(engine.current_view(), num(&step["view"]), "{what}: view");
                    assert_eq!(
                        u64::from(engine.current_leader_index()),
                        num(&step["leader"]),
                        "{what}: leader"
                    );
                    assert_eq!(engine.pacemaker().backoff_group(), group, "{what}: g");
                    let armed = am33_ms(engine.pacemaker().armed_timeout());
                    if profile1 {
                        assert_eq!(
                            u64::from(engine.consecutive_timeouts()),
                            num(&step["c"]),
                            "{what}: c on entry"
                        );
                        assert_eq!(armed, num(&step["timeoutMs"]), "{what}: timer");
                    }
                    if step["event"] == "TC" {
                        gap += armed;
                        am33_time_out_view(&mut engine, &sks, &mut rx);
                    } else {
                        assert_eq!(step["event"], "QC", "{what}");
                        am33_decide_view(&mut engine, &sks, &vs, &mut rx);
                        assert_eq!(
                            engine.consecutive_timeouts(),
                            0,
                            "{what}: a commit resets c"
                        );
                        assert_eq!(
                            am33_ms(engine.pacemaker().armed_timeout()),
                            num(&run["baseTimeoutMs"]),
                            "{what}: the view after the commit starts at base"
                        );
                    }
                    assert_eq!(
                        engine.current_view(),
                        num(&step["nextView"]),
                        "{what}: next view"
                    );
                }
                let expected = if profile1 {
                    &run["gapMs"]
                } else {
                    &run["previousRuleGapMs"]
                };
                assert_eq!(gap, num(expected), "{id} ({rule}): gap");
            }
        }
    }

    /// AM33: a TC never resets `c`, a TC carried in a NewView included (the
    /// counterpart of gov5's SyncInfo TC, whose reset gov5 dropped); and a
    /// view entered on someone else's TC, without a local timeout, does not
    /// count. n = 7: g = 3.
    #[test]
    fn am33_a_tc_in_a_new_view_keeps_the_timeout_count() {
        let base = 6000;
        let (mut engine, sks, vs, mut rx) = am33_engine(7, 6, (base, 30_000), 0, 1, true);
        engine.on_timeout().expect("own timeout at view 1");
        engine.on_timeout().expect("a repeat is not a new timeout");
        while rx.try_recv().is_ok() {}
        assert_eq!(engine.consecutive_timeouts(), 1);

        let new_view = am33_new_view(&engine, 2, 1, 2, &sks, &vs);
        engine.process_event(new_view).expect("NewView for view 2");
        assert_eq!(engine.current_view(), 2);
        assert_eq!(
            engine.consecutive_timeouts(),
            1,
            "a NewView's TC never resets c"
        );
        assert_eq!(engine.pacemaker().backoff_group(), 3);
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), base);

        // View 2 ends on the fleet's TC before this node's timer fires.
        let new_view = am33_new_view(&engine, 3, 2, 3, &sks, &vs);
        engine.process_event(new_view).expect("NewView for view 3");
        assert_eq!(engine.current_view(), 3);
        assert_eq!(
            engine.consecutive_timeouts(),
            1,
            "only local timeouts count"
        );

        am33_time_out_view(&mut engine, &sks, &mut rx);
        am33_time_out_view(&mut engine, &sks, &mut rx);
        assert_eq!(engine.current_view(), 5);
        assert_eq!(engine.consecutive_timeouts(), 3);
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 2 * base);
    }

    /// AM33: a QC-based view jump resets `c`, and the next view starts at base.
    /// n = 4: g = 2.
    #[test]
    fn am33_a_qc_view_jump_resets_the_backoff() {
        let base = 1000;
        let (mut engine, sks, vs, mut rx) = am33_engine(4, 0, (base, 60_000), 0, 1, true);
        // Views 1..3: leaders 1, 2, 3 are absent.
        for _ in 0..3 {
            am33_time_out_view(&mut engine, &sks, &mut rx);
        }
        assert_eq!(engine.current_view(), 4);
        assert_eq!(engine.consecutive_timeouts(), 3);
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 2 * base);

        let far_view = 100u64;
        let block_hash = B256::repeat_byte(0xDD);
        let justify_qc = am33_qc(&engine, 99, B256::repeat_byte(0xDE), false, &sks, &vs);
        let msg = engine
            .signing_profile
            .proposal_message(far_view, block_hash, &None);
        let leader = engine.leader_index_for_view(far_view);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                n42_primitives::consensus::Proposal {
                    view: far_view,
                    block_hash,
                    justify_qc,
                    proposer: leader,
                    signature: engine.signing_profile.sign(&sks[leader as usize], &msg),
                    prepare_qc: None,
                    tx_root_hash: None,
                    validator_changes: None,
                },
            )))
            .expect("QC view jump");
        assert_eq!(engine.current_view(), far_view);
        assert_eq!(engine.consecutive_timeouts(), 0);
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), base);
    }

    /// The other lines (no Profile 1) keep the pre-AM33 rule: group 1, one
    /// doubling per timeout.
    #[test]
    fn am33_other_lines_keep_one_doubling_per_timeout() {
        let base = 1000;
        let (mut engine, sks, _, mut rx) = am33_engine(7, 0, (base, 60_000), 0, 1, false);
        for expected in [2 * base, 4 * base, 8 * base] {
            am33_time_out_view(&mut engine, &sks, &mut rx);
            assert_eq!(engine.pacemaker().backoff_group(), 1);
            assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), expected);
        }
    }

    /// Profile 1 arms the genesis `baseTimeoutMs` whatever the observed
    /// commit latency (no adaptive base); the other lines keep adapting.
    #[test]
    fn profile1_pins_the_genesis_base_timeout() {
        let (base, max) = (12_000, 60_000);
        for profile1 in [true, false] {
            let (mut engine, sks, _, mut rx) = am33_engine(4, 0, (base, max), 0, 1, profile1);
            assert_eq!(engine.pacemaker().base_pinned(), profile1);
            // Twenty commits at an 8 s slot: the adaptive base would be 16 s.
            for _ in 0..20 {
                engine.observe_commit_latency(std::time::Duration::from_millis(8000));
            }
            let first = if profile1 { base } else { 16_000 };
            engine.arm_view_timer(engine.current_view());
            assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), first);
            // One local timeout: g = 2 on Profile 1 (n = 4), g = 1 elsewhere.
            am33_time_out_view(&mut engine, &sks, &mut rx);
            let backed_off = if profile1 { base } else { 2 * 16_000 };
            assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), backed_off);
            am33_time_out_view(&mut engine, &sks, &mut rx);
            let backed_off = if profile1 { 2 * base } else { max };
            assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), backed_off);
        }
    }

    /// Chain 94's genesis timers: I = 8000, base 6000, max 30000.
    const CHAIN94_TIMERS: (u64, u64, u64) = (8000, 6000, 30_000);

    /// The pacemaker `(base, max)` a Profile-1 node runs for chain 94: the
    /// derivation the node applies to the genesis values.
    fn chain94_effective_timers() -> (u64, u64) {
        let (interval, base, max) = CHAIN94_TIMERS;
        n42_chainspec::profile1::profile1_effective_timeouts(interval, base, max)
    }

    /// Chain 94 (n = 4, g = 2) under the AM46 timers 6000/30000:
    /// timeout(c) for c = 0..8 is 6, 6, 12, 12, 24, 24, 30, 30, 30 s when a
    /// view is entered with `c`. The first timer after a restart that
    /// recovered `c` is the base (6 s) for every `c`; `c` is kept.
    #[test]
    fn profile1_derived_timers_by_c_and_after_restart() {
        let (base, max) = chain94_effective_timers();
        assert_eq!((base, max), (6_000, 30_000));
        let expected_s = [6u64, 6, 12, 12, 24, 24, 30, 30, 30];

        let (mut live, _, _, _rx) = am33_engine(4, 0, (base, max), 0, 8, true);
        live.arm_view_timer(live.current_view());
        assert_eq!(live.pacemaker().backoff_group(), 2);
        for (c, want) in expected_s.iter().enumerate() {
            assert_eq!(
                am33_ms(live.pacemaker().timeout_duration(c as u32)),
                want * 1000,
                "timeout({c})"
            );
        }

        for (c, want) in expected_s.iter().enumerate() {
            let (_, sks, vs, _rx0) = am33_engine(4, 0, (base, max), 0, 8, true);
            let (output_tx, _rx) = mpsc::channel(64);
            let mut restarted = ConsensusEngine::with_recovered_state(
                0,
                sks[0].clone(),
                EpochManager::new(vs),
                base,
                max,
                output_tx,
                5,
                QuorumCertificate::genesis(),
                QuorumCertificate::genesis(),
                c as u32,
                0,
            );
            enable_test_h2(&mut restarted);
            restarted.set_vote_rules(crate::VoteRules::PROFILE1);
            assert_eq!(restarted.consecutive_timeouts(), c as u32);
            restarted.enter_live_at_start(false).expect("start entry");
            assert_eq!(restarted.pacemaker().backoff_group(), 2);
            assert_eq!(
                am33_ms(restarted.pacemaker().armed_timeout()),
                base,
                "first timer after a restart with c = {c}"
            );
            assert_eq!(
                am33_ms(restarted.pacemaker().timeout_duration(c as u32)),
                want * 1000,
                "c still sizes later views"
            );
        }
    }

    /// Profile 1: the first timer after a restart is `base_eff` whatever
    /// the persisted `c` (0, 2, 5, 128 after the cap), on every arming the
    /// start goes through: the constructor, the journal restore and the
    /// AM42 start entry. `c` is kept, so the first expiry counts on top of
    /// it and the next view's timer is timeout(c + 1). The other lines keep
    /// timeout(c).
    #[test]
    fn restart_arms_the_base_timer_whatever_the_persisted_count() {
        let (base, max) = chain94_effective_timers();
        let base_d = std::time::Duration::from_millis(base);
        for c in [0u32, 2, 5, 1_000] {
            let kept = c.min(MAX_RECOVERED_CONSECUTIVE_TIMEOUTS);
            for profile1 in [true, false] {
                let (_, sks, vs, _rx0) = am33_engine(4, 0, (base, max), 0, 8, profile1);
                let (output_tx, _rx) = mpsc::channel(64);
                let view = 5;
                let mut engine = ConsensusEngine::with_recovered_state(
                    0,
                    sks[0].clone(),
                    EpochManager::new(vs),
                    base,
                    max,
                    output_tx,
                    view,
                    QuorumCertificate::genesis(),
                    QuorumCertificate::genesis(),
                    c,
                    0,
                );
                enable_test_h2(&mut engine);
                engine.set_vote_rules(if profile1 {
                    crate::VoteRules::PROFILE1
                } else {
                    crate::VoteRules::TODAY
                });
                let want = if profile1 {
                    base_d
                } else {
                    engine.pacemaker().timeout_duration(kept)
                };

                assert!(!engine.restore_timeout_count(Some(view - 1), None));
                assert_eq!(engine.consecutive_timeouts(), kept);
                assert_eq!(
                    engine.pacemaker().armed_timeout(),
                    want,
                    "restore, c = {c}, p1 = {profile1}"
                );

                engine.enter_live_at_start(false).expect("start entry");
                assert_eq!(engine.consecutive_timeouts(), kept, "c is kept");
                assert_eq!(
                    engine.pacemaker().armed_timeout(),
                    want,
                    "start entry, c = {c}, p1 = {profile1}"
                );

                if profile1 {
                    // The start entry announced Timeout(v) without counting
                    // an expiry; the base timer's expiry re-sends it every
                    // base, and the next view backs off from c + 1.
                    engine.on_timeout().expect("first expiry");
                    assert_eq!(engine.pacemaker().armed_timeout(), base_d);
                    engine.arm_view_timer(view + 1);
                    assert_eq!(
                        engine.pacemaker().armed_timeout(),
                        engine
                            .pacemaker()
                            .timeout_duration(engine.consecutive_timeouts()),
                    );
                    assert!(engine.consecutive_timeouts() >= kept);
                }
            }
        }
    }

    /// One leader tenure (T = 8, n = 4) on chain 94's slot grid (G = 0,
    /// I = 8000), driven on a virtual clock: each view's block is proposed
    /// at its 8 s slot and commits `d` ms later (up to 3 s of jitter); the
    /// next view is entered at that commit, and the view times out if its
    /// commit lands at or after its deadline: `entry + max(armed timer,
    /// anchor delay + margin)`. With `anchored` the engine runs the AM46a anchor (the block of
    /// view `v` is stamped at its slot start); without it every view timer
    /// counts from entry (AM45).
    ///
    /// Returns the views that committed and the view whose timer fired first
    /// (if any). The tenure starts on a TC 2 s before its first slot.
    fn run_slot_paced_tenure(
        base: u64,
        max: u64,
        anchored: bool,
    ) -> (Vec<ViewNumber>, Option<ViewNumber>) {
        use std::sync::atomic::{AtomicU64, Ordering};
        let (interval, _, _) = CHAIN94_TIMERS;
        let tenure = 8u64;
        let first_slot: u64 = 96_000;
        let (mut engine, sks, vs, mut rx) = am33_engine(4, 0, (base, max), 0, tenure, true);
        let clock = Arc::new(AtomicU64::new(first_slot - 2000));
        if anchored {
            let now = clock.clone();
            engine.set_view_timer_anchor(super::super::view_timer_anchor::ViewTimerAnchor::new(
                0,
                interval,
                // `am33_decide_view` certifies the block `B256(view)`, proposed
                // at the view's slot start.
                Arc::new(move |hash: &B256| {
                    let view = u64::try_from(alloy_primitives::U256::from_be_bytes(hash.0)).ok()?;
                    let slot_ms = first_slot + interval * view.checked_sub(tenure)?;
                    Some(slot_ms / 1000)
                }),
                Arc::new(move || now.load(Ordering::SeqCst)),
            ));
        }
        // Views 8..15: leader 1's tenure; this node (0) follows.
        engine.advance_to_view(tenure).expect("tenure start");
        while rx.try_recv().is_ok() {}
        let leader = engine.current_leader_index();
        assert_eq!(leader, 1);

        // The commit delay of each view's block after its slot start (build
        // + two rounds + execution, jittered by up to 3 s).
        let delays: [u64; 8] = [500, 3000, 200, 2900, 1000, 3000, 100, 2500];
        let mut entered_at = first_slot - 2000;
        let mut committed = Vec::new();
        for (k, delay) in delays.iter().enumerate() {
            let view = engine.current_view();
            assert_eq!(view, tenure + k as u64);
            assert_eq!(
                engine.current_leader_index(),
                leader,
                "view {view}: same tenure"
            );
            assert_eq!(engine.consecutive_timeouts(), 0);
            let deadline = entered_at + am33_ms(engine.pacemaker().armed_deadline_delay());
            // The proposal waits for the view's slot (A17), then commits.
            let slot_start = first_slot + interval * k as u64;
            let commit_at = slot_start + delay;
            assert!(slot_start >= entered_at, "view {view}: a slot per view");
            if commit_at >= deadline {
                return (committed, Some(view));
            }
            clock.store(commit_at, Ordering::SeqCst);
            am33_decide_view(&mut engine, &sks, &vs, &mut rx);
            committed.push(view);
            entered_at = commit_at;
        }
        assert_eq!(engine.current_view(), 2 * tenure, "the next tenure");
        (committed, None)
    }

    /// AM46a: the anchored timers (6000/30000 at I = 8000, a margin of 4 s
    /// after the view's slot) commit all 8 views of a slot-paced tenure with
    /// no timeout. Mutation checks: the same base counted from entry (no
    /// anchor) times out the second view of the tenure, which waits about
    /// 8 s − d for its slot; AM45's lifted base (12000/60000) from entry
    /// covered it.
    #[test]
    fn profile1_slot_paced_tenure_commits_every_view_under_the_anchored_timers() {
        let (base, max) = chain94_effective_timers();
        let (committed, timed_out) = run_slot_paced_tenure(base, max, true);
        assert_eq!(timed_out, None, "no view times out");
        assert_eq!(committed, (8..16).collect::<Vec<_>>());

        let (committed, timed_out) = run_slot_paced_tenure(base, max, false);
        assert_eq!(
            committed,
            vec![8],
            "only the view entered by the TC commits"
        );
        assert_eq!(
            timed_out,
            Some(9),
            "the second view of the tenure times out"
        );

        let (committed, timed_out) = run_slot_paced_tenure(12_000, 60_000, false);
        assert_eq!((committed.len(), timed_out), (8, None), "AM45 from entry");
    }

    /// n42-rs's AM46 vector with the AM46a values
    /// (`testdata/profile1/rs/AM46/vectors.json`, a byte-exact copy of
    /// n42-rs 8e6616f2e, which carries AM46a's values only), checked by
    /// SHA-256.
    fn am46_vector() -> serde_json::Value {
        use sha2::Digest;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/profile1/rs/AM46/vectors.json");
        let raw = std::fs::read(path).expect("AM46 vector");
        assert_eq!(
            hex::encode(sha2::Sha256::digest(&raw)),
            "fd01b8b19d32e3330998273a36e96b36b25285fbc71899c49641c5da58fe1958",
            "AM46 is not n42-rs's byte-exact copy"
        );
        serde_json::from_slice(&raw).expect("json")
    }

    fn am46_u64(value: &serde_json::Value) -> u64 {
        value.as_u64().expect("a u64")
    }

    /// An AM46 engine on the vector's constants (n = 4, base 6000, max
    /// 30000), the grid `(G, I)`, a wall clock the test sets, and every
    /// non-zero block hash stamped `parent_time` (`None`: no header held).
    fn am46_engine(
        interval: u64,
        parent_time: Option<u64>,
        clock: Arc<std::sync::atomic::AtomicU64>,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        let v = am46_vector();
        let k = &v["constants"];
        let (g, base, max) = (
            am46_u64(&k["genesisTime"]),
            am46_u64(&k["baseTimeoutMs"]),
            am46_u64(&k["maxTimeoutMs"]),
        );
        let n = am46_u64(&k["n"]) as usize;
        am46_engine_n(n, (g, base, max), interval, parent_time, clock)
    }

    /// [`am46_engine`] with `n` members (the vector's constants otherwise).
    fn am46_engine_n(
        n: usize,
        (g, base, max): (u64, u64, u64),
        interval: u64,
        parent_time: Option<u64>,
        clock: Arc<std::sync::atomic::AtomicU64>,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        let (base, max) = n42_chainspec::profile1::profile1_effective_timeouts(interval, base, max);
        let (mut engine, sks, vs, rx) = am33_engine(n, 0, (base, max), 0, 1, true);
        engine.set_view_timer_anchor(super::super::view_timer_anchor::ViewTimerAnchor::new(
            g,
            interval,
            Arc::new(move |_: &B256| parent_time),
            Arc::new(move || clock.load(std::sync::atomic::Ordering::SeqCst)),
        ));
        (engine, sks, vs, rx)
    }

    /// The absolute deadline of the last arm made at `armed_at` (unix ms).
    fn am46_deadline(engine: &ConsensusEngine, armed_at: u64) -> u64 {
        armed_at + am33_ms(engine.pacemaker().armed_deadline_delay())
    }

    /// [`am33_time_out_view`] after a commit: the other members' Timeouts
    /// carry the highQC this engine holds (a genesis highQC is refused once
    /// the lock has advanced).
    fn am46a_time_out_view(
        engine: &mut ConsensusEngine,
        sks: &[n42_primitives::BlsSecretKey],
        rx: &mut mpsc::Receiver<EngineOutput>,
    ) {
        let view = engine.current_view();
        engine.on_timeout().expect("own timeout");
        let me = engine.my_index;
        for sender in (0..sks.len() as u32).filter(|s| *s != me) {
            if engine.current_view() != view {
                break;
            }
            let ConsensusEvent::Message(ConsensusMessage::Timeout(mut timeout)) =
                am33_timeout_message(engine, view, sender, sks)
            else {
                unreachable!("a Timeout");
            };
            timeout.high_qc = engine.round_state.locked_qc().clone();
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
                .expect("timeout");
            while rx.try_recv().is_ok() {}
        }
        while rx.try_recv().is_ok() {}
        assert_ne!(
            engine.current_view(),
            view,
            "a TC must form for view {view}"
        );
    }

    /// Which side of AM46a's `max` gives the last arm's deadline, as the
    /// vector's `term` names it.
    fn am46a_term(engine: &ConsensusEngine) -> &'static str {
        let pm = engine.pacemaker();
        match pm
            .armed_timeout()
            .cmp(&(pm.armed_anchor_delay() + pm.armed_margin()))
        {
            std::cmp::Ordering::Greater => "entry+timeout",
            std::cmp::Ordering::Less => "anchor+margin",
            std::cmp::Ordering::Equal => "tie",
        }
    }

    /// AM46 `anchorRows` through the engine: the view is entered at
    /// `entryMs` by a QC (c = 0, a Decide on a block stamped P) or by a TC
    /// (c > 0, after c - 1 earlier TCs), and the armed deadline is AM46a's
    /// `am46aDeadlineMs` (margin `am46aMarginMs`, winning side `am46aTerm`),
    /// never later than AM46's `anchor + timeout(c)`. P = 0 means the header
    /// is not held. Row 17 (view 1 on
    /// a fresh genesis, P = G; ruling M1) is the start's arm at `entryMs`,
    /// kept through the leader's start-up re-check.
    #[test]
    fn am46_vector_anchor_rows_through_view_entry() {
        use std::sync::atomic::Ordering;
        let v = am46_vector();
        let rows = v["anchorRows"].as_array().expect("anchorRows");
        assert_eq!(rows.len(), 17);
        let mut failed = Vec::new();
        for row in rows {
            let name = row["name"].as_str().expect("name");
            let interval = am46_u64(&row["blockIntervalMs"]);
            let parent = am46_u64(&row["parentTime"]);
            let entry = am46_u64(&row["entryMs"]);
            let c = am46_u64(&row["c"]) as u32;
            let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let (mut engine, sks, vs, mut rx) =
                am46_engine(interval, (parent != 0).then_some(parent), clock.clone());
            if name.starts_with("view-1-fresh-genesis") {
                assert_eq!(engine.current_view(), 1, "{name}");
                clock.store(entry, Ordering::SeqCst);
                engine.restore_timeout_count(None, None);
                clock.store(entry + 1_000, Ordering::SeqCst);
                engine.rearm_startup_recheck_timer(1);
            } else if c == 0 {
                clock.store(entry, Ordering::SeqCst);
                am33_decide_view(&mut engine, &sks, &vs, &mut rx);
            } else {
                for _ in 1..c {
                    am33_time_out_view(&mut engine, &sks, &mut rx);
                }
                clock.store(entry, Ordering::SeqCst);
                am33_time_out_view(&mut engine, &sks, &mut rx);
            }
            assert_eq!(engine.consecutive_timeouts(), c, "{name}");
            let got = am46_deadline(&engine, entry);
            let want = am46_u64(&row["am46aDeadlineMs"]);
            let pass = got == want
                && am33_ms(engine.pacemaker().armed_timeout()) == am46_u64(&row["timeoutMs"])
                && am33_ms(engine.pacemaker().armed_margin()) == am46_u64(&row["am46aMarginMs"])
                && entry + am33_ms(engine.pacemaker().armed_anchor_delay())
                    == am46_u64(&row["anchorMs"])
                && am46a_term(&engine) == row["am46aTerm"].as_str().expect("term")
                && got <= am46_u64(&row["anchorMs"]) + am46_u64(&row["timeoutMs"]);
            println!(
                "{} anchorRows {name}: deadline {got}, vector {want}",
                if pass { "PASS" } else { "FAIL" }
            );
            if !pass {
                failed.push(name.to_owned());
            }
        }
        assert!(failed.is_empty(), "failed: {failed:?}");
    }

    /// AM46a `am46a.restart` (15) through the real restart path: an engine
    /// recovered from a snapshot (`with_recovered_state`) whose highQC
    /// certifies a block, the anchor installed, then
    /// `restore_timeout_count`, which makes the restart arm. The arm at
    /// `restartMs` is `max(now + base_eff, anchor + m(0))` whatever the
    /// count `c`, read from the header of the highQC's block; `c` is kept,
    /// both when it comes from the snapshot and when the timeout-count
    /// journal supplies it.
    #[test]
    fn am46a_vector_restart_rows_through_recovery() {
        let v = am46_vector();
        let g = am46_u64(&v["constants"]["genesisTime"]);
        let rows = v["am46a"]["restart"].as_array().expect("am46a restart");
        assert_eq!(rows.len(), 15);
        for row in rows {
            let interval = am46_u64(&row["blockIntervalMs"]);
            let parent = am46_u64(&row["parentTime"]);
            let restart = am46_u64(&row["restartMs"]);
            let (base, max) = n42_chainspec::profile1::profile1_effective_timeouts(
                interval,
                am46_u64(&row["baseTimeoutMs"]),
                am46_u64(&row["baseTimeoutMs"]) * 5,
            );
            // The snapshot of a member that committed one block: a lock on
            // a real block and the view after it.
            let (locked_qc, committed_qc, view, sks, vs) = {
                let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let (mut donor, sks, vs, mut rx) =
                    am46_engine_n(7, (g, base, max), interval, Some(parent), clock);
                am33_decide_view(&mut donor, &sks, &vs, &mut rx);
                (
                    donor.locked_qc().clone(),
                    donor.last_committed_qc().clone(),
                    donor.current_view(),
                    sks,
                    vs,
                )
            };
            assert_ne!(locked_qc.block_hash, B256::ZERO, "a non-genesis highQC");
            for (c, from_journal) in [
                (0u32, false),
                (1, false),
                (4, false),
                (9, false),
                (1, true),
                (4, true),
                (9, true),
            ] {
                let label = format!(
                    "{} {} c={c} journal={from_journal}",
                    row["shape"], row["entry"]
                );
                let (output_tx, _rx) = mpsc::channel(64);
                let mut engine = ConsensusEngine::with_recovered_state(
                    0,
                    sks[0].clone(),
                    EpochManager::new(vs.clone()),
                    base,
                    max,
                    output_tx,
                    view,
                    locked_qc.clone(),
                    committed_qc.clone(),
                    if from_journal { 0 } else { c },
                    0,
                );
                enable_test_h2(&mut engine);
                engine.set_vote_rules(crate::VoteRules::PROFILE1);
                let asked: Arc<std::sync::Mutex<Vec<B256>>> = Default::default();
                let a = asked.clone();
                let held = locked_qc.block_hash;
                engine.set_view_timer_anchor(
                    super::super::view_timer_anchor::ViewTimerAnchor::new(
                        g,
                        interval,
                        Arc::new(move |hash: &B256| {
                            a.lock().expect("asked").push(*hash);
                            (*hash == held).then_some(parent)
                        }),
                        Arc::new(move || restart),
                    ),
                );
                let used =
                    engine.restore_timeout_count(Some(view - 1), from_journal.then_some((view, c)));
                assert_eq!(used, from_journal, "{label}: journal");
                assert_eq!(engine.current_view(), view, "{label}: view");
                assert_eq!(engine.consecutive_timeouts(), c, "{label}: c kept");
                if interval > 0 {
                    assert_eq!(
                        asked.lock().expect("asked").last(),
                        Some(&held),
                        "{label}: the highQC block's header is read"
                    );
                }
                let pm = engine.pacemaker();
                assert_eq!(
                    am46_deadline(&engine, restart),
                    am46_u64(&row["deadlineMs"]),
                    "{label}"
                );
                assert_eq!(
                    am33_ms(pm.armed_margin()),
                    am46_u64(&row["marginMs"]),
                    "{label}: m(0)"
                );
                assert_eq!(
                    restart + am33_ms(pm.armed_anchor_delay()),
                    am46_u64(&row["anchorMs"]),
                    "{label}: anchor"
                );
                assert_eq!(am33_ms(pm.armed_timeout()), base, "{label}: base_eff");
            }
        }
    }

    /// n42-52 ruling on AM46: entering view v by a QC after this member
    /// already sent Timeout(v) (its journalled Timeout view is at or above
    /// v) arms `now + base_eff`, unanchored, whatever `c`, and leaves `c`
    /// unchanged; the view above the journalled one is anchored again.
    #[test]
    fn am46_qc_entry_into_a_view_already_timed_out_in_arms_the_base_unanchored() {
        use std::sync::atomic::Ordering;
        let now = 1_700_000_801_500u64;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (mut engine, sks, vs, mut rx) = am46_engine(8000, Some(1_700_000_800), clock.clone());
        // The journal holds Timeout(2) (a stale restart below it).
        assert_eq!(engine.current_view(), 1);
        engine.set_timeout_floor(2);
        clock.store(now, Ordering::SeqCst);
        am33_decide_view(&mut engine, &sks, &vs, &mut rx);
        assert_eq!(engine.current_view(), 2);
        assert_eq!(
            engine.pacemaker().armed_anchor_delay(),
            std::time::Duration::ZERO
        );
        assert_eq!(am46_deadline(&engine, now), now + 6000);

        // Control: the view above the journalled Timeout is anchored, at the
        // next slot start (1700000808000) + m(0) = 4 s (AM46a; entry + 6 s
        // is earlier).
        am33_decide_view(&mut engine, &sks, &vs, &mut rx);
        assert_eq!(engine.current_view(), 3);
        assert_eq!(am46_deadline(&engine, now), 1_700_000_812_000);
    }

    /// The same by a TC with c > 0: entering a view this member already
    /// sent a Timeout in arms `now + base_eff` (not timeout(c), not the
    /// anchor), and the entry leaves `c` unchanged.
    #[test]
    fn am46_tc_entry_into_a_view_already_timed_out_in_keeps_c() {
        use std::sync::atomic::Ordering;
        let now = 1_700_000_801_500u64;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (mut engine, sks, _vs, mut rx) = am46_engine(8000, Some(1_700_000_800), clock.clone());
        am33_time_out_view(&mut engine, &sks, &mut rx);
        am33_time_out_view(&mut engine, &sks, &mut rx);
        assert_eq!(engine.consecutive_timeouts(), 2);
        let view = engine.current_view();
        let after_tc = engine.view_after_tc(view);
        // This member's own expiry in `view` counts (c = 3), and its
        // journal already holds Timeout(after_tc).
        engine.on_timeout().expect("own timeout");
        assert_eq!(engine.consecutive_timeouts(), 3);
        engine.set_timeout_floor(after_tc);
        clock.store(now, Ordering::SeqCst);
        for sender in 1..4u32 {
            if engine.current_view() != view {
                break;
            }
            let event = am33_timeout_message(&engine, view, sender, &sks);
            engine.process_event(event).expect("timeout");
        }
        while rx.try_recv().is_ok() {}
        assert_eq!(engine.current_view(), after_tc);
        assert_eq!(engine.consecutive_timeouts(), 3, "c unchanged by the entry");
        assert_eq!(
            engine.pacemaker().armed_anchor_delay(),
            std::time::Duration::ZERO
        );
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 6000);
        assert_eq!(am46_deadline(&engine, now), now + 6000);
    }

    /// n42-52 ruling M1 on AM46: view 1 on a fresh genesis is anchored by
    /// the same rule as every view, with P = G (sP = 0). The start arms
    /// `max(now + base_eff, anchor + m(0))` (AM46a); the leader's start-up re-check and warmup leave
    /// that deadline alone (off Profile 1 they restart and extend it).
    #[test]
    fn am46_view1_on_a_fresh_genesis_is_anchored() {
        use std::sync::atomic::Ordering;
        let g = am46_u64(&am46_vector()["constants"]["genesisTime"]);
        // Entry 3.5 s after genesis: s = max(0 + 1, ceil((3500 + 1000) /
        // 8000)) = 1, anchor = G + 8 s, deadline = max(G + 9.5 s, G + 8 s +
        // 4 s) = G + 12 s (AM46: G + 14 s).
        let entry = g * 1000 + 3_500;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(entry));
        let (mut engine, _sks, _vs, _rx) = am46_engine(8000, Some(g), clock.clone());
        assert_eq!(engine.current_view(), 1);
        assert!(!engine.restore_timeout_count(None, None), "fresh start");
        assert_eq!(am46_deadline(&engine, entry), g * 1000 + 12_000);
        let armed = (
            engine.pacemaker().armed_anchor_delay(),
            engine.pacemaker().armed_timeout(),
            engine.pacemaker().armed_deadline_delay(),
        );
        let remaining = engine.pacemaker().remaining();
        // The leader's quorum re-check 2 s later and its warmup keep it.
        clock.store(entry + 2_000, Ordering::SeqCst);
        engine.rearm_startup_recheck_timer(1);
        engine.extend_startup_warmup(std::time::Duration::from_millis(3_000));
        assert_eq!(
            (
                engine.pacemaker().armed_anchor_delay(),
                engine.pacemaker().armed_timeout(),
                engine.pacemaker().armed_deadline_delay(),
            ),
            armed
        );
        assert!(engine.pacemaker().remaining() <= remaining, "warmup not added");

        // Without the header (P = 0) the anchor is the same.
        let (mut engine, _sks, _vs, _rx) = am46_engine(8000, None, clock.clone());
        clock.store(entry, Ordering::SeqCst);
        engine.restore_timeout_count(None, None);
        assert_eq!(am46_deadline(&engine, entry), g * 1000 + 12_000);

        // Off Profile 1 the re-check restarts the base from now (after a
        // back-off arm it is the base again) and the warmup extends it.
        let (mut engine, _sks, _vs, _rx) = am33_engine(4, 0, (6000, 30000), 0, 1, false);
        engine.pacemaker.reset_for_view(1, 2);
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 24_000);
        engine.rearm_startup_recheck_timer(1);
        assert_eq!(
            engine.pacemaker().armed_anchor_delay(),
            std::time::Duration::ZERO
        );
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 6000);
        engine.extend_startup_warmup(std::time::Duration::from_millis(3_000));
        assert!(engine.pacemaker().remaining() > std::time::Duration::from_millis(8_000));
    }

    /// n42-52 ruling (gap 2) on AM46: entering view v through f+1 future
    /// Timeouts, where this member signs its own Timeout(v) on joining, arms
    /// `now + base_eff`, unanchored (the arm of a member that already sent
    /// Timeout(v)), not the anchored deadline.
    #[test]
    fn am46_f1_join_that_signs_a_timeout_arms_the_base_unanchored() {
        use std::sync::atomic::Ordering;
        let now = 1_700_000_801_500u64;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        // n = 7 (f = 2, quorum 5): with the join's own Timeout the view
        // holds 4 Timeouts, no TC.
        let (mut engine, sks, _vs, mut rx) = am33_engine(7, 0, (6000, 30000), 0, 1, true);
        let c = clock.clone();
        engine.set_view_timer_anchor(super::super::view_timer_anchor::ViewTimerAnchor::new(
            1_700_000_000,
            8000,
            Arc::new(|_: &B256| Some(1_700_000_800)),
            Arc::new(move || c.load(Ordering::SeqCst)),
        ));
        clock.store(now, Ordering::SeqCst);
        assert_eq!(engine.current_view(), 1);
        // f + 1 = 3 verified Timeouts for view 3 from the others.
        for sender in [1u32, 2, 3] {
            let event = am33_timeout_message(&engine, 3, sender, &sks);
            engine.process_event(event).expect("timeout");
        }
        while rx.try_recv().is_ok() {}
        assert_eq!(engine.current_view(), 3, "f+1 join");
        assert!(engine.round_state.timed_out_in(3), "signed Timeout(3)");
        assert_eq!(
            engine.pacemaker().armed_anchor_delay(),
            std::time::Duration::ZERO
        );
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 6000);
        assert_eq!(am46_deadline(&engine, now), now + 6000);
    }

    /// A vote log whose Timeout watermark write fails while `fail` is set.
    #[derive(Debug, Default)]
    struct FailingTimeoutLog {
        fail: std::sync::atomic::AtomicBool,
    }

    impl VoteLogWriter for FailingTimeoutLog {
        fn record_vote(&self, _view: u64) -> ConsensusResult<()> {
            Ok(())
        }

        fn record_commit_vote(&self, _view: u64) -> ConsensusResult<()> {
            Ok(())
        }

        fn record_timeout(&self, _view: u64) -> ConsensusResult<()> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ConsensusError::VoteLogFsync("injected".into()));
            }
            Ok(())
        }

        fn record_vote_floor(&self, _view: u64) -> ConsensusResult<()> {
            Ok(())
        }
    }

    /// A 7-member AM46 engine (I = 8 s, P = 1700000800) on a vote log whose
    /// Timeout write can fail.
    fn am46_failing_log_engine(
        clock: Arc<std::sync::atomic::AtomicU64>,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        mpsc::Receiver<EngineOutput>,
        Arc<FailingTimeoutLog>,
    ) {
        let (mut engine, sks, _vs, rx) = am33_engine(7, 0, (6000, 30000), 0, 1, true);
        engine.set_view_timer_anchor(super::super::view_timer_anchor::ViewTimerAnchor::new(
            1_700_000_000,
            8000,
            Arc::new(|_: &B256| Some(1_700_000_800)),
            Arc::new(move || clock.load(std::sync::atomic::Ordering::SeqCst)),
        ));
        let log = Arc::new(FailingTimeoutLog::default());
        engine.set_vote_log(log.clone());
        (engine, sks, rx, log)
    }

    /// [`am46_failing_log_engine`] after three views that ended in TCs: the
    /// current view was entered with c = 3, so its timer is `anchor +
    /// timeout(3)` = 12 s (n = 7, g = 3) and a `timeout(c)` arm can be told
    /// from the 6 s base.
    fn am46_failing_log_engine_backed_off(
        clock: Arc<std::sync::atomic::AtomicU64>,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        mpsc::Receiver<EngineOutput>,
        Arc<FailingTimeoutLog>,
    ) {
        let (mut engine, sks, mut rx, log) = am46_failing_log_engine(clock);
        for _ in 0..3 {
            am33_time_out_view(&mut engine, &sks, &mut rx);
        }
        assert_eq!(engine.consecutive_timeouts(), 3);
        // The TC entry's anchored arm: P unknown (genesis lock), entry
        // G + 801.5 s, slot 101 at G + 808 s.
        assert_eq!(am33_ms(engine.pacemaker().armed_anchor_delay()), 6500);
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 12_000);
        (engine, sks, rx, log)
    }

    /// n42-52's refined ruling on AM46: the arm after a failed Timeout
    /// journal write is implementation-defined; n42-26 keeps `now +
    /// base_eff` and retries. Here the f+1 entry's join: nothing is signed,
    /// the base arm (not the entry's anchored one) stands, and the next
    /// expiry signs.
    #[test]
    fn am46_f1_entry_join_whose_journal_write_fails_arms_the_base_and_retries() {
        use std::sync::atomic::Ordering;
        let now = 1_700_000_801_500u64;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(now));
        let (mut engine, sks, mut rx, log) = am46_failing_log_engine_backed_off(clock);
        let target = engine.current_view() + 2;
        log.fail.store(true, Ordering::SeqCst);
        let mut results = Vec::new();
        for sender in [1u32, 2, 3] {
            let event = am33_timeout_message(&engine, target, sender, &sks);
            results.push(engine.process_event(event));
        }
        assert!(results[2].is_err(), "the join's journal write failed");
        assert_eq!(engine.current_view(), target, "f+1 entry");
        assert_eq!(am33_timeouts_sent(&mut rx, target), 0, "nothing signed");
        am46_assert_base_arm_then_retry(&mut engine, &mut rx, &log, target, now);
    }

    /// The same for a join in a view already entered (AM33(b)): f+1
    /// Timeouts for the current view, whose timer is anchored.
    #[test]
    fn am46_current_view_join_whose_journal_write_fails_arms_the_base_and_retries() {
        use std::sync::atomic::Ordering;
        let now = 1_700_000_801_500u64;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(now));
        let (mut engine, sks, mut rx, log) = am46_failing_log_engine_backed_off(clock);
        let view = engine.current_view();
        log.fail.store(true, Ordering::SeqCst);
        let mut results = Vec::new();
        for sender in [1u32, 2, 3] {
            let event = am33_timeout_message(&engine, view, sender, &sks);
            results.push(engine.process_event(event));
        }
        assert!(results[2].is_err(), "the join's journal write failed");
        assert_eq!(engine.current_view(), view);
        assert_eq!(am33_timeouts_sent(&mut rx, view), 0, "nothing signed");
        am46_assert_base_arm_then_retry(&mut engine, &mut rx, &log, view, now);
    }

    /// After a join whose Timeout write failed: the arm is `now + base_eff`,
    /// unanchored; with the log working again, the next expiry signs
    /// Timeout(`view`) and arms the base again.
    fn am46_assert_base_arm_then_retry(
        engine: &mut ConsensusEngine,
        rx: &mut mpsc::Receiver<EngineOutput>,
        log: &FailingTimeoutLog,
        view: ViewNumber,
        now: u64,
    ) {
        // The join counted (c = 4), so `timeout(c)` is 12 s here: the 6 s
        // below is the base, not the back-off.
        let backed_off = engine
            .pacemaker()
            .timeout_duration(engine.consecutive_timeouts());
        assert_eq!(
            am33_ms(backed_off),
            12_000,
            "timeout(c) differs from the base"
        );
        assert_eq!(
            engine.pacemaker().armed_anchor_delay(),
            std::time::Duration::ZERO,
            "unanchored after the failed write"
        );
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 6000);
        assert_eq!(am46_deadline(engine, now), now + 6000);
        log.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        // The retry arms the base again, from the retry's instant: the
        // deadline itself moves, not only the armed fields.
        std::thread::sleep(std::time::Duration::from_millis(150));
        let before = engine.pacemaker().remaining();
        engine.on_timeout().expect("retry");
        assert_eq!(am33_timeouts_sent(rx, view), 1, "the retry signs");
        assert_eq!(engine.current_view(), view, "four Timeouts, no TC");
        assert!(
            engine.pacemaker().remaining() > before + std::time::Duration::from_millis(75),
            "the retry re-armed the timer"
        );
        assert_eq!(
            engine.pacemaker().armed_anchor_delay(),
            std::time::Duration::ZERO
        );
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 6000);
        assert_eq!(am46_deadline(engine, now), now + 6000);
    }

    /// The ordinary timer expiry is unchanged: when its journal write fails
    /// the timer is still re-armed at the base from now, so the next expiry
    /// retries.
    #[test]
    fn am46_timer_expiry_whose_journal_write_fails_still_rearms_the_base() {
        use std::sync::atomic::Ordering;
        let now = 1_700_000_801_500u64;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(now));
        // The TC entry's anchored arm, at timeout(3) = 12 s.
        let (mut engine, _sks, mut rx, log) = am46_failing_log_engine_backed_off(clock);
        let view = engine.current_view();
        log.fail.store(true, Ordering::SeqCst);
        assert!(engine.on_timeout().is_err());
        assert_eq!(am33_timeouts_sent(&mut rx, view), 0);
        assert_eq!(engine.consecutive_timeouts(), 4, "the expiry counted");
        assert_eq!(
            am33_ms(engine.pacemaker().timeout_duration(4)),
            12_000,
            "timeout(c) differs from the base"
        );
        assert_eq!(
            engine.pacemaker().armed_anchor_delay(),
            std::time::Duration::ZERO
        );
        assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 6000);
        assert_eq!(am46_deadline(&engine, now), now + 6000);
    }

    /// A Timeout first signed by the repeat path (the view's first signing
    /// failed at the journal write) is counted in this member's own
    /// collector, once: with 2f Timeouts from others (n = 7: 4) the TC forms
    /// here. Before, only the first signing counted the own Timeout, so this
    /// member needed 2f + 1 Timeouts from others or a peer's TC.
    #[test]
    fn timeout_first_signed_by_a_repeat_counts_toward_the_tc() {
        use std::sync::atomic::Ordering;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_700_000_801_500));
        let own_held = |engine: &ConsensusEngine| {
            engine
                .timeout_collector
                .as_ref()
                .is_some_and(|collector| collector.holds(engine.my_index))
        };
        let count = |engine: &ConsensusEngine| {
            engine
                .timeout_collector
                .as_ref()
                .map_or(0, |collector| collector.timeout_count())
        };

        // The timer expiry's write fails, the retry signs, then the others.
        let (mut engine, sks, mut rx, log) = am46_failing_log_engine(clock.clone());
        log.fail.store(true, Ordering::SeqCst);
        assert!(engine.on_timeout().is_err());
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 0, "nothing signed");
        assert!(!own_held(&engine));
        log.fail.store(false, Ordering::SeqCst);
        engine.on_timeout().expect("retry");
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 1, "the retry signs");
        assert!(own_held(&engine), "the retry's Timeout is counted");
        assert_eq!(count(&engine), 1);
        // A later repeat re-sends and does not count again.
        engine.on_timeout().expect("repeat");
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 1, "re-sent");
        assert_eq!(count(&engine), 1, "counted once");
        for sender in [1u32, 2, 3] {
            let event = am33_timeout_message(&engine, 1, sender, &sks);
            engine.process_event(event).expect("timeout");
        }
        assert_eq!(engine.current_view(), 1, "own + 3 < quorum 5");
        let event = am33_timeout_message(&engine, 1, 4, &sks);
        engine.process_event(event).expect("timeout");
        assert_ne!(engine.current_view(), 1, "own + 2f others form the TC");

        // The others' Timeouts come first (the f+1 join's write fails): the
        // retry's own Timeout is the one that completes the quorum.
        let (mut engine, sks, mut rx, log) = am46_failing_log_engine(clock);
        log.fail.store(true, Ordering::SeqCst);
        let results: Vec<_> = [1u32, 2, 3, 4]
            .into_iter()
            .map(|sender| {
                let event = am33_timeout_message(&engine, 1, sender, &sks);
                engine.process_event(event)
            })
            .collect();
        assert!(results[2].is_err(), "the join's journal write failed");
        assert!(results[3].is_ok());
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 0, "nothing signed");
        assert_eq!((engine.current_view(), count(&engine)), (1, 4));
        log.fail.store(false, Ordering::SeqCst);
        engine.on_timeout().expect("retry");
        assert_ne!(engine.current_view(), 1, "the retry's Timeout forms the TC");
    }

    /// The AM42 announce in a view already timed out signs through the same
    /// retry: a Timeout it is the first to sign in the view (the timer
    /// expiry's signing failed) is counted in this member's own collector,
    /// once, so the TC forms here with 2f others without waiting for the
    /// next timer repeat (review of da3d0d16, L1).
    #[test]
    fn timeout_first_signed_by_an_announce_counts_toward_the_tc() {
        use std::sync::atomic::Ordering;
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_700_000_801_500));
        let own_held = |engine: &ConsensusEngine| {
            engine
                .timeout_collector
                .as_ref()
                .is_some_and(|collector| collector.holds(engine.my_index))
        };
        let count = |engine: &ConsensusEngine| {
            engine
                .timeout_collector
                .as_ref()
                .map_or(0, |collector| collector.timeout_count())
        };

        // The timer expiry's write fails, the announce signs, then the others.
        let (mut engine, sks, mut rx, log) = am46_failing_log_engine(clock.clone());
        log.fail.store(true, Ordering::SeqCst);
        assert!(engine.on_timeout().is_err());
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 0, "nothing signed");
        assert!(engine.announce_timeout().is_err(), "the write still fails");
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 0, "nothing signed");
        assert!(!own_held(&engine), "an unsigned Timeout is not counted");
        log.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            engine.announce_timeout().expect("announce"),
            crate::RejoinEntry::TimedOut
        );
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 1, "the announce signs");
        assert!(own_held(&engine), "the announce's Timeout is counted");
        assert_eq!(count(&engine), 1);
        // A further announce re-sends and does not count again.
        engine.announce_timeout().expect("announce again");
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 1, "re-sent");
        assert_eq!(count(&engine), 1, "counted once");
        for sender in [1u32, 2, 3] {
            let event = am33_timeout_message(&engine, 1, sender, &sks);
            engine.process_event(event).expect("timeout");
        }
        assert_eq!(engine.current_view(), 1, "own + 3 < quorum 5");
        let event = am33_timeout_message(&engine, 1, 4, &sks);
        engine.process_event(event).expect("timeout");
        assert_ne!(engine.current_view(), 1, "own + 2f others form the TC");

        // The others' Timeouts come first (the f+1 join's write fails): the
        // announce's own Timeout is the one that completes the quorum.
        let (mut engine, sks, mut rx, log) = am46_failing_log_engine(clock);
        log.fail.store(true, Ordering::SeqCst);
        for sender in [1u32, 2, 3, 4] {
            let event = am33_timeout_message(&engine, 1, sender, &sks);
            let _ = engine.process_event(event);
        }
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 0, "nothing signed");
        assert_eq!((engine.current_view(), count(&engine)), (1, 4));
        log.fail.store(false, Ordering::SeqCst);
        engine.announce_timeout().expect("announce");
        assert_ne!(
            engine.current_view(),
            1,
            "the announce's Timeout forms the TC"
        );
    }

    /// A timed-out view with no collector at all (the first signing never
    /// created one, or it was dropped): the repeat and the announce each
    /// create it and count the own Timeout (review of da3d0d16, N3).
    #[test]
    fn timeout_resent_with_no_collector_is_counted() {
        // Every signing line, not only Profile 1.
        for (announce, profile1) in [(false, true), (true, true), (false, false), (true, false)] {
            let (mut engine, _sks, _vs, mut rx) = am33_engine(7, 0, (6000, 30000), 0, 1, profile1);
            engine.on_timeout().expect("own timeout");
            assert_eq!(am33_timeouts_sent(&mut rx, 1), 1);
            assert_eq!(engine.round_state.phase(), Phase::TimedOut);
            engine.timeout_collector = None;
            if announce {
                engine.announce_timeout().expect("announce");
            } else {
                engine.on_timeout().expect("repeat");
            }
            assert_eq!(am33_timeouts_sent(&mut rx, 1), 1, "re-sent");
            let collector = engine.timeout_collector.as_ref().expect("collector");
            assert_eq!(
                collector.view(),
                1,
                "announce {announce}, profile1 {profile1}"
            );
            assert!(
                collector.holds(engine.my_index),
                "announce {announce}, profile1 {profile1}"
            );
            assert_eq!(
                collector.timeout_count(),
                1,
                "announce {announce}, profile1 {profile1}"
            );
            assert_eq!(engine.current_view(), 1);
        }
    }

    /// The Timeout repeat re-arms the timer itself (the deadline, read back
    /// with `remaining()`), not only the armed fields: without the re-arm the
    /// event loop would spin on a deadline in the past.
    #[test]
    fn profile1_timeout_repeat_rearms_the_deadline() {
        let (mut engine, _sks, _vs, mut rx) = am33_engine(4, 0, (6000, 30000), 0, 1, true);
        engine.on_timeout().expect("own timeout");
        assert_eq!(am33_timeouts_sent(&mut rx, 1), 1);
        for _ in 0..2 {
            std::thread::sleep(std::time::Duration::from_millis(150));
            let before = engine.pacemaker().remaining();
            assert!(before <= std::time::Duration::from_millis(6000 - 150));
            engine.on_timeout().expect("repeat");
            assert_eq!(am33_timeouts_sent(&mut rx, 1), 1, "re-sent");
            assert!(
                engine.pacemaker().remaining() > before + std::time::Duration::from_millis(75),
                "the repeat re-armed the timer"
            );
        }
    }

    /// AM46: the anchor reads P from the block the highQC certifies, not
    /// from another block's header. The header lookup here answers a
    /// different time per hash, and a time for any other hash that would
    /// move the anchor.
    #[test]
    fn am46_entry_anchor_reads_the_high_qc_blocks_header() {
        use std::sync::atomic::Ordering;
        let g = 1_700_000_000u64;
        let times: Arc<std::sync::Mutex<HashMap<B256, u64>>> = Default::default();
        let asked: Arc<std::sync::Mutex<Vec<B256>>> = Default::default();
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (mut engine, sks, vs, mut rx) = am33_engine(4, 0, (6000, 30000), 0, 1, true);
        let (t, a, c) = (times.clone(), asked.clone(), clock.clone());
        engine.set_view_timer_anchor(super::super::view_timer_anchor::ViewTimerAnchor::new(
            g,
            8000,
            Arc::new(move |hash: &B256| {
                a.lock().expect("asked").push(*hash);
                // Any hash the test did not stamp: one slot later than the
                // right block, which moves the anchor to the `entry + I` cap.
                Some(
                    t.lock()
                        .expect("times")
                        .get(hash)
                        .copied()
                        .unwrap_or(g + 900),
                )
            }),
            Arc::new(move || c.load(Ordering::SeqCst)),
        ));
        let hash_of =
            |view: u64| B256::from(alloy_primitives::U256::from(view).to_be_bytes::<32>());

        // View 1 decides block 1 (slot 100, P = G + 800 s) at G + 801.5 s:
        // slot 101 starts at G + 808 s, 6.5 s after the entry. With block
        // 2's time (or any other) the anchor would be the cap, 8 s.
        times.lock().expect("times").insert(hash_of(1), g + 800);
        times.lock().expect("times").insert(hash_of(2), g + 808);
        clock.store(g * 1000 + 801_500, Ordering::SeqCst);
        am33_decide_view(&mut engine, &sks, &vs, &mut rx);
        assert_eq!(engine.round_state.locked_qc().block_hash, hash_of(1));
        assert_eq!(asked.lock().expect("asked").last(), Some(&hash_of(1)));
        assert_eq!(am33_ms(engine.pacemaker().armed_anchor_delay()), 6500);

        // The next view decides block 2 (slot 101, P = G + 808 s) at
        // G + 809.5 s: slot 102 at G + 816 s, again 6.5 s. Block 1 now
        // answers a later time, so reading the previous highQC's block
        // would give the 8 s cap.
        times.lock().expect("times").insert(hash_of(1), g + 816);
        clock.store(g * 1000 + 809_500, Ordering::SeqCst);
        assert_eq!(engine.current_view(), 2);
        am33_decide_view(&mut engine, &sks, &vs, &mut rx);
        assert_eq!(engine.round_state.locked_qc().block_hash, hash_of(2));
        assert_eq!(asked.lock().expect("asked").last(), Some(&hash_of(2)));
        assert_eq!(am33_ms(engine.pacemaker().armed_anchor_delay()), 6500);
    }

    /// AM46 `unanchoredArms`: with the anchor installed, the re-broadcast
    /// arms (the Timeout repeat after an expiry, the catch-up arm after the
    /// first expiry, the AM42 announce re-arm), the return from catch-up and
    /// the entry by a TC into a view this member already sent a Timeout in
    /// (`c` kept) and the entry through f+1 Timeouts on which this member
    /// signs its own Timeout(v) (gap 2) arm `now + base_eff`, never
    /// `anchoredWouldBeMs`.
    #[test]
    fn am46_vector_unanchored_arms() {
        use std::sync::atomic::Ordering;
        let v = am46_vector();
        let rows = v["unanchoredArms"].as_array().expect("unanchoredArms");
        assert_eq!(rows.len(), 6);
        for row in rows {
            let arm = row["arm"].as_str().expect("arm");
            let interval = am46_u64(&row["blockIntervalMs"]);
            let now = am46_u64(&row["nowMs"]);
            let clock = Arc::new(std::sync::atomic::AtomicU64::new(now));
            let parent = Some(am46_u64(&row["parentTime"]));
            // The f+1 join needs n = 7: with n = 4 its own Timeout completes
            // a TC and the member enters the view after.
            let (mut engine, sks, _vs, mut rx) = if arm == "entry-by-f+1-timeouts-own-timeout-signed" {
                let k = &v["constants"];
                let constants = (
                    am46_u64(&k["genesisTime"]),
                    am46_u64(&k["baseTimeoutMs"]),
                    am46_u64(&k["maxTimeoutMs"]),
                );
                am46_engine_n(7, constants, interval, parent, clock.clone())
            } else {
                am46_engine(interval, parent, clock.clone())
            };
            match arm {
                // The first expiry's re-arm paces the repeat (the catch-up
                // arm after `roundState.Timeout()` in gov5).
                "catch-up-arm-after-timeout" => engine.on_timeout().expect("expiry"),
                "rebroadcast-rearmBase" => {
                    engine.on_timeout().expect("expiry");
                    engine.on_timeout().expect("repeat");
                }
                "announce-a-rearm" => {
                    engine.announce_timeout().expect("announce");
                    engine.on_timeout().expect("repeat");
                }
                "return-from-catch-up" => {
                    engine.set_catching_up(true);
                    engine.enter_live(false).expect("entry");
                }
                // c TCs, then a TC into the next view, whose Timeout this
                // member's journal already holds (a stale restart below it):
                // its own expiry there signs and counts nothing, so c stays.
                "entry-into-timed-out-view" => {
                    let c = am46_u64(&row["c"]) as u32;
                    for _ in 0..c {
                        am33_time_out_view(&mut engine, &sks, &mut rx);
                    }
                    let next = engine.view_after_tc(engine.current_view());
                    engine.set_timeout_floor(next);
                    am33_time_out_view(&mut engine, &sks, &mut rx);
                    assert_eq!(engine.current_view(), next, "{arm}");
                    assert_eq!(engine.consecutive_timeouts(), c, "{arm}: c kept");
                }
                // c TCs, then f+1 verified Timeouts for a later view: the
                // member joins it and signs its own Timeout there.
                "entry-by-f+1-timeouts-own-timeout-signed" => {
                    let c = am46_u64(&row["c"]) as u32;
                    for _ in 0..c {
                        am33_time_out_view(&mut engine, &sks, &mut rx);
                    }
                    let target = engine.current_view() + 2;
                    for sender in [1u32, 2, 3] {
                        let event = am33_timeout_message(&engine, target, sender, &sks);
                        engine.process_event(event).expect("timeout");
                    }
                    assert_eq!(engine.current_view(), target, "{arm}");
                    assert!(engine.round_state.timed_out_in(target), "{arm}: signed");
                    // The join counts as an expiry; the arm ignores c.
                    assert_eq!(engine.consecutive_timeouts(), c + 1, "{arm}");
                }
                other => panic!("unknown arm {other}"),
            }
            while rx.try_recv().is_ok() {}
            clock.store(0, Ordering::SeqCst);
            assert_eq!(
                engine.pacemaker().armed_anchor_delay(),
                std::time::Duration::ZERO,
                "{arm}"
            );
            assert_eq!(
                am46_deadline(&engine, now),
                am46_u64(&row["deadlineMs"]),
                "{arm}"
            );
            assert_ne!(
                am46_deadline(&engine, now),
                am46_u64(&row["anchoredWouldBeMs"]),
                "{arm}"
            );
            // `anchoredWouldBeMs` is AM46a's anchored deadline for the same
            // entry, as this build computes it on the vector's constants
            // (n = 4; the f+1 row's engine has seven members).
            let k = &v["constants"];
            let base = am46_u64(&k["baseTimeoutMs"]);
            let mut constants_pm = Pacemaker::with_committee_size(
                base,
                am46_u64(&k["maxTimeoutMs"]),
                am46_u64(&k["n"]) as usize,
            );
            constants_pm.set_base_pinned(true);
            let timeout =
                am33_ms(constants_pm.timeout_duration(row["c"].as_u64().unwrap_or(0) as u32));
            let anchor = n42_chainspec::profile1::profile1_view_timer_anchor_ms(
                am46_u64(&k["genesisTime"]),
                interval,
                parent,
                now,
            );
            assert_eq!(
                n42_chainspec::profile1::profile1_view_timer_deadline_ms(
                    now, anchor, timeout, interval, base
                ),
                am46_u64(&row["anchoredWouldBeMs"]),
                "{arm}: AM46a anchored"
            );
            // Nor is the arm the anchored deadline of this engine itself
            // (its own back-off group; the f+1 row has seven members, where
            // the vector's value is not one it could arm).
            let own_timeout = am33_ms(
                engine
                    .pacemaker()
                    .timeout_duration(row["c"].as_u64().unwrap_or(0) as u32),
            );
            assert_ne!(
                am46_deadline(&engine, now),
                n42_chainspec::profile1::profile1_view_timer_deadline_ms(
                    now,
                    anchor,
                    own_timeout,
                    interval,
                    base
                ),
                "{arm}: this engine's anchored deadline"
            );
            assert_eq!(
                engine.pacemaker().armed_margin(),
                std::time::Duration::ZERO,
                "{arm}"
            );
        }
    }

    /// AM46a `am46a.rows` (75) through the engine's view entry: five shapes
    /// (G12, G6, a non-integral ceil, `base < I / 2`, `I = 0`), three
    /// entries (after a commit at a slot start, by TC in mid-slot, inside δ
    /// before a boundary) and every back-off step. The view is entered at
    /// `entryMs` by a QC (c = 0) or by the c-th TC; the armed deadline,
    /// margin, anchor and winning side of the `max` are the row's.
    #[test]
    fn am46a_vector_rows_through_view_entry() {
        use std::sync::atomic::Ordering;
        let v = am46_vector();
        let g = am46_u64(&v["constants"]["genesisTime"]);
        let rows = v["am46a"]["rows"].as_array().expect("am46a rows");
        assert_eq!(rows.len(), 75);
        let mut failed = Vec::new();
        let mut terms = std::collections::BTreeMap::<String, usize>::new();
        for row in rows {
            let label = format!(
                "{} {} c={}",
                row["shape"].as_str().expect("shape"),
                row["entry"].as_str().expect("entry"),
                row["c"]
            );
            let interval = am46_u64(&row["blockIntervalMs"]);
            let parent = am46_u64(&row["parentTime"]);
            let entry = am46_u64(&row["entryMs"]);
            let c = am46_u64(&row["c"]) as u32;
            let n = am46_u64(&row["n"]) as usize;
            assert_eq!(
                Pacemaker::backoff_group_size(n),
                am46_u64(&row["g"]) as u32,
                "{label}"
            );
            let timers = (
                g,
                am46_u64(&row["baseTimeoutMs"]),
                am46_u64(&row["maxTimeoutMs"]),
            );
            let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let (mut engine, sks, vs, mut rx) =
                am46_engine_n(n, timers, interval, Some(parent), clock.clone());
            if c == 0 {
                clock.store(entry, Ordering::SeqCst);
                am33_decide_view(&mut engine, &sks, &vs, &mut rx);
            } else {
                // A commit first, so the highQC certifies a block (stamped
                // P); with the genesis QC the anchor takes P = 0.
                am33_decide_view(&mut engine, &sks, &vs, &mut rx);
                for _ in 1..c {
                    am46a_time_out_view(&mut engine, &sks, &mut rx);
                }
                clock.store(entry, Ordering::SeqCst);
                am46a_time_out_view(&mut engine, &sks, &mut rx);
            }
            assert_eq!(engine.consecutive_timeouts(), c, "{label}");
            let pm = engine.pacemaker();
            let got = am46_deadline(&engine, entry);
            let term = am46a_term(&engine);
            let pass = got == am46_u64(&row["deadlineMs"])
                && am33_ms(pm.armed_timeout()) == am46_u64(&row["timeoutMs"])
                && am33_ms(pm.armed_margin()) == am46_u64(&row["marginMs"])
                && entry + am33_ms(pm.armed_anchor_delay()) == am46_u64(&row["anchorMs"])
                && term == row["term"].as_str().expect("term")
                // Item 2: never earlier than the unanchored timer, never
                // later than AM46.
                && got >= entry + am46_u64(&row["timeoutMs"])
                && got <= am46_u64(&row["anchorMs"]) + am46_u64(&row["timeoutMs"]);
            println!(
                "{} am46a {label}: deadline {got} ({term}), vector {} ({})",
                if pass { "PASS" } else { "FAIL" },
                row["deadlineMs"],
                row["term"]
            );
            *terms.entry(term.to_owned()).or_default() += 1;
            if !pass {
                failed.push(label);
            }
        }
        assert!(failed.is_empty(), "failed: {failed:?}");
        // Each side of the max wins somewhere, and so does the tie.
        assert_eq!(terms.len(), 3, "{terms:?}");
    }

    /// AM46a `am46a.restart` (15): the restart arm at `restartMs` is
    /// `max(now + base_eff, anchor + m(0))` whatever the count `c`, which is
    /// kept. (`am46a_vector_restart_rows_through_recovery` drives the same
    /// rows through the constructor and the journal restore.)
    #[test]
    fn am46a_vector_restart_rows() {
        let v = am46_vector();
        let g = am46_u64(&v["constants"]["genesisTime"]);
        let rows = v["am46a"]["restart"].as_array().expect("am46a restart");
        assert_eq!(rows.len(), 15);
        for row in rows {
            let interval = am46_u64(&row["blockIntervalMs"]);
            let parent = am46_u64(&row["parentTime"]);
            let restart = am46_u64(&row["restartMs"]);
            let base = am46_u64(&row["baseTimeoutMs"]);
            let max = base * 5;
            for c in [0u32, 1, 4, 9] {
                let label = format!("{} {} c={c}", row["shape"], row["entry"]);
                // A commit (the highQC certifies a block stamped P), then c
                // TCs, then the restart arm at `restartMs` in the view held.
                let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let (mut engine, sks, vs, mut rx) =
                    am46_engine_n(7, (g, base, max), interval, Some(parent), clock.clone());
                am33_decide_view(&mut engine, &sks, &vs, &mut rx);
                for _ in 0..c {
                    am46a_time_out_view(&mut engine, &sks, &mut rx);
                }
                clock.store(restart, std::sync::atomic::Ordering::SeqCst);
                engine.arm_restart_timer(engine.current_view());
                assert_eq!(engine.consecutive_timeouts(), c, "{label}: c kept");
                let pm = engine.pacemaker();
                assert_eq!(
                    am46_deadline(&engine, restart),
                    am46_u64(&row["deadlineMs"]),
                    "{label}"
                );
                assert_eq!(
                    am33_ms(pm.armed_margin()),
                    am46_u64(&row["marginMs"]),
                    "{label}: m(0)"
                );
                assert_eq!(
                    restart + am33_ms(pm.armed_anchor_delay()),
                    am46_u64(&row["anchorMs"]),
                    "{label}: anchor"
                );
                assert_eq!(am33_ms(pm.armed_timeout()), base, "{label}: base_eff");
                assert!(
                    am46_deadline(&engine, restart) <= am46_u64(&row["anchorMs"]) + base,
                    "{label}: not later than AM46"
                );
            }
        }
    }

    /// The Timeouts for `view` the engine broadcast since the last drain.
    fn am33_timeouts_sent(rx: &mut mpsc::Receiver<EngineOutput>, view: ViewNumber) -> usize {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|output| {
                matches!(
                    output,
                    EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) if t.view == view
                )
            })
            .count()
    }

    /// Profile 1: while a view has no TC, the member re-sends its Timeout
    /// every base (6 s on chain 94), whatever the back-off. With c = 4 the
    /// view's first expiry is timeout(4) = 24 s; every repeat after it comes
    /// 6 s later and leaves c alone; the view after the TC is armed at
    /// timeout(c) as before. The other lines keep re-arming at timeout(c).
    #[test]
    fn profile1_timeout_repeats_every_base_regardless_of_backoff() {
        let (base, max) = chain94_effective_timers();
        for profile1 in [true, false] {
            let rule = if profile1 { "profile 1" } else { "other lines" };
            let (mut engine, sks, _, mut rx) = am33_engine(4, 0, (base, max), 0, 1, profile1);
            // Four views end in TCs: c = 4.
            for _ in 0..4 {
                am33_time_out_view(&mut engine, &sks, &mut rx);
            }
            assert_eq!(engine.consecutive_timeouts(), 4, "{rule}");
            let view = engine.current_view();
            let first = engine.pacemaker().timeout_duration(4);
            assert_eq!(
                engine.pacemaker().armed_timeout(),
                first,
                "{rule}: first expiry"
            );
            if profile1 {
                assert_eq!(am33_ms(first), 24_000);
            }

            // The first expiry: c + 1, one Timeout, the next repeat armed.
            engine.on_timeout().expect("own timeout");
            assert_eq!(am33_timeouts_sent(&mut rx, view), 1, "{rule}");
            assert_eq!(engine.consecutive_timeouts(), 5, "{rule}");
            let repeat = if profile1 {
                std::time::Duration::from_millis(base)
            } else {
                engine.pacemaker().timeout_duration(5)
            };
            assert_eq!(engine.pacemaker().armed_timeout(), repeat, "{rule}: repeat");

            // Repeats: one Timeout each, every base on Profile 1, c unchanged.
            for _ in 0..3 {
                engine.on_timeout().expect("repeat");
                assert_eq!(engine.current_view(), view, "{rule}: no TC yet");
                assert_eq!(am33_timeouts_sent(&mut rx, view), 1, "{rule}: re-sent");
                assert_eq!(
                    engine.consecutive_timeouts(),
                    5,
                    "{rule}: a repeat is not counted"
                );
                assert_eq!(engine.pacemaker().armed_timeout(), repeat, "{rule}: repeat");
            }

            // The TC: the next view's timer is timeout(c) (24 s at c = 5, g = 2).
            for sender in 1..4u32 {
                if engine.current_view() != view {
                    break;
                }
                let event = am33_timeout_message(&engine, view, sender, &sks);
                engine.process_event(event).expect("timeout");
            }
            while rx.try_recv().is_ok() {}
            assert!(engine.current_view() > view, "{rule}: a TC for view {view}");
            assert_eq!(engine.consecutive_timeouts(), 5, "{rule}");
            assert_eq!(
                engine.pacemaker().armed_timeout(),
                engine.pacemaker().timeout_duration(5),
                "{rule}: the next view follows the back-off"
            );
            if profile1 {
                assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), 24_000);
            }
        }
    }

    /// AM34 item 3 (v1.2) in the engine: at view 2^64-1 a member neither
    /// proposes, votes nor signs a timeout; a timeout, proposal or NewView
    /// whose certificate would be for that view is refused, and nothing
    /// moves a member back to view 0.
    #[test]
    fn am34_engine_refuses_the_last_view() {
        use crate::protocol::quorum::{AM34_LAST_VIEW, timeout_signing_message};
        use n42_primitives::consensus::{NewView, Proposal, TimeoutCertificate, TimeoutMessage};

        const LAST: ViewNumber = ViewNumber::MAX;
        let am34 = |result: ConsensusResult<()>| match result {
            Err(ConsensusError::InvalidQC { view, reason })
            | Err(ConsensusError::InvalidTC { view, reason }) => {
                view == LAST && reason == AM34_LAST_VIEW
            }
            _ => false,
        };
        let signed_outputs = |rx: &mut mpsc::Receiver<EngineOutput>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|output| {
                    matches!(
                        output,
                        EngineOutput::BroadcastMessage(
                            ConsensusMessage::Proposal(_)
                                | ConsensusMessage::Vote(_)
                                | ConsensusMessage::Timeout(_)
                        ) | EngineOutput::SendToValidator(
                            _,
                            ConsensusMessage::Vote(_) | ConsensusMessage::Timeout(_)
                        )
                    )
                })
                .count()
        };

        // The leader of the last view (tenure 1, n = 4: 2^64-1 mod 4 = 3).
        let (mut leader, sks, vs, mut rx) = make_engine(4, 3);
        leader.set_leader_schedule(rotation(false));
        leader.advance_to_view(LAST).unwrap();
        assert_eq!(leader.current_view(), LAST);
        assert!(leader.is_current_leader());
        while rx.try_recv().is_ok() {}
        leader.on_block_ready(B256::repeat_byte(0x34), None).unwrap();
        leader.on_timeout().unwrap();
        assert_eq!(signed_outputs(&mut rx), 0, "nothing is signed in the last view");
        assert_eq!(leader.current_view(), LAST, "no view follows the last one");

        // A follower at the last view: a timeout for it and a proposal in it
        // are refused.
        let (mut follower, _, _, mut rx) = make_engine(4, 0);
        follower.set_leader_schedule(rotation(false));
        follower.advance_to_view(LAST).unwrap();
        while rx.try_recv().is_ok() {}
        let timeout = TimeoutMessage {
            view: LAST,
            high_qc: QuorumCertificate::genesis(),
            sender: 1,
            signature: sks[1].sign(&timeout_signing_message(LAST)),
        };
        assert!(am34(follower.process_event(ConsensusEvent::Message(
            ConsensusMessage::Timeout(timeout)
        ))));
        let block = B256::repeat_byte(0x35);
        let message = ConsensusSigningProfile::Native.proposal_message(LAST, block, &None);
        let proposal = Proposal {
            view: LAST,
            block_hash: block,
            justify_qc: QuorumCertificate::genesis(),
            proposer: 3,
            signature: sks[3].sign(&message),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        assert!(am34(follower.process_event(ConsensusEvent::Message(
            ConsensusMessage::Proposal(proposal)
        ))));
        assert_eq!(signed_outputs(&mut rx), 0, "no vote for the last view");

        // A member at view 1 refuses a NewView whose TC is for the last view
        // (a quorum signed it; the collector would not have formed it).
        let (mut member, _, _, _rx) = make_engine(4, 2);

        member.set_leader_schedule(rotation(false));
        let msg = timeout_signing_message(LAST);
        let sigs: Vec<_> = (0..3).map(|i| sks[i].sign(&msg)).collect();
        let mut signers = bitvec::bitvec![u8, bitvec::order::Msb0; 0; vs.len() as usize];
        for i in 0..3 {
            signers.set(i, true);
        }
        let tc = TimeoutCertificate {
            view: LAST,
            aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(
                &sigs.iter().collect::<Vec<_>>(),
            )
            .unwrap(),
            signers,
            high_qc: QuorumCertificate::genesis(),
        };
        for nv_view in [LAST, 0, 2] {
            let leader_index = (nv_view % 4) as u32;
            let new_view = NewView {
                view: nv_view,
                timeout_cert: tc.clone(),
                leader: leader_index,
                signature: sks[leader_index as usize]
                    .sign(&ConsensusSigningProfile::Native.new_view_message(nv_view)),
            };
            assert!(
                am34(member.process_event(ConsensusEvent::Message(ConsensusMessage::NewView(
                    new_view
                )))),
                "NewView for view {nv_view}"
            );
            assert_eq!(member.current_view(), 1);
        }
    }


    // ── AM38 (HotStuff-2 conformance) ──

    /// A follower (index 3 of 4) restored at `view` with a genesis lock and
    /// a recording vote log.
    fn am38_engine_at(
        view: ViewNumber,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
        Arc<RecordingVoteLog>,
    ) {
        let (_fresh, sks, vs, _) = make_engine(4, 3);
        let (output_tx, output_rx) = mpsc::channel(256);
        let log = Arc::new(RecordingVoteLog::default());
        let engine = ConsensusEngine::with_recovered_state_and_vote_log(
            3,
            sks[3].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            view,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
            0,
            log.clone(),
        );
        (engine, sks, vs, output_rx, log)
    }

    fn am38_timeout(
        view: ViewNumber,
        sender: u32,
        high_qc: QuorumCertificate,
        sks: &[n42_primitives::BlsSecretKey],
    ) -> ConsensusMessage {
        let msg = crate::protocol::quorum::timeout_signing_message(view);
        ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc,
            sender,
            signature: sks[sender as usize].sign(&msg),
        })
    }

    /// AM38 item 1: a verified current-view Timeout's QC is adopted at once,
    /// before any TC forms; the view does not move.
    #[test]
    fn am38_current_view_timeout_qc_is_adopted_before_a_tc() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(5);
        let qc4 = build_test_prepare_qc(4, B256::repeat_byte(0x44), &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(am38_timeout(
                5,
                0,
                qc4.clone(),
                &sks,
            )))
            .unwrap();
        assert_eq!(engine.current_view(), 5);
        assert_eq!(engine.locked_qc().view, 4);
        assert_eq!(engine.locked_qc().block_hash, qc4.block_hash);

        // A lower QC never lowers it.
        let qc2 = build_test_prepare_qc(2, B256::repeat_byte(0x22), &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(am38_timeout(5, 1, qc2, &sks)))
            .unwrap();
        assert_eq!(engine.locked_qc().view, 4);
    }

    /// AM38 item 1: an unverifiable Timeout QC is refused, never adopted.
    #[test]
    fn am38_timeout_with_forged_qc_is_not_adopted() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(5);
        let mut forged = build_test_prepare_qc(4, B256::repeat_byte(0x44), &sks, &vs, &[0, 1, 2]);
        forged.block_hash = B256::repeat_byte(0x45);
        assert!(
            engine
                .process_event(ConsensusEvent::Message(am38_timeout(5, 0, forged, &sks)))
                .is_err()
        );
        assert_eq!(engine.locked_qc().view, 0);
    }

    /// AM38 item 1: the raised lock is the vote rule's lock at once (a
    /// proposal justified below it is refused), and the CommitVote of the
    /// view still persists a lock at or above it before it leaves (AM35).
    #[test]
    fn am38_lock_raised_mid_view_is_persisted_before_the_commit_vote() {
        let (mut engine, sks, vs, mut rx, log) = am38_engine_at(5);
        let qc4 = build_test_prepare_qc(4, B256::repeat_byte(0x44), &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(am38_timeout(5, 0, qc4, &sks)))
            .unwrap();
        assert_eq!(engine.locked_qc().view, 4);

        let leader = engine.leader_index_for_view(5);
        let mut proposal =
            signed_test_proposal(5, B256::repeat_byte(0x55), leader, &sks[leader as usize]);
        proposal.justify_qc =
            build_test_prepare_qc(3, B256::repeat_byte(0x33), &sks, &vs, &[0, 1, 2]);
        assert!(matches!(
            deliver_proposal(&mut engine, proposal),
            Err(ConsensusError::SafetyViolation {
                qc_view: 3,
                locked_view: 4
            })
        ));

        let block = B256::repeat_byte(0x55);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 5,
                    block_hash: block,
                    qc: build_test_prepare_qc(5, block, &sks, &vs, &[0, 1, 2]),
                },
            )))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(cv)) if cv.view == 5
        )));
        let events = log.0.lock().unwrap().clone();
        let lock_at = events
            .iter()
            .position(|e| e == "lock:5")
            .expect("lock persisted");
        let commit_at = events
            .iter()
            .position(|e| e == "commit:5")
            .expect("R2 recorded");
        assert!(lock_at < commit_at, "{events:?}");
        assert!(engine.durable_locked_qc().view >= 4);
    }

    /// A TC for `view` whose high QC is `high_qc`, signed by 0, 1, 2.
    fn am38_tc(
        view: ViewNumber,
        high_qc: QuorumCertificate,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
    ) -> n42_primitives::consensus::TimeoutCertificate {
        use crate::protocol::quorum::{TimeoutCollector, timeout_signing_message};
        let msg = timeout_signing_message(view);
        let mut collector = TimeoutCollector::new(view, vs.len());
        for signer in 0..3u32 {
            let qc = if signer == 0 {
                high_qc.clone()
            } else {
                QuorumCertificate::genesis()
            };
            collector
                .add_verified_timeout(signer, sks[signer as usize].sign(&msg), qc)
                .unwrap();
        }
        collector.build_tc(vs).unwrap()
    }

    /// AM38 item 1: a NewView for a view already reached is no longer dropped
    /// whole: its verified TC high QC is adopted when higher, the view stays.
    /// One that does not verify is ignored as before (Ok, no adoption).
    #[test]
    fn am38_stale_new_view_high_qc_is_adopted_without_a_view_change() {
        let (mut engine, sks, vs, mut rx, _log) = am38_engine_at(6);
        let qc3 = build_test_prepare_qc(3, B256::repeat_byte(0x33), &sks, &vs, &[0, 1, 2]);
        let tc = am38_tc(3, qc3.clone(), &sks, &vs);
        assert_eq!(tc.high_qc.view, 3);
        let nv_view = engine.view_after_tc(3);
        assert!(nv_view <= 6);
        let leader = engine.leader_index_for_view(nv_view);

        // Tampered: the TC claims a higher QC than its signers carried.
        let mut bad_tc = tc.clone();
        bad_tc.high_qc = build_test_prepare_qc(4, B256::repeat_byte(0x34), &sks, &vs, &[0, 1, 2]);
        bad_tc.high_qc.block_hash = B256::repeat_byte(0x35);
        engine
            .process_event(ConsensusEvent::Message(test_new_view(
                nv_view, bad_tc, leader, &sks,
            )))
            .expect("a stale NewView that does not verify is ignored, as before");
        assert_eq!(engine.locked_qc().view, 0);

        engine
            .process_event(ConsensusEvent::Message(test_new_view(
                nv_view, tc, leader, &sks,
            )))
            .unwrap();
        assert_eq!(engine.locked_qc().view, 3);
        assert_eq!(engine.locked_qc().block_hash, qc3.block_hash);
        assert_eq!(engine.current_view(), 6);
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            !outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::ViewChanged { .. })),
            "{outputs:?}"
        );
    }

    /// AM38 item 1: a stale Decide's verified CommitQC becomes the lock when
    /// higher; nothing is committed again, the view and the committed QC
    /// stay. A forged one is ignored.
    #[test]
    fn am38_stale_decide_commit_qc_is_adopted_without_recommit() {
        let (mut engine, sks, vs, mut rx, _log) = am38_engine_at(6);
        let block = B256::repeat_byte(0x44);
        let commit_qc = build_test_commit_qc(4, block, &sks, &vs, &[0, 1, 2]);
        let mut forged = commit_qc.clone();
        forged.aggregate_signature = sks[0].sign(b"not a commit vote");
        for (qc, adopted) in [(forged, false), (commit_qc, true)] {
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(Decide {
                    view: 4,
                    block_hash: block,
                    commit_qc: qc,
                    validator_changes_hash: B256::ZERO,
                })))
                .expect("a stale Decide is never an error");
            assert_eq!(engine.locked_qc().view, if adopted { 4 } else { 0 });
        }
        assert_eq!(engine.current_view(), 6);
        assert_eq!(
            engine.last_committed_qc().view,
            0,
            "committed state does not move"
        );
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            !outputs.iter().any(|o| matches!(
                o,
                EngineOutput::BlockCommitted { .. } | EngineOutput::ViewChanged { .. }
            )),
            "{outputs:?}"
        );
    }

    /// AM38 item 9: restored at its persisted current view with the floor
    /// set, the leader does not propose there; after the view is left by a
    /// TC it proposes in the next view.
    #[test]
    fn am38_restart_never_proposes_at_or_below_the_persisted_view() {
        let (probe, sks, vs, _) = make_engine(4, 0);
        // A view validator 0 leads; later it leads another one.
        let restart_view = (2..64)
            .find(|&v| probe.leader_index_for_view(v) == 0)
            .unwrap();
        let (output_tx, mut rx) = mpsc::channel(256);
        let mut engine = ConsensusEngine::with_recovered_state(
            0,
            sks[0].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            restart_view,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            2,
            0,
        );
        engine.set_proposal_floor(restart_view);
        assert_eq!(engine.proposal_floor(), restart_view);
        assert_eq!(
            engine.consecutive_timeouts(),
            2,
            "c restored from the snapshot"
        );
        assert!(engine.is_current_leader());

        engine
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xB1), None))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            !outputs.iter().any(|o| matches!(
                o,
                EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
            )),
            "no proposal in the persisted view: {outputs:?}"
        );
        assert_eq!(engine.last_voted_view(), 0, "no self-vote either");

        // Leave the view by a TC, then lead a later view.
        let next_led = (restart_view + 1..restart_view + 64)
            .find(|&v| engine.leader_index_for_view(v) == 0)
            .unwrap();
        while engine.current_view() < next_led {
            let view = engine.current_view();
            let tc = test_tc(view, &sks, &vs, &[1, 2, 3]);
            let nv_view = engine.view_after_tc(view);
            let leader = engine.leader_index_for_view(nv_view);
            engine
                .process_event(ConsensusEvent::Message(test_new_view(
                    nv_view, tc, leader, &sks,
                )))
                .unwrap();
        }
        assert_eq!(engine.current_view(), next_led);
        while rx.try_recv().is_ok() {}
        engine
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0xB2), None))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(p)) if p.view == next_led
        )));
    }

    /// Profile 1: of two proposals that the leader of the next view signed, the
    /// first names its block and its justify names the parent. The second names
    /// nothing, neither on arrival nor when its view is entered.
    #[test]
    fn the_first_signed_proposal_of_a_view_names_its_block() {
        let (mut engine, sks, vs, mut rx, _log) = am38_engine_at(5);
        enable_test_h2(&mut engine);
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
        let parent = B256::repeat_byte(0x33);
        let justify = am33_qc(&engine, 3, parent, false, &sks, &vs);
        let leader = engine.leader_index_for_view(6);
        let blocks = [B256::repeat_byte(0x61), B256::repeat_byte(0x62)];
        let mut certified = Vec::new();
        for block in blocks {
            let message = engine.signing_profile.proposal_message(6, block, &None);
            let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                Proposal {
                    view: 6,
                    block_hash: block,
                    justify_qc: justify.clone(),
                    proposer: leader,
                    signature: engine.signing_profile.sign(&sks[leader as usize], &message),
                    prepare_qc: None,
                    tx_root_hash: None,
                    validator_changes: None,
                },
            )));
            certified.extend(engine.take_verified_block_bindings());
        }
        assert_eq!(engine.current_view(), 5);
        assert_eq!(engine.take_proposed_block_bindings(), [(blocks[0], 6)]);
        assert!(certified.contains(&(parent, 3)), "{certified:?}");
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
                n42_primitives::consensus::Decide {
                    view: 5,
                    block_hash: B256::repeat_byte(0x55),
                    commit_qc: am33_qc(&engine, 5, B256::repeat_byte(0x55), true, &sks, &vs),
                    validator_changes_hash: B256::ZERO,
                },
            )))
            .unwrap();
        while rx.try_recv().is_ok() {}
        assert_eq!(engine.current_view(), 6);
        assert_eq!(engine.take_proposed_block_bindings(), []);
        let certified = engine.take_verified_block_bindings();
        assert!(
            certified.iter().all(|(block, _)| !blocks.contains(block)),
            "{certified:?}"
        );
    }

    /// AM38 item 6: the engine records the justify view behind each
    /// execution-gated Round-1 vote for the outer header-view check.
    #[test]
    fn am38_round1_vote_records_the_proposal_justify_view() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(5);
        // Profile 1 signs with H2-v4 only and gates Round 1 on execution.
        enable_test_h2(&mut engine);
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
        let block = B256::repeat_byte(0x55);
        let justify = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
        let leader = engine.leader_index_for_view(5);
        let message = engine.signing_profile.proposal_message(5, block, &None);
        let proposal = Proposal {
            view: 5,
            block_hash: block,
            justify_qc: justify.clone(),
            proposer: leader,
            signature: engine.signing_profile.sign(&sks[leader as usize], &message),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        assert_eq!(
            engine.round1_vote_justify_view(5, &block),
            None,
            "no vote yet"
        );
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: block,
                parent_hash: justify.block_hash,
            })
            .unwrap();
        assert_eq!(engine.last_voted_view(), 5);
        assert_eq!(engine.round1_vote_justify_view(5, &block), Some(3));
        assert_eq!(
            engine.round1_vote_justify_view(5, &B256::repeat_byte(0x56)),
            None
        );
        assert_eq!(engine.round1_vote_justify_view(4, &block), None);
    }

    // ── v1.3.1 audit ──

    /// A Profile-1 follower (index 3 of 4) at `view`: H2-v4 signing and
    /// execution-gated Round 1.
    fn v131_profile1_engine_at(
        view: ViewNumber,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        let (mut engine, sks, vs, rx, _log) = am38_engine_at(view);
        enable_test_h2(&mut engine);
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
        (engine, sks, vs, rx)
    }

    fn v131_proposal(
        engine: &ConsensusEngine,
        view: ViewNumber,
        block_hash: B256,
        justify_qc: QuorumCertificate,
        sks: &[n42_primitives::BlsSecretKey],
    ) -> Proposal {
        let leader = engine.leader_index_for_view(view);
        let message = engine
            .signing_profile
            .proposal_message(view, block_hash, &None);
        Proposal {
            view,
            block_hash,
            justify_qc,
            proposer: leader,
            signature: engine.signing_profile.sign(&sks[leader as usize], &message),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        }
    }

    /// A Timeout signed under the engine's signing profile (`signer` may
    /// differ from `sender` to forge the sender signature).
    fn v131_timeout(
        engine: &ConsensusEngine,
        view: ViewNumber,
        sender: u32,
        signer: u32,
        high_qc: QuorumCertificate,
        sks: &[n42_primitives::BlsSecretKey],
    ) -> ConsensusMessage {
        let message = engine.signing_profile.timeout_message(view);
        ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc,
            sender,
            signature: engine.signing_profile.sign(&sks[signer as usize], &message),
        })
    }

    /// N4: a deferred Round-1 vote re-checks the voting rule when the
    /// import releases it; a lock that rose above the justify withholds it.
    #[test]
    fn n4_a_deferred_vote_is_withheld_once_the_lock_rises_above_its_justify() {
        let (mut engine, sks, vs, _rx) = v131_profile1_engine_at(5);
        let block = B256::repeat_byte(0x55);
        let justify = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
        let proposal = v131_proposal(&engine, 5, block, justify.clone(), &sks);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        assert_ne!(engine.last_voted_view(), 5, "waiting for the import");

        // A verified current-view Timeout raises the lock to view 4.
        let qc4 = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
        let timeout = v131_timeout(&engine, 5, 0, 0, qc4, &sks);
        engine
            .process_event(ConsensusEvent::Message(timeout))
            .unwrap();
        assert_eq!(engine.locked_qc().view, 4);

        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: block,
                parent_hash: justify.block_hash,
            })
            .unwrap();
        assert_ne!(engine.last_voted_view(), 5, "justify 3 is below lock 4");
        assert_eq!(engine.round1_vote_justify_view(5, &block), None);
    }

    /// N4: a lock on the proposal's own block (its PrepareQC arrived before
    /// the import, gov5 `round2_gate`) does not withhold the deferred vote.
    #[test]
    fn n4_a_lock_on_the_proposed_block_itself_keeps_the_deferred_vote() {
        let (mut engine, sks, vs, _rx) = v131_profile1_engine_at(5);
        let block = B256::repeat_byte(0x55);
        let justify = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                v131_proposal(&engine, 5, block, justify.clone(), &sks),
            )))
            .unwrap();
        let own = am33_qc(&engine, 5, block, false, &sks, &vs);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                PrepareQC {
                    view: 5,
                    block_hash: block,
                    qc: own,
                },
            )))
            .unwrap();
        assert_eq!(engine.locked_qc().view, 5);
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: block,
                parent_hash: justify.block_hash,
            })
            .unwrap();
        assert_eq!(engine.last_voted_view(), 5, "the lock is on this block");
    }

    /// N6: a relayed copy of the same signed proposal (the signature covers
    /// view and block, not the justify) with another verified justify at
    /// or above the lock does not replace the justify the pending vote is
    /// bound to while the block's parent matches that justify (P2P-OPEN
    /// row 3 swaps only to a justify the parent matches). The copy's justify
    /// here is a second QC at the same view (only possible with an
    /// equivocating quorum).
    #[test]
    fn n6_a_repeated_proposal_keeps_the_first_justify_for_the_pending_vote() {
        let (mut engine, sks, vs, _rx) = v131_profile1_engine_at(5);
        let block = B256::repeat_byte(0x55);
        let first = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
        let other = am33_qc(&engine, 3, B256::repeat_byte(0x34), false, &sks, &vs);
        let pending = |engine: &ConsensusEngine| {
            engine
                .pending_proposal
                .as_ref()
                .map(|pending| (pending.justify_block, pending.justify_view))
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                v131_proposal(&engine, 5, block, first.clone(), &sks),
            )))
            .unwrap();
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                v131_proposal(&engine, 5, block, other, &sks),
            )))
            .unwrap();
        assert_eq!(
            pending(&engine),
            Some((first.block_hash, 3)),
            "the copy does not replace the first justify"
        );
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: block,
                parent_hash: first.block_hash,
            })
            .unwrap();
        assert_eq!(engine.last_voted_view(), 5, "the deferred vote is released");
        assert_eq!(engine.round1_vote_justify_view(5, &block), Some(3));
    }

    // ── P2P-OPEN row 3 (n42-52, swapped justify) ──

    /// An engine in view 5 under Profile 1 (`p1`) or the native profile.
    fn swapj_engine(
        p1: bool,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        if p1 {
            v131_profile1_engine_at(5)
        } else {
            let (engine, sks, vs, rx, _log) = am38_engine_at(5);
            assert!(!engine.signing_profile.is_gov5(), "native signing profile");
            (engine, sks, vs, rx)
        }
    }

    /// Sends the leader's signed Proposal(`view`, `block`) carrying
    /// `justify` (errors are the test's to check elsewhere).
    fn swapj_send(
        engine: &mut ConsensusEngine,
        view: ViewNumber,
        block: B256,
        justify: QuorumCertificate,
        sks: &[n42_primitives::BlsSecretKey],
    ) {
        let proposal = v131_proposal(engine, view, block, justify, sks);
        let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal,
        )));
    }

    fn swapj_r1_votes(
        rx: &mut mpsc::Receiver<EngineOutput>,
    ) -> Vec<n42_primitives::consensus::Vote> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|output| match output {
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(vote)) => Some(vote),
                _ => None,
            })
            .collect()
    }

    /// "Two stale alternatives, genuine last": relays send two copies of the
    /// leader's signed Proposal(5) with valid stale justifies ahead of the
    /// genuine one (QC(4) on the block's parent). The node casts its
    /// Round-1 vote in view 5 with the genuine justify, and the vote's
    /// bytes are those of (5, block) alone. Both profiles.
    #[test]
    fn swapj_two_stale_alternatives_then_the_genuine_one_vote() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            let stale2 = am33_qc(&engine, 2, B256::repeat_byte(0x22), false, &sks, &vs);
            let stale3 = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
            for justify in [stale2, stale3, genuine.clone()] {
                swapj_send(&mut engine, 5, block, justify, &sks);
            }
            while rx.try_recv().is_ok() {}
            engine
                .process_event(ConsensusEvent::BlockImportedWithParent {
                    block_hash: block,
                    parent_hash: genuine.block_hash,
                })
                .unwrap();
            let votes = swapj_r1_votes(&mut rx);
            assert_eq!(votes.len(), 1, "p1={p1}: one Round-1 vote in view 5");
            assert_eq!(engine.last_voted_view(), 5, "p1={p1}");
            assert_eq!(
                engine.round1_vote_justify_view(5, &block),
                Some(4),
                "p1={p1}: cast with the genuine justify"
            );
            // Vote bytes unchanged: (view, block) under the voter's key.
            let vote = &votes[0];
            assert_eq!((vote.view, vote.block_hash), (5, block), "p1={p1}");
            let message = engine.signing_profile.vote_message(5, block);
            assert_eq!(
                vote.signature.to_bytes(),
                engine
                    .signing_profile
                    .sign(&sks[engine.my_index as usize], &message)
                    .to_bytes(),
                "p1={p1}: the swap changes no signed bytes"
            );
        }
    }

    /// Which copy came first decides nothing while the leader's justify is not
    /// below the other's: one vote in the same view and no evidence. A true
    /// justify that is HIGHER than the leader's raises the lock, and then the
    /// leader's block can't be voted on in this view, whatever the order.
    #[test]
    fn swapj_order_of_a_lower_and_of_a_higher_justify() {
        for p1 in [true, false] {
            for (other, leader_first, votes) in
                [(2, false, 1), (2, true, 1), (4, false, 0), (4, true, 0)]
            {
                let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
                let block = B256::repeat_byte(0x55);
                let parent = B256::repeat_byte(0x33);
                let leaders = am33_qc(&engine, 3, parent, false, &sks, &vs);
                let other_qc = am33_qc(&engine, other, B256::repeat_byte(0x66), false, &sks, &vs);
                let mut copies = [other_qc, leaders];
                if leader_first {
                    copies.reverse();
                }
                for justify in copies {
                    swapj_send(&mut engine, 5, block, justify, &sks);
                }
                vej_import(&mut engine, block, parent);
                let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
                assert!(equivocations(&outputs).is_empty(), "p1={p1} {other}");
                let cast = outputs
                    .iter()
                    .filter(|output| {
                        matches!(
                            output,
                            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                        )
                    })
                    .count();
                assert_eq!(
                    cast, votes,
                    "p1={p1}, other {other}, leader first {leader_first}"
                );
            }
        }
    }

    /// A justify that is not the block's parent takes no place once the parent
    /// is known: any number of them leaves room for the leader's.
    #[test]
    fn swapj_a_justify_that_cannot_fit_takes_no_place() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let parent = B256::repeat_byte(0x44);
            vej_import(&mut engine, block, parent);
            for hash in 0x61..0x68 {
                let foreign = am33_qc(&engine, 4, B256::repeat_byte(hash), false, &sks, &vs);
                swapj_send(&mut engine, 5, block, foreign, &sks);
            }
            let leaders = am33_qc(&engine, 4, parent, false, &sks, &vs);
            swapj_send(&mut engine, 5, block, leaders, &sks);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
        }
    }

    /// Several kept justifies certify the block's parent (one block, two
    /// views): the vote is cast with the highest. With the lowest, N4 would
    /// withhold it (its view is below the lock the higher copy raised).
    #[test]
    fn swapj_the_highest_matching_justify_is_preferred() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let parent = B256::repeat_byte(0x44);
            let stale = am33_qc(&engine, 2, B256::repeat_byte(0x22), false, &sks, &vs);
            let lower = am33_qc(&engine, 3, parent, false, &sks, &vs);
            let higher = am33_qc(&engine, 4, parent, false, &sks, &vs);
            for justify in [stale, lower, higher] {
                swapj_send(&mut engine, 5, block, justify, &sks);
            }
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, parent);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            assert_eq!(
                engine.round1_vote_justify_view(5, &block),
                Some(4),
                "p1={p1}"
            );
        }
    }

    /// A justify for view 0 is the genesis QC or nothing: one signed by a
    /// real quorum, one naming the genesis hash and one with a signer over the
    /// zero hash are refused whatever the lock, for the current view and for
    /// a view still to come, and no vote leaves.
    #[test]
    fn a_view_0_justify_other_than_the_genesis_qc_is_refused_whatever_the_lock() {
        for p1 in [true, false] {
            for lock_view in [0, 4] {
                for view in [5, 6] {
                    for forged in 0..3 {
                        let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
                        let block = B256::repeat_byte(0x55);
                        let parent = B256::repeat_byte(0x44);
                        if lock_view > 0 {
                            let lock = am33_qc(&engine, lock_view, parent, false, &sks, &vs);
                            engine.adopt_qc_if_higher(&lock, false);
                        }
                        assert_eq!(engine.locked_qc().view, lock_view);
                        let justify = match forged {
                            0 => am33_qc(&engine, 0, parent, true, &sks, &vs),
                            1 => QuorumCertificate {
                                block_hash: B256::repeat_byte(0x42),
                                ..QuorumCertificate::genesis()
                            },
                            _ => QuorumCertificate {
                                signers: bitvec::bitvec![u8, bitvec::order::Msb0; 1, 0, 0, 0],
                                ..QuorumCertificate::genesis()
                            },
                        };
                        let proposal = v131_proposal(&engine, view, block, justify, &sks);
                        let result = engine.process_event(ConsensusEvent::Message(
                            ConsensusMessage::Proposal(proposal),
                        ));
                        let case = format!("p1={p1} lock={lock_view} view={view} forged={forged}");
                        assert!(
                            matches!(result, Err(ConsensusError::InvalidQC { view: 0, .. })),
                            "{case}: {result:?}"
                        );
                        vej_import(&mut engine, block, parent);
                        assert!(swapj_r1_votes(&mut rx).is_empty(), "{case}");
                    }
                }
            }
        }
    }

    /// The genesis QC justifies a child of genesis only: on H2-v4 a block on
    /// any other parent gets no vote, whether the import or the proposal
    /// comes first. The signature bytes are not compared, nor is an all-zero
    /// signer list told from an empty one.
    #[test]
    fn a_genesis_justify_votes_only_for_a_child_of_genesis() {
        let genesis = B256::repeat_byte(0x42);
        for import_first in [true, false] {
            for (parent, votes) in [(genesis, 1), (B256::repeat_byte(0x44), 0)] {
                let (mut engine, sks, _vs, mut rx) = swapj_engine(true);
                assert!(matches!(
                    engine.signing_profile,
                    crate::protocol::quorum::ConsensusSigningProfile::H2V4(identity)
                        if identity.genesis_hash == genesis
                ));
                let block = B256::repeat_byte(0x55);
                if import_first {
                    vej_import(&mut engine, block, parent);
                }
                let justify = QuorumCertificate {
                    aggregate_signature: sks[0].sign(b"other"),
                    signers: bitvec::bitvec![u8, bitvec::order::Msb0; 0; 4],
                    ..QuorumCertificate::genesis()
                };
                let proposal = v131_proposal(&engine, 5, block, justify, &sks);
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                        proposal,
                    )))
                    .unwrap();
                if !import_first {
                    vej_import(&mut engine, block, parent);
                }
                assert_eq!(
                    swapj_r1_votes(&mut rx).len(),
                    votes,
                    "import_first={import_first} parent={parent}"
                );
                // Round 2 judges the block alike.
                let linked = matches!(
                    engine.commit_vote_ancestry(5, block),
                    crate::protocol::proposal::CommitAncestry::Linked
                );
                assert_eq!(linked, votes == 1, "parent={parent}");
            }
        }
    }

    /// The Round-2 ancestry check on a block this node cast no Round-1 vote
    /// for (it is below the vote floor): under a genesis justify, held or
    /// carried by another copy, a child of genesis links and no other block.
    #[test]
    fn a_genesis_justify_links_a_commit_vote_only_to_a_child_of_genesis() {
        use crate::protocol::proposal::CommitAncestry;
        let block = B256::repeat_byte(0x55);
        let other = B256::repeat_byte(0x44);
        for (parent, expected) in [
            (TEST_H2_GENESIS, CommitAncestry::Linked),
            (other, CommitAncestry::NotLinked(other)),
        ] {
            let (mut engine, sks, _vs, mut rx) = swapj_engine(true);
            engine.set_vote_floor(100);
            swapj_send(&mut engine, 5, block, QuorumCertificate::genesis(), &sks);
            vej_import(&mut engine, block, parent);
            assert!(swapj_r1_votes(&mut rx).is_empty(), "below the floor");
            assert_eq!(engine.commit_vote_ancestry(5, block), expected);

            let pending = engine.pending_proposal.as_mut().unwrap();
            pending.justify_block = B256::repeat_byte(0x66);
            pending.alt_justifies = vec![(B256::ZERO, 0)];
            assert_eq!(engine.commit_vote_ancestry(5, block), expected);
        }
    }

    /// A copy whose stale justify is below the lock fails the proposal rule
    /// on arrival and is not kept as an alternative.
    #[test]
    fn swapj_a_stale_justify_below_the_lock_is_refused() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, _rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            let stale = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
            swapj_send(&mut engine, 5, block, genuine, &sks);
            let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                v131_proposal(&engine, 5, block, stale, &sks),
            )));
            assert!(
                matches!(result, Err(ConsensusError::SafetyViolation { .. })),
                "p1={p1}: {result:?}"
            );
            assert!(
                engine
                    .pending_proposal
                    .as_ref()
                    .unwrap()
                    .alt_justifies
                    .is_empty(),
                "p1={p1}"
            );
        }
    }

    /// No swap once a Round-1 vote in the view was cast: a later copy's
    /// justify and a later report of another parent change neither the
    /// justify the vote was cast with nor the vote count.
    #[test]
    fn swapj_no_swap_after_the_round1_vote() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            let other = am33_qc(&engine, 4, B256::repeat_byte(0x45), false, &sks, &vs);
            swapj_send(&mut engine, 5, block, genuine.clone(), &sks);
            vej_import(&mut engine, block, genuine.block_hash);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            // Another parent reported, then the copy whose justify it
            // matches: the copy's own release path would swap but for the
            // vote already cast.
            let _ = engine.process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: block,
                parent_hash: other.block_hash,
            });
            swapj_send(&mut engine, 5, block, other.clone(), &sks);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 0, "p1={p1}");
            assert_eq!(
                engine.pending_proposal.as_ref().unwrap().justify_block,
                genuine.block_hash,
                "p1={p1}: the voted justify stays"
            );
        }
    }

    /// "32 stale copies then the genuine one", live: valid stale justifies
    /// on eleven blocks fill the alternatives; the genuine (higher) justify
    /// still gets in, and the node votes with it.
    #[test]
    fn swapj_thirty_two_stale_copies_then_the_genuine_one_live() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            let mut sent = 0;
            'outer: for qc_view in [3u64, 2, 1] {
                for b in 0..11u8 {
                    if sent == 32 {
                        break 'outer;
                    }
                    let qc = am33_qc(
                        &engine,
                        qc_view,
                        B256::repeat_byte(0x60 + b),
                        false,
                        &sks,
                        &vs,
                    );
                    swapj_send(&mut engine, 5, block, qc, &sks);
                    sent += 1;
                }
            }
            let alts = &engine.pending_proposal.as_ref().unwrap().alt_justifies;
            assert!(alts.len() <= MAX_ALT_JUSTIFIES, "p1={p1}: bounded");
            swapj_send(&mut engine, 5, block, genuine.clone(), &sks);
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, genuine.block_hash);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            assert_eq!(
                engine.round1_vote_justify_view(5, &block),
                Some(4),
                "p1={p1}"
            );
        }
    }

    /// "32 stale copies then the genuine one", buffered: a future
    /// Proposal(7) (after a TC its justify is an older high QC) is sent 32
    /// times with stale justifies ahead of the genuine copy. At most
    /// MAX_FUTURE_PROPOSAL_COPIES copies are buffered, copies whose justify
    /// is below the lock are dropped, the genuine one survives and is voted
    /// on in view 7.
    #[test]
    fn swapj_thirty_two_stale_copies_then_the_genuine_one_buffered() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x77);
            let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            let copies_of = |engine: &ConsensusEngine| {
                engine
                    .future_msg_buffer
                    .iter()
                    .filter(|(view, msg)| {
                        *view == 7
                            && matches!(msg, ConsensusMessage::Proposal(p) if p.block_hash == block)
                    })
                    .count()
            };
            // Same-view stale justifies on many blocks: none is below the
            // lock the first one raises, so only the cap bounds them.
            for b in 0..32u8 {
                let qc = am33_qc(&engine, 3, B256::repeat_byte(0x60 + b), false, &sks, &vs);
                swapj_send(&mut engine, 7, block, qc, &sks);
                assert!(
                    copies_of(&engine) <= MAX_FUTURE_PROPOSAL_COPIES,
                    "p1={p1}: per-(view, proposer, block) cap"
                );
            }
            assert_eq!(copies_of(&engine), MAX_FUTURE_PROPOSAL_COPIES, "p1={p1}");
            // A proposal below the lock is not buffered (another block, so
            // the per-proposal cap does not decide it).
            let below = am33_qc(&engine, 2, B256::repeat_byte(0x2F), false, &sks, &vs);
            swapj_send(&mut engine, 7, B256::repeat_byte(0x78), below, &sks);
            assert!(
                !engine.future_msg_buffer.iter().any(|(_, msg)| matches!(msg,
                    ConsensusMessage::Proposal(p) if p.justify_qc.view == 2)),
                "p1={p1}: below the lock"
            );
            swapj_send(&mut engine, 7, block, genuine.clone(), &sks);
            assert_eq!(engine.locked_qc().view, 4, "p1={p1}");
            assert_eq!(
                copies_of(&engine),
                1,
                "p1={p1}: the stale copies the lock passed are dropped; the genuine one is kept"
            );
            engine.advance_to_view(7).unwrap();
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, genuine.block_hash);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            assert_eq!(
                engine.round1_vote_justify_view(7, &block),
                Some(4),
                "p1={p1}"
            );
        }
    }

    /// Unsigned fields other than the justify (inventory: `prepare_qc`,
    /// `tx_root_hash`; validator changes are refused on Profile 1 and signed
    /// on native) cannot shut out the genuine copy: a copy with
    /// `prepare_qc = None` arriving first does not stop the genuine copy's
    /// piggybacked QC from being adopted, nor its Round-1 vote — live and
    /// buffered.
    #[test]
    fn swapj_a_copy_without_the_piggybacked_qc_first_does_not_shut_out_the_genuine_one() {
        for p1 in [true, false] {
            // Live, view 5: the genuine copy piggybacks QC(4) on another
            // block than its justify's (a later certificate of the parent
            // view would raise the lock); here the justify is QC(3) and
            // the piggybacked QC is QC(4) of the same parent.
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let parent = B256::repeat_byte(0x44);
            let justify = am33_qc(&engine, 3, parent, false, &sks, &vs);
            let piggy = am33_qc(&engine, 4, parent, false, &sks, &vs);
            let mut stripped = v131_proposal(&engine, 5, block, justify.clone(), &sks);
            stripped.tx_root_hash = Some(B256::repeat_byte(0xEE));
            let mut genuine = v131_proposal(&engine, 5, block, justify.clone(), &sks);
            genuine.prepare_qc = Some(piggy.clone());
            for proposal in [stripped, genuine] {
                let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                    proposal,
                )));
            }
            assert_eq!(
                engine.locked_qc().view,
                4,
                "p1={p1}: the genuine QC adopted"
            );
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, parent);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}: R1 cast");

            // Buffered, Proposal(7) seen from view 5 (justify QC(3)).
            let (mut engine, sks, vs, _rx) = swapj_engine(p1);
            let justify = am33_qc(&engine, 3, parent, false, &sks, &vs);
            let piggy = am33_qc(&engine, 6, B256::repeat_byte(0x66), false, &sks, &vs);
            let stripped = v131_proposal(&engine, 7, block, justify.clone(), &sks);
            let mut genuine = v131_proposal(&engine, 7, block, justify, &sks);
            genuine.prepare_qc = Some(piggy);
            for proposal in [stripped, genuine] {
                let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                    proposal,
                )));
            }
            let kept: Vec<_> = engine
                .future_msg_buffer
                .iter()
                .filter_map(|(view, msg)| match msg {
                    ConsensusMessage::Proposal(p) if *view == 7 => Some(p.prepare_qc.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(kept.len(), 1, "p1={p1}: one copy per justify");
            assert_eq!(
                kept[0].as_ref().map(|qc| qc.view),
                Some(6),
                "p1={p1}: the genuine copy's piggybacked QC is kept"
            );
        }
    }

    /// #169 review L1: a first copy with a FORGED piggybacked QC does not
    /// stand in for the genuine copy's valid one: a checked copy keeps its
    /// piggybacked QC only if it verifies, and the genuine copy's QC is kept.
    #[test]
    fn swapj_a_forged_piggybacked_qc_first_does_not_hide_the_genuine_one() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, _rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x77);
            let justify = am33_qc(&engine, 3, B256::repeat_byte(0x44), false, &sks, &vs);
            let piggy = am33_qc(&engine, 6, B256::repeat_byte(0x66), false, &sks, &vs);
            let mut forged_piggy = piggy.clone();
            forged_piggy.block_hash = B256::repeat_byte(0x67);
            let mut forged = v131_proposal(&engine, 7, block, justify.clone(), &sks);
            forged.prepare_qc = Some(forged_piggy);
            let mut genuine = v131_proposal(&engine, 7, block, justify, &sks);
            genuine.prepare_qc = Some(piggy.clone());
            for proposal in [forged, genuine] {
                let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                    proposal,
                )));
            }
            let kept: Vec<_> = engine
                .future_msg_buffer
                .iter()
                .filter_map(|(view, msg)| match msg {
                    ConsensusMessage::Proposal(p) if *view == 7 => Some(p.prepare_qc.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(kept.len(), 1, "p1={p1}: one copy per justify");
            assert_eq!(kept[0], Some(piggy), "p1={p1}: the genuine QC is kept");
        }
    }

    /// #169 review L2: while the lock is genesis, a copy with the genesis
    /// justify sent first is swapped out for the genuine copy's justify the
    /// block's parent matches (N4 would refuse the genesis justify once the
    /// genuine copy raised the lock). #168's rule (a genesis justify needs
    /// a known parent) is untouched: the genesis-justify start tests keep
    /// voting.
    #[test]
    fn swapj_a_genesis_justify_copy_first_is_swapped_out() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            assert_eq!(engine.locked_qc().view, 0, "p1={p1}: lock is genesis");
            let block = B256::repeat_byte(0x55);
            let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            swapj_send(&mut engine, 5, block, QuorumCertificate::genesis(), &sks);
            swapj_send(&mut engine, 5, block, genuine.clone(), &sks);
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, genuine.block_hash);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            assert_eq!(
                engine.round1_vote_justify_view(5, &block),
                Some(4),
                "p1={p1}"
            );
        }
    }

    /// #169 review T1, realistic order: the stale copy, then the import
    /// (no vote: the stale justify is not the parent), then the genuine
    /// copy. No later import event comes, so the genuine copy's own arrival
    /// path has to swap and vote.
    #[test]
    fn swapj_stale_copy_import_then_the_genuine_copy_votes() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            let stale = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
            swapj_send(&mut engine, 5, block, stale, &sks);
            vej_import(&mut engine, block, genuine.block_hash);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 0, "p1={p1}: not yet");
            swapj_send(&mut engine, 5, block, genuine, &sks);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            assert_eq!(
                engine.round1_vote_justify_view(5, &block),
                Some(4),
                "p1={p1}"
            );
        }
    }

    /// #169 review T1, rejoin: in catch-up (no votes), the stale copy, the
    /// genuine copy and the import arrive; leaving catch-up (AM42 rejoin on
    /// the standing proposal) swaps and votes.
    #[test]
    fn swapj_rejoin_on_the_standing_proposal_swaps_and_votes() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            engine.set_catching_up(true);
            let block = B256::repeat_byte(0x55);
            let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            let stale = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
            swapj_send(&mut engine, 5, block, stale, &sks);
            swapj_send(&mut engine, 5, block, genuine.clone(), &sks);
            vej_import(&mut engine, block, genuine.block_hash);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 0, "p1={p1}: in catch-up");
            assert_eq!(
                engine.enter_live(false).unwrap(),
                crate::RejoinEntry::Voted,
                "p1={p1}"
            );
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            assert_eq!(
                engine.round1_vote_justify_view(5, &block),
                Some(4),
                "p1={p1}"
            );
        }
    }

    /// The QC of `view` on `block_hash` signed by exactly `signers`.
    fn swapj_qc_by(
        engine: &ConsensusEngine,
        view: ViewNumber,
        block_hash: B256,
        signers: &[u32],
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
    ) -> QuorumCertificate {
        let profile = engine.signing_profile;
        let message = profile.vote_message(view, block_hash);
        let mut collector = crate::protocol::quorum::VoteCollector::new(view, block_hash, vs.len());
        for &i in signers {
            collector
                .add_vote(i, profile.sign(&sks[i as usize], &message))
                .unwrap();
        }
        collector
            .build_qc_with_profile_message(vs, &message, profile)
            .unwrap()
    }

    /// Every arrival order of a stale copy (S), the genuine copy (G) and the
    /// import (I) gives exactly one Round-1 vote, cast with the genuine
    /// justify. A stale copy after the vote changes nothing.
    #[test]
    fn swapj_every_arrival_order_gives_one_vote() {
        for p1 in [true, false] {
            for order in ["SGI", "SIG", "GSI", "GIS", "ISG", "IGS"] {
                let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
                let block = B256::repeat_byte(0x55);
                let genuine = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
                let stale = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
                let mut votes = Vec::new();
                for step in order.chars() {
                    match step {
                        'S' => swapj_send(&mut engine, 5, block, stale.clone(), &sks),
                        'G' => swapj_send(&mut engine, 5, block, genuine.clone(), &sks),
                        _ => vej_import(&mut engine, block, genuine.block_hash),
                    }
                    votes.extend(swapj_r1_votes(&mut rx));
                }
                assert_eq!(votes.len(), 1, "p1={p1} {order}");
                assert_eq!((votes[0].view, votes[0].block_hash), (5, block));
                assert_eq!(
                    engine.round1_vote_justify_view(5, &block),
                    Some(4),
                    "p1={p1} {order}"
                );
                assert_eq!(engine.locked_qc().view, 4, "p1={p1} {order}");
            }
        }
    }

    /// One block and view have many genuine QCs (one per signer subset), and
    /// `tx_root_hash` makes any copy's bytes new. Only the first copy with a
    /// justify for that block and view is verified; neither the variants of
    /// a kept justify nor those of one below the lock cost a check, and the
    /// genuine copy still gets its vote.
    #[test]
    fn swapj_variants_of_a_kept_or_stale_justify_are_not_verified_again() {
        let subsets: [&[u32]; 5] = [
            &[0, 1, 2],
            &[0, 1, 3],
            &[0, 2, 3],
            &[1, 2, 3],
            &[0, 1, 2, 3],
        ];
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let (old, parent) = (B256::repeat_byte(0x33), B256::repeat_byte(0x44));
            let flood = |engine: &mut ConsensusEngine, view, justify_block| {
                VERIFICATIONS.with(|c| c.set(0));
                for round in 0..8u8 {
                    for signers in subsets {
                        let justify = swapj_qc_by(engine, view, justify_block, signers, &sks, &vs);
                        let mut copy = v131_proposal(engine, 5, block, justify.clone(), &sks);
                        copy.tx_root_hash = Some(B256::repeat_byte(round));
                        copy.prepare_qc = Some(justify);
                        let _ = engine.process_event(ConsensusEvent::Message(
                            ConsensusMessage::Proposal(copy),
                        ));
                    }
                }
                VERIFICATIONS.with(|c| c.get())
            };
            let first = flood(&mut engine, 3, old);
            assert!((1..=3).contains(&first), "p1={p1}: one copy: {first}");
            let genuine = am33_qc(&engine, 4, parent, false, &sks, &vs);
            swapj_send(&mut engine, 5, block, genuine.clone(), &sks);
            assert_eq!(flood(&mut engine, 3, old), 0, "p1={p1}: below the lock");
            assert_eq!(flood(&mut engine, 4, parent), 0, "p1={p1}: kept");
            assert_eq!(engine.locked_qc(), &genuine, "p1={p1}: the verified QC");
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, parent);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
        }
    }

    /// A copy with a forged aggregate under a kept block and view counts as
    /// a repeat. Its QC is stored nowhere: the lock and the kept justify stay
    /// the genuine ones, and one vote is cast.
    #[test]
    fn swapj_a_forged_aggregate_under_a_kept_justify_changes_nothing() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let parent = B256::repeat_byte(0x44);
            let genuine = am33_qc(&engine, 4, parent, false, &sks, &vs);
            swapj_send(&mut engine, 5, block, genuine.clone(), &sks);
            while rx.try_recv().is_ok() {}
            let mut forged = genuine.clone();
            forged.aggregate_signature = sks[0].sign(b"other");
            assert!(engine.verify_justify(&forged).is_err(), "p1={p1}: forged");
            for _ in 0..2 {
                let copy = v131_proposal(&engine, 5, block, forged.clone(), &sks);
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(copy)))
                    .unwrap();
                let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
                assert!(
                    matches!(outputs[..], [EngineOutput::ExecuteBlock(hash)] if hash == block),
                    "p1={p1}: {outputs:?}"
                );
            }
            assert_eq!(engine.locked_qc(), &genuine, "p1={p1}");
            let pending = engine.pending_proposal.as_ref().unwrap();
            assert_eq!((pending.justify_block, pending.justify_view), (parent, 4));
            assert!(pending.alt_justifies.is_empty(), "p1={p1}");
            vej_import(&mut engine, block, parent);
            swapj_send(&mut engine, 5, block, forged, &sks);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            assert_eq!(engine.locked_qc(), &genuine, "p1={p1}");
        }
    }

    /// A CommitQC under a kept justify's block and view is looked at, though the
    /// first copy came with a prepare QC for them.
    #[test]
    fn swapj_a_commit_under_a_kept_justify_is_looked_at() {
        use crate::committed_head::{CommittedHeadResolver, Verdict};
        #[derive(Debug, Default)]
        struct Offered(std::sync::Mutex<Vec<QuorumCertificate>>);
        impl CommittedHeadResolver for Offered {
            fn verdict(&self, _: B256, _: Option<B256>) -> Verdict {
                Verdict::Allow
            }
            fn child_verdict(&self, _: B256) -> Verdict {
                Verdict::Allow
            }
            fn enforced(&self) -> bool {
                true
            }
            fn offer_commit(&self, qc: &QuorumCertificate) {
                self.0.lock().unwrap().push(qc.clone());
            }
        }
        let (mut engine, sks, vs, _rx) = swapj_engine(true);
        let offered = std::sync::Arc::new(Offered::default());
        engine.set_committed_head_resolver(offered.clone());
        let (block, parent) = (B256::repeat_byte(0x55), B256::repeat_byte(0x44));
        let prepare = am33_qc(&engine, 4, parent, false, &sks, &vs);
        let commit = am33_qc(&engine, 4, parent, true, &sks, &vs);
        swapj_send(&mut engine, 5, block, prepare, &sks);
        assert!(offered.0.lock().unwrap().is_empty());
        swapj_send(&mut engine, 5, block, commit.clone(), &sks);
        assert_eq!(*offered.0.lock().unwrap(), [commit]);
    }

    /// n42-52 second review m1b: the swap target is judged by N4 against
    /// the lock as it is at cast time; a lock that rose above it withholds
    /// the vote.
    #[test]
    fn swapj_n4_refuses_a_swapped_justify_below_the_lock_at_cast_time() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let stale = am33_qc(&engine, 2, B256::repeat_byte(0x22), false, &sks, &vs);
            let genuine = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
            swapj_send(&mut engine, 5, block, stale, &sks);
            swapj_send(&mut engine, 5, block, genuine.clone(), &sks);
            let higher = am33_qc(&engine, 4, B256::repeat_byte(0x4A), false, &sks, &vs);
            engine.round_state.update_locked_qc(&higher);
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, genuine.block_hash);
            assert_eq!(
                swapj_r1_votes(&mut rx).len(),
                0,
                "p1={p1}: swapped justify below the current lock"
            );
        }
    }

    /// n42-52 second review m4: a live repeat copy whose justify does not
    /// verify is refused and never becomes an alternative.
    #[test]
    fn swapj_a_forged_justify_on_a_live_repeat_copy_is_refused() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let genuine = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
            swapj_send(&mut engine, 5, block, genuine, &sks);
            let mut forged = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            forged.block_hash = B256::repeat_byte(0x45);
            let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                v131_proposal(&engine, 5, block, forged, &sks),
            )));
            assert!(result.is_err(), "p1={p1}: {result:?}");
            let pending = engine.pending_proposal.as_ref().unwrap();
            assert!(
                pending.alt_justifies.is_empty(),
                "p1={p1}: {:?}",
                pending.alt_justifies
            );
            assert_eq!(engine.locked_qc().view, 3, "p1={p1}");
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, B256::repeat_byte(0x45));
            assert_eq!(swapj_r1_votes(&mut rx).len(), 0, "p1={p1}");
        }
    }

    /// n42-52 second review Q3: an equivocating leader's second block is
    /// stopped at the equivocation tracker; at most one vote, for the first.
    #[test]
    fn swapj_an_equivocating_leader_gets_one_block_voted() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let b1 = B256::repeat_byte(0x55);
            let b2 = B256::repeat_byte(0x56);
            let q1 = am33_qc(&engine, 2, B256::repeat_byte(0x22), false, &sks, &vs);
            let q2 = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
            swapj_send(&mut engine, 5, b1, q1.clone(), &sks);
            swapj_send(&mut engine, 5, b2, q2.clone(), &sks);
            swapj_send(&mut engine, 5, b1, q2.clone(), &sks);
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, b2, q2.block_hash);
            vej_import(&mut engine, b1, q1.block_hash);
            let votes = swapj_r1_votes(&mut rx);
            assert!(votes.len() <= 1, "p1={p1}");
            assert!(votes.iter().all(|v| v.block_hash == b1), "p1={p1}");
        }
    }

    /// n42-52 second review Q2: after a Timeout in the view the swap may
    /// reorder the pending justifies but no Round-1 vote follows.
    #[test]
    fn swapj_no_vote_after_a_timeout_in_the_view() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let stale = am33_qc(&engine, 2, B256::repeat_byte(0x22), false, &sks, &vs);
            let genuine = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
            swapj_send(&mut engine, 5, block, stale, &sks);
            swapj_send(&mut engine, 5, block, genuine.clone(), &sks);
            engine.on_timeout().unwrap();
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, genuine.block_hash);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 0, "p1={p1}");
            assert!(engine.last_voted_view() < 5, "p1={p1}");
        }
    }

    /// n42-52 second review m3: the swap target must match the block's
    /// parent, not merely be the highest kept justify. Primary QC(2) on X,
    /// genuine QC(3) on the parent P, then a relayed real QC(4) on Y; the
    /// PrepareQC(5) of the block arrives before the import (the lock is on
    /// the block itself, so N4 holds for any justify). The vote is cast with
    /// QC(3); the highest, QC(4) on Y, would fail the extends rule.
    /// Profile 1 only: there the CommitVote waits for the import, so the
    /// Round-1 vote can still go out; the native profile casts its
    /// CommitVote(5) at the PrepareQC, after which 1.5a forbids R1 in 5.
    #[test]
    fn swapj_the_swap_target_matches_the_parent_not_only_the_highest() {
        {
            let p1 = true;
            let (mut engine, sks, vs, mut rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x55);
            let parent = B256::repeat_byte(0x33);
            let primary = am33_qc(&engine, 2, B256::repeat_byte(0x22), false, &sks, &vs);
            let genuine = am33_qc(&engine, 3, parent, false, &sks, &vs);
            let relayed = am33_qc(&engine, 4, B256::repeat_byte(0x4B), false, &sks, &vs);
            for justify in [primary, genuine, relayed] {
                swapj_send(&mut engine, 5, block, justify, &sks);
            }
            let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 5,
                    block_hash: block,
                    qc: am33_qc(&engine, 5, block, false, &sks, &vs),
                },
            )));
            while rx.try_recv().is_ok() {}
            vej_import(&mut engine, block, parent);
            assert_eq!(swapj_r1_votes(&mut rx).len(), 1, "p1={p1}");
            assert_eq!(
                engine.round1_vote_justify_view(5, &block),
                Some(3),
                "p1={p1}"
            );
        }
    }

    /// P2P-OPEN row 2 (cost): a byte-identical copy of a buffered future
    /// proposal is dropped before any signature or QC is verified.
    #[test]
    fn swapj_a_byte_identical_buffered_copy_is_not_verified_again() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, _rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x77);
            let justify = am33_qc(&engine, 3, B256::repeat_byte(0x44), false, &sks, &vs);
            let mut proposal = v131_proposal(&engine, 7, block, justify, &sks);
            proposal.prepare_qc = Some(am33_qc(
                &engine,
                6,
                B256::repeat_byte(0x66),
                false,
                &sks,
                &vs,
            ));
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                    proposal.clone(),
                )))
                .unwrap();
            assert_eq!(engine.future_msg_buffer.len(), 1, "p1={p1}");
            assert!(
                VERIFICATIONS.with(|c| c.get()) > 0,
                "p1={p1}: the first copy is checked"
            );
            VERIFICATIONS.with(|c| c.set(0));
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                    proposal,
                )))
                .unwrap();
            assert_eq!(
                VERIFICATIONS.with(|c| c.get()),
                0,
                "p1={p1}: nothing verified"
            );
            assert_eq!(engine.future_msg_buffer.len(), 1, "p1={p1}");
        }
    }

    /// A future proposal whose justify does not verify is refused before
    /// it is buffered: copies are ranked by justify view in the buffer, so
    /// a forged high justify must not get there.
    #[test]
    fn swapj_a_future_copy_with_a_forged_justify_is_not_buffered() {
        for p1 in [true, false] {
            let (mut engine, sks, vs, _rx) = swapj_engine(p1);
            let block = B256::repeat_byte(0x77);
            let mut forged = am33_qc(&engine, 4, B256::repeat_byte(0x44), false, &sks, &vs);
            forged.view = 3;
            swapj_send(&mut engine, 7, block, forged, &sks);
            assert!(engine.future_msg_buffer.is_empty(), "p1={p1}");
        }
    }

    /// AM33 (rs self-check): a proposal that arrives after this node timed
    /// the view out does not reset the timed-out phase, so the next timer
    /// expiry is a repeat and `c` is counted once for the view.
    #[test]
    fn am33_a_late_proposal_after_a_timeout_does_not_count_the_view_twice() {
        let (mut engine, sks, _vs, _rx, _log) = am38_engine_at(5);
        engine.on_timeout().unwrap();
        assert_eq!(engine.consecutive_timeouts(), 1);
        assert_eq!(engine.current_phase(), Phase::TimedOut);
        let leader = engine.leader_index_for_view(5);
        let proposal = e7a_native_proposal(5, B256::repeat_byte(0x55), leader, &sks);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        assert_eq!(engine.current_phase(), Phase::TimedOut);
        engine.on_timeout().unwrap();
        assert_eq!(engine.consecutive_timeouts(), 1, "one view, one count");
        assert_eq!(engine.current_view(), 5);
    }

    /// N1: a stale message is dropped without the checks a current one
    /// gets, so nothing it names is reported as authenticated, and a
    /// forged QC in it changes nothing.
    #[test]
    fn n1_a_stale_message_reports_no_binding_it_did_not_verify() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(5);
        let mut forged = build_test_prepare_qc(3, B256::repeat_byte(0x33), &sks, &vs, &[0, 1, 2]);
        forged.block_hash = B256::repeat_byte(0x34);
        engine
            .process_event(ConsensusEvent::Message(am38_timeout(4, 0, forged, &sks)))
            .unwrap();
        assert!(engine.take_verified_block_bindings().is_empty());
        assert_eq!(engine.locked_qc().view, 0);

        // The same forged QC in a current-view Timeout is refused too.
        let mut forged = build_test_prepare_qc(4, B256::repeat_byte(0x44), &sks, &vs, &[0, 1, 2]);
        forged.block_hash = B256::repeat_byte(0x45);
        assert!(
            engine
                .process_event(ConsensusEvent::Message(am38_timeout(5, 0, forged, &sks)))
                .is_err()
        );
        assert!(engine.take_verified_block_bindings().is_empty());
    }

    /// N1: a verified QC is reported once for the outer block pull.
    #[test]
    fn n1_a_verified_timeout_qc_is_reported_as_a_binding() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(5);
        let qc4 = build_test_prepare_qc(4, B256::repeat_byte(0x44), &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(am38_timeout(5, 0, qc4, &sks)))
            .unwrap();
        assert_eq!(
            engine.take_verified_block_bindings(),
            vec![(B256::repeat_byte(0x44), 4)]
        );
        assert!(engine.take_verified_block_bindings().is_empty());
    }

    /// N3: a Timeout of a view this node already left still gives its
    /// verified high QC to the lock (AM38 item 1).
    #[test]
    fn n3_a_late_timeout_high_qc_is_adopted() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(5);
        let qc3 = build_test_prepare_qc(3, B256::repeat_byte(0x33), &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(am38_timeout(4, 0, qc3, &sks)))
            .unwrap();
        assert_eq!(engine.current_view(), 5);
        assert_eq!(engine.locked_qc().view, 3);
        assert_eq!(engine.locked_qc().block_hash, B256::repeat_byte(0x33));
        assert_eq!(
            engine.take_verified_block_bindings(),
            vec![(B256::repeat_byte(0x33), 3)]
        );
    }

    /// N7: a late Proposal's justify and a late PrepareQC are adopted.
    #[test]
    fn n7_a_late_proposal_justify_and_a_late_prepare_qc_are_adopted() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(7);
        let qc4 = build_test_prepare_qc(4, B256::repeat_byte(0x44), &sks, &vs, &[0, 1, 2]);
        let leader = engine.leader_index_for_view(5);
        let msg =
            crate::protocol::quorum::proposal_signing_message(5, &B256::repeat_byte(0x55), &None);
        let late_proposal = Proposal {
            view: 5,
            block_hash: B256::repeat_byte(0x55),
            justify_qc: qc4,
            proposer: leader,
            signature: sks[leader as usize].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        };
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                late_proposal,
            )))
            .unwrap();
        assert_eq!(engine.locked_qc().view, 4);

        let qc5 = build_test_prepare_qc(5, B256::repeat_byte(0x55), &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                PrepareQC {
                    view: 5,
                    block_hash: B256::repeat_byte(0x55),
                    qc: qc5,
                },
            )))
            .unwrap();
        assert_eq!(engine.current_view(), 7);
        assert_eq!(engine.locked_qc().view, 5);
        assert_eq!(engine.locked_qc().block_hash, B256::repeat_byte(0x55));
    }

    /// A Timeout whose sender signature fails is refused, and its high QC is
    /// not used although it would verify.
    #[test]
    fn a_timeout_with_a_bad_sender_signature_does_not_give_its_high_qc() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(5);
        let qc4 = build_test_prepare_qc(4, B256::repeat_byte(0x44), &sks, &vs, &[0, 1, 2]);
        let msg = crate::protocol::quorum::timeout_signing_message(5);
        let forged_sender = ConsensusMessage::Timeout(TimeoutMessage {
            view: 5,
            high_qc: qc4,
            sender: 0,
            signature: sks[1].sign(&msg),
        });
        assert!(
            engine
                .process_event(ConsensusEvent::Message(forged_sender))
                .is_err()
        );
        assert_eq!(engine.locked_qc().view, 0);
        assert!(engine.take_verified_block_bindings().is_empty());
    }

    /// N7 / AM48 1.2: a QC above the current view is never adopted as the
    /// lock in place from a message that is not otherwise processed; it
    /// enters `qc.view + 1`, so the lock stays below the view.
    #[test]
    fn n7_a_qc_above_the_view_enters_its_successor_on_the_late_path() {
        let (mut engine, sks, vs, _rx, _log) = am38_engine_at(5);
        let qc9 = build_test_prepare_qc(9, B256::repeat_byte(0x99), &sks, &vs, &[0, 1, 2]);
        engine.adopt_qc_if_higher(&qc9, true);
        assert_eq!(engine.current_view(), 10);
        assert_eq!(engine.locked_qc().view, 9);
    }

    // ── E7a: no vote after a Timeout ──

    fn e7a_native_proposal(
        view: ViewNumber,
        block_hash: B256,
        proposer: u32,
        sks: &[n42_primitives::BlsSecretKey],
    ) -> Proposal {
        let msg = crate::protocol::quorum::proposal_signing_message(view, &block_hash, &None);
        Proposal {
            view,
            block_hash,
            justify_qc: QuorumCertificate::genesis(),
            proposer,
            signature: sks[proposer as usize].sign(&msg),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        }
    }

    fn e7a_votes(outputs: &[EngineOutput]) -> Vec<(ViewNumber, B256)> {
        outputs
            .iter()
            .filter_map(|o| match o {
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v)) => {
                    Some((v.view, v.block_hash))
                }
                _ => None,
            })
            .collect()
    }

    fn e7a_commit_votes(outputs: &[EngineOutput]) -> usize {
        outputs
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(_))
                )
            })
            .count()
    }

    /// E7a: Timeout(v), then a valid proposal for v: no Round-1 vote. The
    /// same proposal without the timeout is voted on (control).
    #[test]
    fn e7a_no_round1_vote_after_timeout_in_the_view() {
        let block_hash = B256::repeat_byte(0x7A);

        let (mut control, sks, _, mut control_rx) = make_engine(4, 0);
        deliver_proposal(&mut control, e7a_native_proposal(1, block_hash, 1, &sks)).unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| control_rx.try_recv().ok()).collect();
        assert_eq!(e7a_votes(&outputs), vec![(1, block_hash)], "control votes");

        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        engine.on_timeout().unwrap();
        assert_eq!(engine.last_timeout_view(), 1);
        while rx.try_recv().is_ok() {}
        deliver_proposal(&mut engine, e7a_native_proposal(1, block_hash, 1, &sks)).unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(e7a_votes(&outputs).is_empty(), "no vote after Timeout(1)");
        assert_eq!(engine.last_voted_view(), 0);

        // A repeat fire re-broadcasts the Timeout and still no vote follows.
        engine.on_timeout().unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) if t.view == 1
        )));
        assert!(e7a_votes(&outputs).is_empty());
    }

    /// E7a, import-gated path (the CU1 case): the proposal arrives after the
    /// Timeout while its block is still being imported; the import must not
    /// release a vote, and neither may the deferred check.
    #[test]
    fn e7a_import_gated_vote_is_not_released_after_timeout() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        enable_test_h2(&mut engine);
        let block_hash = B256::repeat_byte(0x7B);
        engine.on_timeout().unwrap();
        while rx.try_recv().is_ok() {}

        let proposal = signed_h2_test_proposal(&engine, 1, block_hash, 1, &sks[1]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        engine
            .process_event(ConsensusEvent::BlockImported(block_hash))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            e7a_votes(&outputs).is_empty(),
            "import must not release a vote"
        );
        assert_eq!(engine.last_voted_view(), 0);
    }

    /// E7a covers the CommitVote: a PrepareQC for v after Timeout(v) still
    /// raises the lock, but no R2 vote is signed or persisted.
    #[test]
    fn e7a_no_commit_vote_after_timeout_in_the_view() {
        let block_hash = B256::repeat_byte(0x7C);
        let (mut control, sks, vs, mut control_rx) = make_engine(4, 0);
        let pqc = n42_primitives::consensus::PrepareQC {
            view: 1,
            block_hash,
            qc: build_test_prepare_qc(1, block_hash, &sks, &vs, &[1, 2, 3]),
        };
        control
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                pqc.clone(),
            )))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| control_rx.try_recv().ok()).collect();
        assert_eq!(e7a_commit_votes(&outputs), 1, "control commit-votes");

        let (mut engine, _, _, mut rx) = make_engine(4, 0);
        let log = Arc::new(RecordingVoteLog::default());
        engine.set_vote_log(log.clone());
        engine.on_timeout().unwrap();
        while rx.try_recv().is_ok() {}
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(pqc)))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(
            e7a_commit_votes(&outputs),
            0,
            "no CommitVote after Timeout(1)"
        );
        assert_eq!(engine.locked_qc().view, 1, "the lock still moves");
        assert_eq!(engine.last_commit_voted_view(), 0);
        assert_eq!(*log.0.lock().unwrap(), ["timeout:1"]);
    }

    /// E7a durability: the timeout view is journalled before every Timeout
    /// broadcast, the first and each repeat. The back-off count the first
    /// (counted) expiry raised is journalled once, before the watermark.
    #[test]
    fn e7a_timeout_is_journalled_before_broadcast() {
        let (mut engine, _, _, rx) = make_engine(4, 0);
        let log = Arc::new(OrderingVoteLog::new(rx, true));
        engine.set_vote_log(log.clone());
        engine.on_timeout().unwrap();
        engine.on_timeout().unwrap();
        assert_eq!(
            log.events(),
            [
                "count:1:1",
                "timeout:1",
                "out:timeout:1",
                "timeout:1",
                "out:timeout:1"
            ]
        );
        assert_eq!(engine.consecutive_timeouts(), 1, "a repeat does not count");
        assert_eq!(engine.counted_timeout_view(), 1);
    }

    /// The AM42 announce does not count toward `c`, so it journals no count;
    /// a timer expiry after it is a repeat and journals none either.
    #[test]
    fn timeout_count_announce_journals_no_count() {
        let (mut engine, _, _, rx) = make_engine(4, 0);
        let log = Arc::new(OrderingVoteLog::new(rx, true));
        engine.set_vote_log(log.clone());
        engine.announce_timeout().unwrap();
        engine.on_timeout().unwrap();
        assert_eq!(
            log.events(),
            ["timeout:1", "out:timeout:1", "timeout:1", "out:timeout:1"]
        );
        assert_eq!(engine.consecutive_timeouts(), 0);
        assert_eq!(engine.counted_timeout_view(), 0);
    }

    /// A recovered engine at view 5 with the snapshot's c = 2.
    fn timeout_count_recovered_engine() -> (ConsensusEngine, Arc<OrderingVoteLog>) {
        let (_fresh, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, output_rx) = mpsc::channel(64);
        let log = Arc::new(OrderingVoteLog::new(output_rx, true));
        let engine = ConsensusEngine::with_recovered_state_and_vote_log(
            0,
            sks[0].clone(),
            EpochManager::new(vs),
            60_000,
            120_000,
            output_tx,
            5,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            2,
            0,
            0,
            log.clone(),
        );
        (engine, log)
    }

    /// Restart rules: the journal's count wins only when newer than the
    /// snapshot's count and not below the restored view; it is capped at
    /// 128 and re-arms the view timer.
    #[test]
    fn timeout_count_restore_prefers_the_newer_record() {
        // Timeout(5) journalled c = 3 after the snapshot entered view 5 with
        // c = 2 (its count reflects view 4's expiry).
        let (mut engine, _log) = timeout_count_recovered_engine();
        assert!(engine.restore_timeout_count(Some(4), Some((5, 3))));
        assert_eq!(engine.consecutive_timeouts(), 3);
        assert_eq!(engine.counted_timeout_view(), 5);
        assert_eq!(
            engine.pacemaker().armed_timeout(),
            engine.pacemaker().timeout_duration(3)
        );

        // A snapshot written after the expiry (graceful stop, commit) already
        // reflects it: its count stays, even when a commit lowered it.
        let (mut engine, _log) = timeout_count_recovered_engine();
        assert!(!engine.restore_timeout_count(Some(5), Some((5, 3))));
        assert_eq!(engine.consecutive_timeouts(), 2);
        assert_eq!(engine.counted_timeout_view(), 5);

        // A record below the restored view is stale (an older-format
        // snapshot without the count view).
        let (mut engine, _log) = timeout_count_recovered_engine();
        assert!(!engine.restore_timeout_count(Some(0), Some((4, 9))));
        assert_eq!(engine.consecutive_timeouts(), 2);

        // No record: the snapshot's count.
        let (mut engine, _log) = timeout_count_recovered_engine();
        assert!(!engine.restore_timeout_count(Some(0), None));
        assert_eq!(engine.consecutive_timeouts(), 2);

        // Capped like the snapshot's count.
        let (mut engine, _log) = timeout_count_recovered_engine();
        assert!(engine.restore_timeout_count(Some(0), Some((5, 1_000))));
        assert_eq!(engine.consecutive_timeouts(), 128);
    }

    /// After a restore from the journal, a repeat Timeout in the same view
    /// journals nothing new; a new counted expiry journals its new count.
    #[test]
    fn timeout_count_after_restore_journals_only_changed_counts() {
        let (mut engine, log) = timeout_count_recovered_engine();
        assert!(engine.restore_timeout_count(Some(4), Some((5, 3))));
        // The restart's AM42 start entry announces Timeout(5): no count.
        engine.announce_timeout().unwrap();
        // The timer then fires: a repeat, no count.
        engine.on_timeout().unwrap();
        assert_eq!(engine.consecutive_timeouts(), 3);
        assert_eq!(
            log.events(),
            ["timeout:5", "out:timeout:5", "timeout:5", "out:timeout:5"]
        );

        // Without the announce, the restarted view's first expiry counts
        // and its count (4) is journalled before the watermark.
        let (mut engine, log) = timeout_count_recovered_engine();
        assert!(engine.restore_timeout_count(Some(4), Some((5, 3))));
        engine.on_timeout().unwrap();
        assert_eq!(engine.consecutive_timeouts(), 4);
        assert_eq!(log.events(), ["count:5:4", "timeout:5", "out:timeout:5"]);
    }

    /// A vote log whose back-off count write fails while `fail` is set.
    #[derive(Debug, Default)]
    struct FailingCountLog {
        fail: std::sync::atomic::AtomicBool,
        events: std::sync::Mutex<Vec<String>>,
    }

    impl VoteLogWriter for FailingCountLog {
        fn record_vote(&self, view: u64) -> ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("vote:{view}"));
            Ok(())
        }

        fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("commit:{view}"));
            Ok(())
        }

        fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("timeout:{view}"));
            Ok(())
        }

        fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
            self.events.lock().unwrap().push(format!("floor:{view}"));
            Ok(())
        }

        fn record_timeout_count(&self, view: u64, count: u32) -> ConsensusResult<()> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("count-failed:{view}:{count}"));
                return Err(ConsensusError::VoteLogFsync("injected".into()));
            }
            self.events
                .lock()
                .unwrap()
                .push(format!("count:{view}:{count}"));
            Ok(())
        }
    }

    /// A failed count write is logged and never blocks the Timeout: the
    /// watermark is still written and the Timeout broadcast. The count stays
    /// unmarked, so a repeat retries it; once it succeeds it is marked and
    /// later repeats write nothing.
    #[test]
    fn timeout_count_write_failure_does_not_block_the_timeout() {
        let (mut engine, _, _, mut rx) = make_engine(4, 0);
        let log = Arc::new(FailingCountLog::default());
        log.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        engine.set_vote_log(log.clone());
        let broadcasts = |rx: &mut mpsc::Receiver<EngineOutput>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|o| {
                    matches!(
                        o,
                        EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) if t.view == 1
                    )
                })
                .count()
        };

        engine.on_timeout().unwrap();
        assert_eq!(broadcasts(&mut rx), 1, "the Timeout left the node");
        assert_eq!(engine.last_timeout_view(), 1);
        assert_eq!(engine.consecutive_timeouts(), 1);
        assert!(engine.round_state.count_needs_journal(1), "not marked");

        // Repeat while still failing: retried, Timeout sent again.
        engine.on_timeout().unwrap();
        assert_eq!(broadcasts(&mut rx), 1);
        assert!(engine.round_state.count_needs_journal(1));

        // Repeat after the fault clears: written and marked.
        log.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        engine.on_timeout().unwrap();
        assert_eq!(broadcasts(&mut rx), 1);
        assert!(!engine.round_state.count_needs_journal(1));

        // A further repeat writes no count.
        engine.on_timeout().unwrap();
        assert_eq!(broadcasts(&mut rx), 1);
        assert_eq!(engine.consecutive_timeouts(), 1, "repeats do not count");
        assert_eq!(
            *log.events.lock().unwrap(),
            [
                "count-failed:1:1",
                "timeout:1",
                "count-failed:1:1",
                "timeout:1",
                "count:1:1",
                "timeout:1",
                "timeout:1"
            ]
        );
    }

    /// A fresh start (no snapshot) ignores a leftover timeout-count record:
    /// c stays 0 and the view is armed at the base timeout.
    #[test]
    fn timeout_count_without_a_snapshot_ignores_a_leftover_record() {
        let (mut engine, _, _, _rx) = make_engine(4, 0);
        let base = engine.pacemaker().timeout_duration(0);
        assert!(!engine.restore_timeout_count(None, Some((1, 50))));
        assert_eq!(engine.consecutive_timeouts(), 0);
        assert_eq!(engine.counted_timeout_view(), 0);
        assert_eq!(engine.pacemaker().armed_timeout(), base);
        // The same record next to a snapshot at view 1 would be taken.
        let (mut engine, _, _, _rx) = make_engine(4, 0);
        assert!(engine.restore_timeout_count(Some(0), Some((1, 50))));
        assert_eq!(engine.consecutive_timeouts(), 50);
    }

    /// E7a restart: an engine restored with the journalled timeout view
    /// refuses the R1 vote, the CommitVote and its own proposal in that view.
    #[test]
    fn e7a_restored_timeout_floor_refuses_votes_and_proposal() {
        let (_fresh, sks, vs, _fresh_rx) = make_engine(4, 0);
        let restore = |index: u32| {
            let (output_tx, output_rx) = mpsc::channel(64);
            let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
                index,
                sks[index as usize].clone(),
                EpochManager::new(vs.clone()),
                60_000,
                120_000,
                output_tx,
                1,
                QuorumCertificate::genesis(),
                QuorumCertificate::genesis(),
                0,
                0,
                0,
                Arc::new(NoopVoteLog),
            );
            engine.set_timeout_floor(1);
            (engine, output_rx)
        };

        let block_hash = B256::repeat_byte(0x7D);
        let (mut follower, mut rx) = restore(0);
        assert_eq!(follower.last_timeout_view(), 1);
        follower
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                e7a_native_proposal(1, block_hash, 1, &sks),
            )))
            .unwrap();
        follower
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 1,
                    block_hash,
                    qc: build_test_prepare_qc(1, block_hash, &sks, &vs, &[1, 2, 3]),
                },
            )))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(e7a_votes(&outputs).is_empty());
        assert_eq!(e7a_commit_votes(&outputs), 0);

        let (mut leader, mut rx) = restore(1);
        leader
            .process_event(ConsensusEvent::BlockReady(block_hash, None))
            .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(!outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
        )));
        assert_eq!(leader.last_voted_view(), 0);
    }

    /// E7a only covers views at or below the timeout: after a TC for v the
    /// node votes in v + 1 as usual.
    #[test]
    fn e7a_votes_in_the_next_view_after_a_tc() {
        use crate::protocol::quorum::timeout_signing_message;
        use n42_primitives::consensus::TimeoutMessage;

        // Node 0 is a follower in views 1 and 2; with its own timeout and two
        // more it holds a TC(1).
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        engine.on_timeout().unwrap();
        for sender in [1u32, 2] {
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                    TimeoutMessage {
                        view: 1,
                        high_qc: QuorumCertificate::genesis(),
                        sender,
                        signature: sks[sender as usize].sign(&timeout_signing_message(1)),
                    },
                )))
                .unwrap();
        }
        assert_eq!(engine.current_view(), 2, "TC(1) moves the node to view 2");
        assert_eq!(engine.last_timeout_view(), 1);
        while rx.try_recv().is_ok() {}

        let leader = engine.current_leader_index();
        let block_hash = B256::repeat_byte(0x7E);
        deliver_proposal(
            &mut engine,
            e7a_native_proposal(2, block_hash, leader, &sks),
        )
        .unwrap();
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(e7a_votes(&outputs), vec![(2, block_hash)]);
        assert_eq!(engine.last_voted_view(), 2);
    }

    // ── AM42: rejoin view sync ──

    fn am42_timeouts(outputs: &[EngineOutput]) -> Vec<ViewNumber> {
        outputs
            .iter()
            .filter_map(|o| match o {
                EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) => Some(t.view),
                _ => None,
            })
            .collect()
    }

    fn drain(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<EngineOutput> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// A restored consecutive-timeout count is capped at 128, and the first
    /// view timer (at construction and at the AM42 start entry) is armed with
    /// the capped count; a return from catch-up still arms the base timeout.
    #[test]
    fn restored_consecutive_timeouts_are_capped_and_arm_the_first_timer() {
        let (base, max) = (12_000, 60_000);
        let (_fresh, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, _rx) = mpsc::channel(64);
        let mut engine = ConsensusEngine::with_recovered_state(
            0,
            sks[0].clone(),
            EpochManager::new(vs),
            base,
            max,
            output_tx,
            5,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            1_000,
            0,
        );
        assert_eq!(engine.consecutive_timeouts(), 128);
        let capped = engine.pacemaker().timeout_duration(128);
        assert_eq!(capped, std::time::Duration::from_millis(max));
        assert_eq!(engine.pacemaker().armed_timeout(), capped);

        engine.enter_live_at_start(false).unwrap();
        assert_eq!(engine.consecutive_timeouts(), 128);
        assert_eq!(engine.pacemaker().armed_timeout(), capped);

        engine.enter_live(false).unwrap();
        assert_eq!(
            engine.pacemaker().armed_timeout(),
            std::time::Duration::from_millis(base)
        );
        assert_eq!(engine.consecutive_timeouts(), 128, "c is kept");
    }

    /// Restart announce at once: a node that signed Timeout(v) before a
    /// restart into v (vote-log watermark = v) re-sends Timeout(v) at the
    /// start entry, even when it had voted in v before timing out; the
    /// count `c` is unchanged and the timer is the base (Profile 1). Without the
    /// watermark the vote stands and nothing is sent.
    #[test]
    fn start_entry_resends_a_journalled_timeout_at_once() {
        let (base, max) = chain94_effective_timers();
        for journalled in [true, false] {
            let (_, sks, vs, _rx0) = am33_engine(4, 0, (base, max), 0, 1, true);
            let (output_tx, mut rx) = mpsc::channel(64);
            let view = 3;
            let mut engine = ConsensusEngine::with_recovered_state(
                0,
                sks[0].clone(),
                EpochManager::new(vs),
                base,
                max,
                output_tx,
                view,
                QuorumCertificate::genesis(),
                QuorumCertificate::genesis(),
                2,
                view, // voted in v before the restart
            );
            enable_test_h2(&mut engine);
            engine.set_vote_rules(crate::VoteRules::PROFILE1);
            if journalled {
                engine.set_timeout_floor(view);
            }
            let entry = engine.enter_live_at_start(false).expect("start entry");
            let sent = am33_timeouts_sent(&mut rx, view);
            if journalled {
                assert_eq!(entry, crate::RejoinEntry::TimedOut);
                assert_eq!(sent, 1, "Timeout(v) re-sent at once");
            } else {
                assert_eq!(entry, crate::RejoinEntry::Voted);
                assert_eq!(sent, 0);
            }
            assert_eq!(engine.current_view(), view);
            assert_eq!(engine.consecutive_timeouts(), 2, "c unchanged");
            assert_eq!(
                engine.pacemaker().armed_timeout(),
                engine.pacemaker().timeout_duration(0),
                "the base, not timeout(c)"
            );
        }
    }

    /// S1: a restart into view V below the journalled Timeout view S (a
    /// stale snapshot) signs no Timeout(V), neither at the start entry nor
    /// through the AM42 announce, and the watermark stays S.
    #[test]
    fn start_entry_below_a_journalled_timeout_signs_nothing() {
        let (base, max) = chain94_effective_timers();
        let (_, sks, vs, _rx0) = am33_engine(4, 0, (base, max), 0, 1, true);
        let (output_tx, mut rx) = mpsc::channel(64);
        let (view, signed) = (3, 5);
        let mut engine = ConsensusEngine::with_recovered_state(
            0,
            sks[0].clone(),
            EpochManager::new(vs),
            base,
            max,
            output_tx,
            view,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            2,
            0,
        );
        enable_test_h2(&mut engine);
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
        engine.set_timeout_floor(signed);
        assert_eq!(
            engine.enter_live_at_start(false).expect("start entry"),
            crate::RejoinEntry::BelowJournalledTimeout
        );
        assert_eq!(
            engine.announce_timeout().expect("announce"),
            crate::RejoinEntry::Silent
        );
        let sent = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|output| {
                matches!(
                    output,
                    EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(_))
                )
            })
            .count();
        assert_eq!(sent, 0, "no Timeout signed below view {signed}");
        assert_eq!(engine.round_state.last_timeout_view(), signed);
        assert_eq!(engine.current_view(), view);
        assert_eq!(engine.consecutive_timeouts(), 2);

        // SF1(a): timer expiries in the view sign nothing either, keep c and
        // re-arm the timer (the repeat interval, base on Profile 1).
        for _ in 0..3 {
            engine.on_timeout().expect("timer expiry");
            assert_eq!(am33_timeouts_sent(&mut rx, view), 0);
            assert_eq!(engine.consecutive_timeouts(), 2, "c unchanged");
            assert_eq!(am33_ms(engine.pacemaker().armed_timeout()), base);
        }
        assert_eq!(engine.round_state.last_timeout_view(), signed);
        assert_eq!(engine.current_view(), view);
    }

    /// The guard is Profile 1's: a native engine (no view-cert pull) below
    /// its journalled Timeout still signs Timeout(V) when its timer expires,
    /// so a whole-set restart below the journal can still form a TC.
    #[test]
    fn native_timer_below_a_journalled_timeout_still_signs() {
        let (_, sks, vs, _rx0) = am33_engine(4, 0, (6000, 30_000), 0, 1, false);
        let (output_tx, mut rx) = mpsc::channel(64);
        let (view, signed) = (3, 5);
        let mut engine = ConsensusEngine::with_recovered_state(
            0,
            sks[0].clone(),
            EpochManager::new(vs),
            6000,
            30_000,
            output_tx,
            view,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            0,
            0,
        );
        engine.set_vote_rules(crate::VoteRules::TODAY);
        engine.set_timeout_floor(signed);
        engine.on_timeout().expect("timer expiry");
        assert_eq!(am33_timeouts_sent(&mut rx, view), 1, "Timeout(V) signed");
        assert_eq!(engine.consecutive_timeouts(), 1);
    }

    /// AM42 item 1, order (a)-(c): the timer restarts at base, the standing
    /// proposal whose block finished importing during catch-up is voted, and
    /// no Timeout follows because a vote was cast.
    #[test]
    fn am42_entry_votes_on_the_standing_proposal_and_sends_no_timeout() {
        let (_fresh, sks, vs, _fresh_rx) = make_engine(4, 0);
        let (output_tx, mut rx) = mpsc::channel(64);
        let mut engine = ConsensusEngine::with_recovered_state(
            0,
            sks[0].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            1,
            QuorumCertificate::genesis(),
            QuorumCertificate::genesis(),
            4,
            0,
        );
        enable_test_h2(&mut engine);
        engine.pacemaker.reset_for_view(1, 4);
        let base = engine.pacemaker().timeout_duration(0);
        assert!(engine.pacemaker().armed_timeout() > base, "backed off");

        engine.set_catching_up(true);
        let block_hash = B256::repeat_byte(0x42);
        let proposal = signed_h2_test_proposal(&engine, 1, block_hash, 1, &sks[1]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash,
                parent_hash: TEST_H2_GENESIS,
            })
            .unwrap();
        assert!(e7a_votes(&drain(&mut rx)).is_empty(), "no vote in catch-up");

        assert_eq!(engine.enter_live(false).unwrap(), crate::RejoinEntry::Voted);
        assert_eq!(
            engine.pacemaker().armed_timeout(),
            base,
            "(a) timer at base"
        );
        assert_eq!(engine.consecutive_timeouts(), 4, "c is kept");
        let outputs = drain(&mut rx);
        assert_eq!(e7a_votes(&outputs), vec![(1, block_hash)], "(b) vote");
        assert!(
            am42_timeouts(&outputs).is_empty(),
            "(c) no Timeout after a vote"
        );
        assert!(!engine.is_catching_up());
    }

    /// AM42 item 1 (c): nothing to vote on, so Timeout(v) goes out at once,
    /// without counting toward the back-off; E7a then holds for v.
    #[test]
    fn am42_entry_without_a_vote_times_out_at_once() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        engine.set_catching_up(true);
        assert_eq!(
            engine.enter_live(false).unwrap(),
            crate::RejoinEntry::TimedOut
        );
        assert_eq!(am42_timeouts(&drain(&mut rx)), vec![1]);
        assert_eq!(engine.consecutive_timeouts(), 0, "not a timer expiry");
        assert_eq!(engine.last_timeout_view(), 1);
        assert_eq!(engine.current_phase(), Phase::TimedOut);

        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                e7a_native_proposal(1, B256::repeat_byte(0x43), 1, &sks),
            )))
            .unwrap();
        assert!(
            e7a_votes(&drain(&mut rx)).is_empty(),
            "E7a after the announce"
        );
    }

    /// AM42 item 1 (b): a standing proposal whose block is still executing
    /// is not given up; its import releases the vote.
    #[test]
    fn am42_entry_waits_for_an_executing_standing_proposal() {
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        enable_test_h2(&mut engine);
        engine.set_catching_up(true);
        let block_hash = B256::repeat_byte(0x44);
        let proposal = signed_h2_test_proposal(&engine, 1, block_hash, 1, &sks[1]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        assert_eq!(
            engine.enter_live(false).unwrap(),
            crate::RejoinEntry::AwaitingProposal
        );
        assert!(am42_timeouts(&drain(&mut rx)).is_empty());
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash,
                parent_hash: TEST_H2_GENESIS,
            })
            .unwrap();
        assert_eq!(e7a_votes(&drain(&mut rx)), vec![(1, block_hash)]);
    }

    /// AM42 item 1: a leader that will build sends no Timeout at entry; its
    /// proposal carries the self-vote.
    #[test]
    fn am42_entry_of_a_leader_that_builds_sends_no_timeout() {
        let (mut engine, _, _, mut rx) = make_engine(4, 1);
        assert!(engine.is_current_leader());
        assert_eq!(
            engine.enter_live(true).unwrap(),
            crate::RejoinEntry::LeaderBuilds
        );
        assert!(am42_timeouts(&drain(&mut rx)).is_empty());
    }

    /// AM42 item 1: in catch-up neither R1 nor R2 votes go out; Timeouts do.
    #[test]
    fn am42_no_votes_during_catchup_but_timeouts_go_out() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        enable_test_h2(&mut engine);
        engine.set_catching_up(true);
        let block_hash = B256::repeat_byte(0x45);
        let proposal = signed_h2_test_proposal(&engine, 1, block_hash, 1, &sks[1]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        engine
            .process_event(ConsensusEvent::BlockImported(block_hash))
            .unwrap();
        let mut collector = crate::protocol::quorum::VoteCollector::new(1, block_hash, vs.len());
        let message = engine.signing_profile.vote_message(1, block_hash);
        for i in [1u32, 2, 3] {
            collector
                .add_vote(i, engine.signing_profile.sign(&sks[i as usize], &message))
                .unwrap();
        }
        let qc = collector
            .build_qc_with_profile_message(&vs, &message, engine.signing_profile)
            .unwrap();
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 1,
                    block_hash,
                    qc,
                },
            )))
            .unwrap();
        let outputs = drain(&mut rx);
        assert!(e7a_votes(&outputs).is_empty(), "no R1 vote in catch-up");
        assert_eq!(e7a_commit_votes(&outputs), 0, "no CommitVote in catch-up");
        assert_eq!(engine.locked_qc().view, 1, "the lock still moves");

        engine.on_timeout().unwrap();
        assert_eq!(am42_timeouts(&drain(&mut rx)), vec![1]);
    }

    /// AM5: validator changes attached to a synced block are refused on
    /// Profile 1 (nothing signed on H2-v4 binds them); nothing is staged or
    /// left pending. An empty list is not an error. Off Profile 1 the same
    /// changes stage the next epoch's set as before.
    #[test]
    fn profile1_refuses_validator_changes_from_sync() {
        let changes = vec![n42_primitives::consensus::ValidatorChange::Add {
            address: Address::with_last_byte(0x40),
            bls_public_key: n42_primitives::BlsSecretKey::key_gen(&[0x93; 32])
                .unwrap()
                .public_key(),
            p2p_peer_id: None,
        }];
        for profile1 in [true, false] {
            let (mut engine, _sks, vs, _rx) = make_engine(5, 0);
            *engine.epoch_manager_mut() = EpochManager::with_epoch_length(vs, 10);
            if profile1 {
                engine.set_vote_rules(crate::VoteRules::PROFILE1);
                engine.epoch_manager_mut().set_fixed_membership(true);
            }
            engine
                .apply_validator_changes_from_sync(&[])
                .expect("an empty list");
            let result = engine.apply_validator_changes_from_sync(&changes);
            if profile1 {
                assert!(matches!(
                    result,
                    Err(ConsensusError::H2V4ValidatorChangesUnsupported)
                ));
                assert!(!engine.epoch_manager().has_staged_next());
                assert!(!engine.epoch_manager().has_pending_changes());
                assert_eq!(engine.epoch_manager().validator_set_for_view(11).len(), 5);
            } else {
                result.expect("staged off Profile 1");
                assert!(engine.epoch_manager().has_staged_next());
                assert_eq!(engine.epoch_manager().validator_set_for_view(11).len(), 6);
            }
        }
    }

    /// AM42 item 4: a leader that cannot build at its own view times out at
    /// once instead of skipping the view silently.
    #[test]
    fn am42_leader_behind_times_out_at_once() {
        let (mut engine, _, _, mut rx) = make_engine(4, 1);
        assert!(engine.is_current_leader());
        assert_eq!(
            engine.announce_timeout().unwrap(),
            crate::RejoinEntry::TimedOut
        );
        let outputs = drain(&mut rx);
        assert_eq!(am42_timeouts(&outputs), vec![1]);
        assert!(!outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
        )));
        // Repeat: the same Timeout again, still no back-off.
        engine.announce_timeout().unwrap();
        assert_eq!(am42_timeouts(&drain(&mut rx)), vec![1]);
        assert_eq!(engine.consecutive_timeouts(), 0);
    }

    /// AM42 item 5: this node's own Timeout that completes the TC and moves
    /// the view is still emitted, naming the view it was signed for. With
    /// four validators the second Timeout is f+1, so the own Timeout comes
    /// from the AM33(b) join and completes TC(1).
    #[test]
    fn am42_own_timeout_that_completes_a_tc_is_still_published() {
        use crate::protocol::quorum::timeout_signing_message;
        let (mut engine, sks, _, mut rx) = make_engine(4, 2);
        let timeout = |sender: u32| {
            ConsensusEvent::Message(ConsensusMessage::Timeout(TimeoutMessage {
                view: 1,
                high_qc: QuorumCertificate::genesis(),
                sender,
                signature: sks[sender as usize].sign(&timeout_signing_message(1)),
            }))
        };
        engine.process_event(timeout(0)).unwrap();
        assert_eq!(engine.current_view(), 1, "one timeout forms no TC");
        drain(&mut rx);

        engine.process_event(timeout(1)).unwrap();
        assert_eq!(engine.current_view(), 2, "own Timeout completed TC(1)");
        let outputs = drain(&mut rx);
        let own = outputs
            .iter()
            .position(|o| {
                matches!(o,
                EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t))
                    if t.view == 1 && t.sender == 2)
            })
            .expect("own Timeout(1) published after the view moved");
        let new_view = outputs
            .iter()
            .position(|o| {
                matches!(
                    o,
                    EngineOutput::BroadcastMessage(ConsensusMessage::NewView(_))
                )
            })
            .expect("NewView for view 2");
        assert!(own < new_view, "the Timeout leaves before the NewView");
    }

    // ── AM43 interim: operator floor or abstain ──

    /// A start without its journal and without the operator floor signs nothing
    /// (ruling 52 (h)): no vote (R1 or R2), no proposal, no Timeout.
    #[test]
    fn am43_abstaining_node_signs_nothing() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        assert!(engine.is_abstaining());
        let block_hash = B256::repeat_byte(0x46);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                e7a_native_proposal(1, block_hash, 1, &sks),
            )))
            .unwrap();
        let qc = build_test_prepare_qc(1, block_hash, &sks, &vs, &[1, 2, 3]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 1,
                    block_hash,
                    qc,
                },
            )))
            .unwrap();
        let outputs = drain(&mut rx);
        assert!(e7a_votes(&outputs).is_empty(), "no R1 vote");
        assert_eq!(e7a_commit_votes(&outputs), 0, "no CommitVote");

        // Its timer, the repeat, the AM42 announce, and a join by f+1 others.
        engine.on_timeout().unwrap();
        engine.on_timeout().unwrap();
        assert_eq!(
            engine.announce_timeout().unwrap(),
            crate::protocol::RejoinEntry::Silent
        );
        assert_eq!(am42_timeouts(&drain(&mut rx)), Vec::<u64>::new());
        assert_eq!(engine.signed_watermark(), 0);
        assert!(
            engine
                .sign_consensus_message(super::super::own_signature::Signs::Timeout(1), b"any")
                .is_err()
        );

        // Leader of a later view: no proposal either.
        let (mut leader, _, _, mut rx) = make_engine(4, 1);
        leader.allow_floor_from_reports();
        leader.abstain_without_vote_floor();
        leader
            .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0x47), None))
            .unwrap();
        assert!(!drain(&mut rx).iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
        )));
    }

    /// AM43 interim: with the operator floor K the node votes only above K,
    /// and as leader proposes only above K.
    #[test]
    fn am43_operator_floor_votes_only_above_it() {
        let propose = |engine: &mut ConsensusEngine, rx: &mut mpsc::Receiver<EngineOutput>| {
            engine
                .process_event(ConsensusEvent::BlockReady(B256::repeat_byte(0x47), None))
                .unwrap();
            drain(rx).iter().any(|o| {
                matches!(
                    o,
                    EngineOutput::BroadcastMessage(ConsensusMessage::Proposal(_))
                )
            })
        };
        let block_hash = B256::repeat_byte(0x48);
        // K = 1: no vote in view 1.
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        engine.set_vote_floor(1);
        deliver_proposal(&mut engine, e7a_native_proposal(1, block_hash, 1, &sks)).unwrap();
        assert!(e7a_votes(&drain(&mut rx)).is_empty(), "no vote at K");
        // K = 0: votes in view 1.
        let (mut engine, sks, _, mut rx) = make_engine(4, 0);
        engine.set_vote_floor(0);
        deliver_proposal(&mut engine, e7a_native_proposal(1, block_hash, 1, &sks)).unwrap();
        assert_eq!(
            e7a_votes(&drain(&mut rx)),
            vec![(1, block_hash)],
            "votes above K"
        );
        // Leader: no proposal at K, proposes above it.
        let (mut engine, _, _, mut rx) = make_engine(4, 1);
        engine.set_vote_floor(1);
        assert!(!propose(&mut engine, &mut rx), "no proposal at K");
        let (mut engine, _, _, mut rx) = make_engine(4, 1);
        engine.set_vote_floor(0);
        assert!(propose(&mut engine, &mut rx), "proposes above K");
    }

    /// The floor is only raised: a lower value leaves the higher one.
    #[test]
    fn am43_vote_floor_is_never_lowered() {
        let (mut engine, _, _, _rx) = make_engine(4, 0);
        engine.set_vote_floor(15);
        engine.set_vote_floor(4);
        assert_eq!(engine.vote_floor(), 15);
    }

    /// The Decide of `view` for a block that is here.
    fn commit_with_block(
        engine: &mut ConsensusEngine,
        view: u64,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
    ) {
        let block_hash = B256::repeat_byte(view as u8);
        engine
            .process_event(ConsensusEvent::BlockImported(block_hash))
            .unwrap();
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
                n42_primitives::consensus::Decide {
                    view,
                    block_hash,
                    commit_qc: build_test_commit_qc(view, block_hash, sks, vs, &[0, 1, 2]),
                    validator_changes_hash: B256::ZERO,
                },
            )))
            .unwrap();
    }

    /// Ruling 52 (h): the floor from view reports ends nothing by itself. The
    /// commit above it does: its block, then the lock, then the floor are
    /// written. No later round changes the floor then.
    #[test]
    fn v14_1_a_commit_above_the_collected_floor_ends_the_abstention() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 3);
        let log = Arc::new(RecordingVoteLog::default());
        engine.set_vote_log(log.clone());
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        assert_eq!(engine.adopt_view_report_floor(2).unwrap(), Some(2));
        commit_with_block(&mut engine, 2, &sks, &vs);
        assert!(engine.is_abstaining(), "a commit at the floor");
        // A later round with a higher floor; a lower one changes nothing.
        assert_eq!(engine.adopt_view_report_floor(9).unwrap(), Some(9));
        assert_eq!(engine.adopt_view_report_floor(4).unwrap(), Some(9));
        commit_with_block(&mut engine, 9, &sks, &vs);
        assert!(engine.is_abstaining());
        assert_eq!(engine.vote_floor(), 0);
        assert!(!log.0.lock().unwrap().iter().any(|call| call.starts_with("floor")));

        log.0.lock().unwrap().clear();
        commit_with_block(&mut engine, 10, &sks, &vs);
        assert!(!engine.is_abstaining());
        // The member is in 11 since before it could sign.
        assert_eq!(engine.vote_floor(), 11);
        assert_eq!(engine.locked_qc().view, 10);
        let calls = log.0.lock().unwrap().clone();
        let at = |call: &str| calls.iter().position(|c| c == call).unwrap();
        assert!(at("block:10") < at("floor:11"), "{calls:?}");
        assert!(at("lock:10") < at("floor:11"), "{calls:?}");
        assert_eq!(engine.adopt_view_report_floor(50).unwrap(), None);
        assert_eq!(engine.vote_floor(), 11);
    }

    /// An engine told that messages wait outside shows that the end is due and
    /// makes it when asked, over all that it has seen by then.
    #[test]
    fn the_abstention_ends_when_asked_over_what_was_handled() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 3);
        engine.wait_for_arrived_messages();
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.adopt_view_report_floor(2).unwrap();
        assert!(!engine.end_abstention(), "no commit yet");
        commit_with_block(&mut engine, 5, &sks, &vs);
        assert!(engine.is_abstaining() && engine.abstention_end_due());
        assert_eq!(engine.vote_floor(), 0);

        // An own vote above the commit: the end is not due any more.
        engine.note_own_signed_view(8);
        assert!(!engine.abstention_end_due());
        assert!(!engine.end_abstention());
        commit_with_block(&mut engine, 8, &sks, &vs);
        assert!(!engine.abstention_end_due(), "a commit at the vote");
        commit_with_block(&mut engine, 9, &sks, &vs);
        assert!(engine.abstention_end_due());
        // Whatever kind it is: a Timeout may stand beside a vote that did not come back.
        engine.note_own_signed_view(30);
        engine.note_own_signed_view(12);
        assert!(!engine.end_abstention());
        commit_with_block(&mut engine, 31, &sks, &vs);
        assert!(engine.end_abstention());
        assert_eq!(engine.vote_floor(), 32);
        assert_eq!(engine.own_key_base(), 32);
    }

    /// The certificates of a message that is refused or only buffered count: a
    /// Proposal's PrepareQC, and the QC beside a false signature. The member
    /// does not vote in the view that they lead to.
    #[test]
    fn a_carried_certificate_is_covered_whatever_becomes_of_its_message() {
        for (view, good) in [(22, true), (30, true), (30, false)] {
            let (mut engine, sks, vs, mut rx) = make_engine(4, 3);
            engine.allow_floor_from_reports();
            engine.abstain_without_vote_floor();
            engine.adopt_view_report_floor(2).unwrap();
            let carried =
                build_test_prepare_qc(view - 1, B256::repeat_byte(7), &sks, &vs, &[0, 1, 2]);
            let leader = (view % 4) as u32;
            let mut proposal = e7a_native_proposal(view, B256::repeat_byte(8), leader, &sks);
            proposal.prepare_qc = Some(carried);
            if !good {
                proposal.signature = sks[3].sign(b"other");
            }
            let _ = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )));
            commit_with_block(&mut engine, 5, &sks, &vs);
            assert!(!engine.is_abstaining());
            assert_eq!(engine.vote_floor(), view);
            drain(&mut rx);
            let again = e7a_native_proposal(view, B256::repeat_byte(9), leader, &sks);
            let _ = deliver_proposal(&mut engine, again);
            assert!(e7a_votes(&drain(&mut rx)).is_empty());
        }
    }

    /// Each message that the member's own key signed is noted, one with a false
    /// signature or of another member is not.
    #[test]
    fn a_message_of_the_own_key_is_noted() {
        use crate::protocol::quorum::{
            commit_signing_message, newview_signing_message, proposal_signing_message,
            signing_message, timeout_signing_message,
        };
        let block_hash = B256::repeat_byte(8);
        // Member 3 leads view 31.
        let (view, me) = (31u64, 3u32);
        let run = |kind: usize, key: usize| {
            let (mut engine, sks, vs, _rx) = make_engine(4, me);
            engine.allow_floor_from_reports();
            engine.abstain_without_vote_floor();
            engine.adopt_view_report_floor(2).unwrap();
            let sign = |message: &[u8]| sks[key].sign(message);
            let message = match kind {
                0 => ConsensusMessage::Vote(Vote {
                    view,
                    block_hash,
                    voter: me,
                    signature: sign(&signing_message(view, &block_hash)),
                }),
                1 => ConsensusMessage::CommitVote(CommitVote {
                    view,
                    block_hash,
                    voter: me,
                    signature: sign(&commit_signing_message(view, &block_hash, &B256::ZERO)),
                }),
                2 => {
                    let mut proposal = e7a_native_proposal(view, block_hash, me, &sks);
                    proposal.signature = sign(&proposal_signing_message(view, &block_hash, &None));
                    ConsensusMessage::Proposal(proposal)
                }
                3 => ConsensusMessage::Timeout(TimeoutMessage {
                    view,
                    high_qc: QuorumCertificate::genesis(),
                    sender: me,
                    signature: sign(&timeout_signing_message(view)),
                }),
                _ => ConsensusMessage::NewView(n42_primitives::consensus::NewView {
                    view,
                    timeout_cert: n42_primitives::consensus::TimeoutCertificate {
                        view: view - 1,
                        aggregate_signature: sign(b"no certificate"),
                        signers: build_test_prepare_qc(1, block_hash, &sks, &vs, &[0, 1, 2])
                            .signers,
                        high_qc: QuorumCertificate::genesis(),
                    },
                    leader: me,
                    signature: sign(&newview_signing_message(view)),
                }),
            };
            let _ = engine.process_event(ConsensusEvent::Message(message));
            commit_with_block(&mut engine, 5, &sks, &vs);
            (engine.is_abstaining(), engine.vote_floor())
        };
        for kind in 0..5 {
            assert_eq!(run(kind, 3), (true, 0), "kind {kind}");
            assert_eq!(run(kind, 1), (false, 6), "kind {kind}, a false signature");
        }
    }

    /// An own old Proposal above the commit: the end waits for a commit above it.
    /// One of another member for the same view shows nothing by its signature.
    #[test]
    fn an_own_proposal_holds_the_end_until_a_commit_above_it() {
        // Member 3 leads view 7.
        for (proposer, own) in [(3u32, true), (1, false)] {
            let (mut engine, sks, vs, _rx) = make_engine(4, 3);
            engine.allow_floor_from_reports();
            engine.abstain_without_vote_floor();
            engine.adopt_view_report_floor(2).unwrap();
            let proposal = e7a_native_proposal(7, B256::repeat_byte(0x70), proposer, &sks);
            let message = ConsensusMessage::Proposal(proposal);
            assert_eq!(engine.authenticated_signer(&message), Some(proposer));
            let _ = engine.process_event(ConsensusEvent::Message(message));
            commit_with_block(&mut engine, 5, &sks, &vs);
            assert_eq!(engine.is_abstaining(), own);
            if !own {
                assert_eq!(engine.vote_floor(), 6);
                continue;
            }
            commit_with_block(&mut engine, 7, &sks, &vs);
            assert!(engine.is_abstaining(), "a commit at its view");
            commit_with_block(&mut engine, 8, &sks, &vs);
            assert!(!engine.is_abstaining());
            assert_eq!(engine.vote_floor(), 9);
        }
    }

    /// A commit above the floor whose block is not here ends nothing.
    #[test]
    fn v14_1_the_block_of_the_commit_is_needed() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 3);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.adopt_view_report_floor(2).unwrap();
        let block_hash = B256::repeat_byte(5);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
                n42_primitives::consensus::Decide {
                    view: 5,
                    block_hash,
                    commit_qc: build_test_commit_qc(5, block_hash, &sks, &vs, &[0, 1, 2]),
                    validator_changes_hash: B256::ZERO,
                },
            )))
            .unwrap();
        assert!(engine.is_abstaining());
        engine
            .process_event(ConsensusEvent::BlockImported(block_hash))
            .unwrap();
        assert!(!engine.is_abstaining());
    }

    /// The next message is ahead of the Decide, so the view of the commit is left
    /// and the lock is at it already. The commit still ends the abstention, whatever
    /// brings it: no later one may come without this member's vote.
    #[test]
    fn v14_1_a_commit_of_a_view_already_left_ends_the_abstention() {
        for by_decide in [true, false] {
            let (mut engine, sks, vs, _rx) = make_engine(4, 3);
            engine.allow_floor_from_reports();
            engine.abstain_without_vote_floor();
            engine.adopt_view_report_floor(2).unwrap();
            let block_hash = B256::repeat_byte(5);
            engine
                .process_event(ConsensusEvent::BlockImported(block_hash))
                .unwrap();
            let prepare_qc = build_test_prepare_qc(5, block_hash, &sks, &vs, &[0, 1, 2]);
            engine.adopt_view_report_qc(&prepare_qc).unwrap();
            assert_eq!((engine.current_view(), engine.locked_qc().view), (6, 5));
            assert!(engine.is_abstaining(), "a PrepareQC is no commit");
            let commit_qc = build_test_commit_qc(5, block_hash, &sks, &vs, &[0, 1, 2]);
            if by_decide {
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
                        n42_primitives::consensus::Decide {
                            view: 5,
                            block_hash,
                            commit_qc: commit_qc.clone(),
                            validator_changes_hash: B256::ZERO,
                        },
                    )))
                    .unwrap();
            } else {
                engine.adopt_verified_qc(&commit_qc).unwrap();
            }
            assert!(!engine.is_abstaining(), "by_decide {by_decide}");
            assert_eq!(engine.durable_locked_qc(), &commit_qc);
            assert_eq!(engine.vote_floor(), 6);
        }
    }

    /// Imports run a block behind the commits: the block of the last commit is
    /// never here, that of the one before is.
    #[test]
    fn v14_1_a_commit_before_the_last_one_ends_the_abstention() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 3);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.adopt_view_report_floor(2).unwrap();
        for view in [3u64, 4] {
            let block_hash = B256::repeat_byte(view as u8);
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
                    n42_primitives::consensus::Decide {
                        view,
                        block_hash,
                        commit_qc: build_test_commit_qc(view, block_hash, &sks, &vs, &[0, 1, 2]),
                        validator_changes_hash: B256::ZERO,
                    },
                )))
                .unwrap();
        }
        assert!(engine.is_abstaining());
        engine
            .process_event(ConsensusEvent::BlockImported(B256::repeat_byte(3)))
            .unwrap();
        assert!(!engine.is_abstaining());
        assert_eq!(engine.locked_qc().view, 4, "the lock never falls");
        assert_eq!(engine.vote_floor(), 5);
    }

    /// Commits come without a pause and each block is imported `lag` commits
    /// later, so the block of the last commit is never here. The end is due with
    /// the first block above the floor, also when more commits wait than are
    /// kept, and the commits that arrive before the owner ends it change nothing.
    #[test]
    fn the_abstention_ends_while_commits_come_without_a_pause() {
        for lag in [1u64, 2, 30, 63, 64, 65, 100] {
            let (mut engine, sks, vs, _rx) = make_engine(4, 3);
            engine.wait_for_arrived_messages();
            engine.allow_floor_from_reports();
            engine.abstain_without_vote_floor();
            engine.adopt_view_report_floor(2).unwrap();
            let commit = |engine: &mut ConsensusEngine, view: u64| {
                let block_hash = B256::repeat_byte(view as u8);
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Decide(
                        n42_primitives::consensus::Decide {
                            view,
                            block_hash,
                            commit_qc: build_test_commit_qc(
                                view,
                                block_hash,
                                &sks,
                                &vs,
                                &[0, 1, 2],
                            ),
                            validator_changes_hash: B256::ZERO,
                        },
                    )))
                    .unwrap();
                if view > lag {
                    engine
                        .process_event(ConsensusEvent::BlockImported(B256::repeat_byte(
                            (view - lag) as u8,
                        )))
                        .unwrap();
                }
            };
            // Block 3 is the first one above the floor.
            for view in 1..3 + lag {
                commit(&mut engine, view);
                assert!(!engine.abstention_end_due(), "lag {lag}, view {view}");
            }
            for view in 3 + lag..6 + lag {
                commit(&mut engine, view);
                assert!(engine.is_abstaining());
                assert!(engine.abstention_end_due(), "lag {lag}, view {view}");
            }
            assert!(engine.end_abstention(), "lag {lag}");
            assert_eq!(engine.locked_qc().view, 5 + lag);
            // No vote in a view that was entered while abstaining.
            assert_eq!(engine.vote_floor(), 6 + lag);
        }
    }

    /// The kept commits are bounded, and the lowest stay.
    #[test]
    fn v14_1_the_commits_kept_while_abstaining_are_bounded() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 3);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.adopt_view_report_floor(2).unwrap();
        for view in (3..=70u64).rev() {
            let qc =
                build_test_commit_qc(view, B256::repeat_byte(view as u8), &sks, &vs, &[0, 1, 2]);
            engine.adopt_verified_qc(&qc).unwrap();
        }
        let kept: Vec<u64> = engine.abstention_commits.keys().copied().collect();
        assert_eq!(kept, (3..=66).collect::<Vec<u64>>());
        engine.adopt_view_report_floor(64).unwrap();
        assert!(
            engine.abstention_commits.is_empty(),
            "the floor covers view 71"
        );
    }

    /// The blocks are here but the lock can't be written, for more commits than are
    /// kept. The set makes room, so that a later commit ends the abstention.
    #[test]
    fn v14_1_a_full_set_of_failed_commits_makes_room() {
        #[derive(Debug, Default)]
        struct NoLock(std::sync::atomic::AtomicBool);
        impl VoteLogWriter for NoLock {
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
            fn record_lock(&self, _qc: &QuorumCertificate) -> ConsensusResult<()> {
                match self.0.load(std::sync::atomic::Ordering::Relaxed) {
                    true => Ok(()),
                    false => Err(ConsensusError::VoteLogFsync("disk full".to_string())),
                }
            }
        }
        let (mut engine, sks, vs, mut rx) = make_engine(4, 3);
        let log = Arc::new(NoLock::default());
        engine.set_vote_log(log.clone());
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.adopt_view_report_floor(2).unwrap();
        // Every import comes one commit late.
        let hash = |view: u64| B256::repeat_byte(view as u8);
        let step = |engine: &mut ConsensusEngine, view: u64| {
            let qc = build_test_commit_qc(view, hash(view), &sks, &vs, &[0, 1, 2]);
            engine.adopt_verified_qc(&qc).unwrap();
            engine
                .process_event(ConsensusEvent::BlockImported(hash(view - 1)))
                .unwrap();
        };
        for view in 3..=140u64 {
            step(&mut engine, view);
            drain(&mut rx);
        }
        assert!(engine.is_abstaining());
        log.0.store(true, std::sync::atomic::Ordering::Relaxed);
        step(&mut engine, 141);
        assert!(!engine.is_abstaining());
    }

    /// The lock is at the view of the commit already, and only a stale NewView
    /// brings the CommitQC, as the high QC of its TC.
    #[test]
    fn v14_1_the_high_qc_of_a_stale_tc_ends_the_abstention() {
        let (mut engine, sks, vs, _rx) = make_engine(4, 3);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.adopt_view_report_floor(2).unwrap();
        let block_hash = B256::repeat_byte(5);
        engine
            .process_event(ConsensusEvent::BlockImported(block_hash))
            .unwrap();
        let prepare_qc = build_test_prepare_qc(5, block_hash, &sks, &vs, &[0, 1, 2]);
        engine.adopt_view_report_qc(&prepare_qc).unwrap();
        assert!(engine.is_abstaining());
        let high_qc = build_test_commit_qc(5, block_hash, &sks, &vs, &[0, 1, 2]);
        let timeout_cert = am38_tc(5, high_qc, &sks, &vs);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::NewView(
                n42_primitives::consensus::NewView {
                    view: 6,
                    timeout_cert,
                    leader: 2,
                    signature: sks[2].sign(&crate::protocol::quorum::newview_signing_message(6)),
                },
            )))
            .unwrap();
        assert!(!engine.is_abstaining());
    }

    /// An abstaining member that leads the next view forms the TC and enters, and
    /// signs no NewView.
    #[test]
    fn v14_1_an_abstaining_leader_enters_by_the_tc_it_forms() {
        // Leader of view 2 is member 2.
        let (mut engine, sks, _, mut rx) = make_engine(4, 2);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.on_timeout().unwrap();
        for sender in [0u32, 1, 3] {
            let signature = sks[sender as usize].sign(&timeout_signing_message(1));
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                    TimeoutMessage {
                        view: 1,
                        high_qc: QuorumCertificate::genesis(),
                        sender,
                        signature,
                    },
                )))
                .unwrap();
        }
        assert_eq!(engine.current_view(), 2);
        let sent = drain(&mut rx);
        assert!(
            !sent.iter().any(|output| matches!(
                output,
                EngineOutput::BroadcastMessage(_) | EngineOutput::SendToValidator(..)
            )),
            "{sent:?}"
        );
    }

    /// A marked empty vote log beside a lock: a start that abstains leaves "floor
    /// unknown" in the vote log, so that the next start abstains too.
    #[test]
    fn hold_votes_through_writes_no_floor_while_abstaining() {
        let (mut engine, _, _, _rx) = make_engine(4, 0);
        let log = Arc::new(RecordingVoteLog::default());
        engine.set_vote_log(log.clone());
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        engine.hold_votes_through(9).unwrap();
        assert!(engine.is_abstaining());
        assert!(log.0.lock().unwrap().is_empty());
    }

    /// An abstaining member that a certificate brought to view 16 takes the
    /// reports' floor there. Its key may have signed in 16 before the loss, so
    /// the floor covers 16, and only a commit above it lets the member vote, in
    /// the views after the one it is in then.
    #[test]
    fn v14_1_view_report_floor_is_at_least_the_current_view() {
        for (floor, effective) in [(0, 16), (15, 16), (16, 16), (17, 17)] {
            // Leaders: 16 -> member 0, 17 -> 1, 18 -> 2; this node is 3.
            let (mut engine, sks, vs, mut rx) = make_engine(4, 3);
            engine.allow_floor_from_reports();
            engine.abstain_without_vote_floor();
            let hash = |view: u64| B256::repeat_byte(view as u8);
            let qc = |view| build_test_prepare_qc(view, hash(view), &sks, &vs, &[0, 1, 2]);
            engine.adopt_view_report_qc(&qc(15)).unwrap();
            assert_eq!(engine.current_view(), 16);
            assert_eq!(
                engine.adopt_view_report_floor(floor).unwrap(),
                Some(effective)
            );
            let mut voted = Vec::new();
            for view in 16..=22u64 {
                // The leader's own proposal is left out: this node leads 19.
                if view % 4 != 3 {
                    let mut proposal =
                        e7a_native_proposal(view, hash(view), (view % 4) as u32, &sks);
                    proposal.justify_qc = qc(view - 1);
                    deliver_proposal(&mut engine, proposal).unwrap();
                }
                commit_with_block(&mut engine, view, &sks, &vs);
                assert_eq!(engine.current_view(), view + 1);
                assert_eq!(engine.is_abstaining(), view <= effective, "{floor} {view}");
                voted.extend(e7a_votes(&drain(&mut rx)).into_iter().map(|(view, _)| view));
            }
            // The commit of effective + 1 ends it; the member is then in + 2.
            let expected: Vec<u64> = (effective + 3..=22).filter(|view| view % 4 != 3).collect();
            assert_eq!(voted, expected, "Round-1 votes, report floor {floor}");
        }
    }

    /// The entry into view 16 does not go through (no room for its outputs), so
    /// the member is still in view 1 when the floor comes; the floor is 16.
    #[test]
    fn v14_1_view_report_floor_covers_a_view_whose_entry_failed() {
        let (mut engine, sks, vs, _rx) = make_engine_with_output_capacity(4, 3, 1);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        let qc = build_test_prepare_qc(15, B256::repeat_byte(15), &sks, &vs, &[0, 1, 2]);
        assert!(engine.adopt_view_report_qc(&qc).is_err());
        assert_eq!(engine.current_view(), 1);
        assert_eq!(engine.adopt_view_report_floor(0).unwrap(), Some(16));
    }

    /// V14-1 deviation 5 / AM38 item 1: a verified QC from a view report
    /// that is above the current view is not dropped: it goes through the
    /// QC jump, which locks on it and moves to `qc.view + 1`. One at or
    /// below the lock changes nothing, and one that does not verify is
    /// ignored.
    #[test]
    fn v14_1_view_report_qc_above_the_view_jumps_and_locks() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        engine.allow_floor_from_reports();
        engine.abstain_without_vote_floor();
        assert_eq!(engine.current_view(), 1);
        let far = build_test_prepare_qc(40, B256::repeat_byte(0x40), &sks, &vs, &[0, 1, 2]);
        engine.adopt_view_report_qc(&far).unwrap();
        assert_eq!(engine.locked_qc().view, 40, "locked on the report's QC");
        assert_eq!(engine.current_view(), 41, "jumped to qc.view + 1");
        assert!(engine.is_abstaining(), "a jump does not end the abstention");
        let outputs = drain(&mut rx);
        assert!(
            outputs.iter().any(|o| matches!(
                o,
                EngineOutput::SyncRequired { local_view: 1, target_view: 41 }
            )),
            "{outputs:?}"
        );

        // At or below the lock: nothing.
        let lower = build_test_prepare_qc(30, B256::repeat_byte(0x30), &sks, &vs, &[0, 1, 2]);
        engine.adopt_view_report_qc(&lower).unwrap();
        assert_eq!(engine.locked_qc().view, 40);
        assert_eq!(engine.current_view(), 41);

        // A later report with a lower QC never lowers the lock.
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let far = build_test_prepare_qc(20, B256::repeat_byte(0x20), &sks, &vs, &[0, 1, 2]);
        engine.adopt_view_report_qc(&far).unwrap();
        let mid = build_test_prepare_qc(15, B256::repeat_byte(0x15), &sks, &vs, &[0, 1, 2]);
        engine.adopt_view_report_qc(&mid).unwrap();
        assert_eq!(engine.locked_qc().view, 20);
        drain(&mut rx);

        // A forged QC above the view: ignored.
        let (mut engine, sks, vs, _rx) = make_engine(4, 0);
        let mut forged = build_test_prepare_qc(60, B256::repeat_byte(0x60), &sks, &vs, &[0, 1, 2]);
        forged.block_hash = B256::repeat_byte(0x61);
        engine.adopt_view_report_qc(&forged).unwrap();
        assert_eq!(engine.locked_qc().view, 0);
        assert_eq!(engine.current_view(), 1);
    }

    /// V14-1: the report signature is H2-v4 only, over phase 7.
    #[test]
    fn v14_1_view_report_signature() {
        let (mut engine, sks, _, _rx) = make_engine(4, 2);
        let nonce = B256::repeat_byte(0x51);
        let digest = B256::repeat_byte(0x52);
        assert!(engine.sign_view_report(41, nonce, digest).is_none(), "native profile");
        let identity = H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: B256::repeat_byte(0x53),
        };
        engine.enable_h2_v4_signing(identity);
        let signature = engine.sign_view_report(41, nonce, digest).unwrap();
        let message = n42_primitives::consensus::h2_v4_view_report_signing_message(
            identity, 41, nonce, digest,
        );
        assert_eq!(&message[..8], b"N42H2V4\x07");
        let key = sks[2].public_key();
        assert!(key.verify_h2_v4_prevalidated(&message, &signature).is_ok());
        let other = n42_primitives::consensus::h2_v4_view_report_signing_message(
            identity, 42, nonce, digest,
        );
        assert!(key.verify_h2_v4_prevalidated(&other, &signature).is_err());
    }

    // ── AM33(b): f+1 Timeouts for the current view make a member time it out ──

    /// Seven validators: f = 2, so the join threshold is f+1 = 3 and a TC
    /// needs n-f = 5. Three Timeouts make a member join without forming a TC.
    const AM33B_N: usize = 7;

    fn am33b_timeout(
        view: ViewNumber,
        sender: u32,
        sks: &[n42_primitives::BlsSecretKey],
    ) -> ConsensusMessage {
        am33b_timeout_with_qc(view, sender, sks, QuorumCertificate::genesis())
    }

    fn am33b_timeout_with_qc(
        view: ViewNumber,
        sender: u32,
        sks: &[n42_primitives::BlsSecretKey],
        high_qc: QuorumCertificate,
    ) -> ConsensusMessage {
        let msg = crate::protocol::quorum::timeout_signing_message(view);
        ConsensusMessage::Timeout(TimeoutMessage {
            view,
            high_qc,
            sender,
            signature: sks[sender as usize].sign(&msg),
        })
    }

    fn am33b_deliver(engine: &mut ConsensusEngine, message: ConsensusMessage) {
        engine
            .process_event(ConsensusEvent::Message(message))
            .expect("valid message");
    }

    /// Views of the Timeouts this node broadcast.
    fn am33b_own_timeouts(outputs: &[EngineOutput], me: u32) -> Vec<ViewNumber> {
        outputs
            .iter()
            .filter_map(|output| match output {
                EngineOutput::BroadcastMessage(ConsensusMessage::Timeout(t)) if t.sender == me => {
                    Some(t.view)
                }
                _ => None,
            })
            .collect()
    }

    /// "Timed out `view`" in every respect: TimedOut phase, `c` as expected,
    /// the E7a record (no R1 vote, no CommitVote) and exactly one broadcast
    /// Timeout for `view`.
    fn am33b_assert_timed_out(
        engine: &ConsensusEngine,
        outputs: &[EngineOutput],
        view: ViewNumber,
        c: u32,
    ) {
        assert_eq!(engine.current_view(), view);
        assert_eq!(engine.round_state.phase(), Phase::TimedOut);
        assert_eq!(
            engine.consecutive_timeouts(),
            c,
            "c counts the joined timeout once"
        );
        assert!(engine.round_state.timed_out_in(view), "E7a record");
        assert!(!engine.round_state.may_vote_in(view));
        assert!(!engine.round_state.may_commit_vote_in(view));
        assert_eq!(am33b_own_timeouts(outputs, engine.my_index), vec![view]);
    }

    /// Entered at genesis: the third Timeout for the current view makes the
    /// node time out at once, journalled before the broadcast; two do not.
    #[test]
    fn am33b_f_plus_one_current_view_timeouts_join() {
        let (mut engine, sks, _, rx) = make_engine(AM33B_N, 0);
        let log = Arc::new(OrderingVoteLog::new(rx, true));
        engine.set_vote_log(log.clone());
        am33b_deliver(&mut engine, am33b_timeout(1, 1, &sks));
        am33b_deliver(&mut engine, am33b_timeout(1, 2, &sks));
        assert_ne!(
            engine.round_state.phase(),
            Phase::TimedOut,
            "f Timeouts do not join"
        );
        assert!(!engine.round_state.timed_out_in(1));
        am33b_deliver(&mut engine, am33b_timeout(1, 3, &sks));
        assert_eq!(engine.round_state.phase(), Phase::TimedOut);
        assert_eq!(engine.consecutive_timeouts(), 1);
        assert_eq!(engine.current_view(), 1, "4 of 5 Timeouts form no TC");
        let events = log.events();
        let journal = events
            .iter()
            .position(|e| e == "timeout:1")
            .expect("journalled");
        let sent = events
            .iter()
            .position(|e| e == "out:timeout:1")
            .expect("broadcast");
        assert!(journal < sent, "E7a: journalled before the broadcast");
        assert_eq!(events.iter().filter(|e| *e == "out:timeout:1").count(), 1);
    }

    /// QC entry (a Timeout's high QC jumps the view): f+1 Timeouts for the
    /// target view buffered before entry are replayed and the node times
    /// out at once on entry. The QC jump resets `c`, the join counts one.
    #[test]
    fn am33b_join_on_entry_by_qc() {
        let (mut engine, sks, vs, mut rx) = make_engine(AM33B_N, 0);
        engine.on_timeout().unwrap();
        assert_eq!(engine.consecutive_timeouts(), 1);
        let high_qc =
            build_test_prepare_qc(2, B256::repeat_byte(0x33), &sks, &vs, &[0, 1, 2, 3, 4]);
        for sender in [1, 2, 3] {
            let timeout = am33b_timeout_with_qc(3, sender, &sks, high_qc.clone());
            engine.future_msg_buffer.push((3, timeout));
        }
        drain(&mut rx);
        am33b_deliver(&mut engine, am33b_timeout_with_qc(4, 6, &sks, high_qc));
        am33b_assert_timed_out(&engine, &drain(&mut rx), 3, 1);
    }

    /// Entry by a TC this node formed: two Timeouts for the next view were
    /// buffered before entry and are counted on entry; the third, after
    /// entry, makes the node time out. A TC does not reset `c`.
    #[test]
    fn am33b_join_after_entry_by_own_tc() {
        let (mut engine, sks, _, mut rx) = make_engine(AM33B_N, 0);
        let next = engine.view_after_tc(1);
        engine.on_timeout().unwrap();
        for sender in [5, 6] {
            am33b_deliver(&mut engine, am33b_timeout(next, sender, &sks));
        }
        for sender in [1, 2, 3, 4] {
            am33b_deliver(&mut engine, am33b_timeout(1, sender, &sks));
        }
        assert_eq!(engine.current_view(), next, "own TC entered the next view");
        assert_eq!(engine.consecutive_timeouts(), 1);
        assert_ne!(engine.round_state.phase(), Phase::TimedOut);
        assert_eq!(
            engine.timeout_collector.as_ref().map(|c| c.timeout_count()),
            Some(2),
            "Timeouts buffered before entry are counted on entry"
        );
        drain(&mut rx);
        am33b_deliver(&mut engine, am33b_timeout(next, 1, &sks));
        am33b_assert_timed_out(&engine, &drain(&mut rx), next, 2);
    }

    /// Entry by a TC received in a NewView: f+1 Timeouts for the new view
    /// buffered before entry make the node time out at once on entry.
    #[test]
    fn am33b_join_on_entry_by_received_tc() {
        let (mut engine, sks, vs, mut rx) = make_engine(AM33B_N, 0);
        let next = engine.view_after_tc(1);
        for sender in [4, 5, 6] {
            engine
                .future_msg_buffer
                .push((next, am33b_timeout(next, sender, &sks)));
        }
        let leader = engine.leader_index_for_view(next);
        let tc = test_tc(1, &sks, &vs, &[1, 2, 3, 4, 5]);
        am33b_deliver(&mut engine, test_new_view(next, tc, leader, &sks));
        am33b_assert_timed_out(&engine, &drain(&mut rx), next, 1);
    }

    /// Entry through f+1 future Timeouts (the weak-sync jump): the node
    /// times the target view out once, `c += 1` once and one Timeout.
    #[test]
    fn am33b_weak_sync_entry_times_out_once() {
        let (mut engine, sks, _, mut rx) = make_engine(AM33B_N, 0);
        for sender in [1, 2, 3] {
            am33b_deliver(&mut engine, am33b_timeout(3, sender, &sks));
        }
        am33b_assert_timed_out(&engine, &drain(&mut rx), 3, 1);
    }

    /// The weak-sync f+1 join stages its Timeout like every other: the E7a
    /// record is durable before the Timeout for the joined view leaves.
    #[test]
    fn am33b_weak_sync_join_journals_before_the_broadcast() {
        let (mut engine, sks, _, rx) = make_engine(AM33B_N, 0);
        let log = Arc::new(OrderingVoteLog::new(rx, true));
        engine.set_vote_log(log.clone());
        for sender in [1, 2, 3] {
            am33b_deliver(&mut engine, am33b_timeout(3, sender, &sks));
        }
        assert_eq!(engine.current_view(), 3);
        assert!(engine.round_state.timed_out_in(3));
        let events = log.events();
        let journal = events
            .iter()
            .position(|e| e == "timeout:3")
            .expect("journalled");
        let sent = events
            .iter()
            .position(|e| e == "out:timeout:3")
            .expect("broadcast");
        assert!(journal < sent, "E7a: journalled before the broadcast");
        assert_eq!(events.iter().filter(|e| *e == "out:timeout:3").count(), 1);
    }

    /// A node that already timed out the view does not time it out again on
    /// f+1 Timeouts: neither after its timer fired (TimedOut phase) nor with
    /// only the E7a record (as restored after a restart).
    #[test]
    fn am33b_already_timed_out_does_not_time_out_again() {
        let (mut engine, sks, _, mut rx) = make_engine(AM33B_N, 0);
        engine.on_timeout().unwrap();
        drain(&mut rx);
        for sender in [1, 2, 3] {
            am33b_deliver(&mut engine, am33b_timeout(1, sender, &sks));
        }
        assert_eq!(engine.consecutive_timeouts(), 1, "no second c += 1");
        assert!(
            am33b_own_timeouts(&drain(&mut rx), 0).is_empty(),
            "no second Timeout"
        );

        let (mut engine, sks, _, mut rx) = make_engine(AM33B_N, 0);
        engine.round_state.record_timeout(1);
        for sender in [1, 2, 3] {
            am33b_deliver(&mut engine, am33b_timeout(1, sender, &sks));
        }
        assert_eq!(engine.consecutive_timeouts(), 0);
        assert_ne!(engine.round_state.phase(), Phase::TimedOut);
        assert!(am33b_own_timeouts(&drain(&mut rx), 0).is_empty());
    }

    // ── Gap 1: the Round-1 vote waits for the deferred check's verdict ──

    /// A Profile-1 follower at view 5 that runs the deferred check, with a
    /// proposal for `block` justified by a view-3 QC; returns the engine and
    /// the justify block (the block's parent).
    fn gap1_engine(
        check_required: bool,
        block: B256,
    ) -> (ConsensusEngine, B256, mpsc::Receiver<EngineOutput>) {
        let (mut engine, sks, vs, rx) = v131_profile1_engine_at(5);
        engine.set_round1_check_required(check_required);
        let justify = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
        let parent = justify.block_hash;
        let proposal = v131_proposal(&engine, 5, block, justify, &sks);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        assert_ne!(engine.last_voted_view(), 5, "no vote on the proposal alone");
        (engine, parent, rx)
    }

    fn gap1_import(engine: &mut ConsensusEngine, block: B256, parent: B256) {
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: block,
                parent_hash: parent,
            })
            .unwrap();
    }

    fn gap1_checked(engine: &mut ConsensusEngine, block: B256, parent: B256) {
        engine
            .process_event(ConsensusEvent::BlockChecked {
                block_hash: block,
                parent_hash: parent,
            })
            .unwrap();
    }

    /// The Round-1 votes among the engine's outputs so far.
    fn gap1_votes(rx: &mut mpsc::Receiver<EngineOutput>) -> usize {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|output| {
                matches!(
                    output,
                    EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                        | EngineOutput::BroadcastMessage(ConsensusMessage::Vote(_))
                )
            })
            .count()
    }

    /// Import first, then the verdict: one vote, when the verdict lands.
    #[test]
    fn gap1_import_then_checked_votes_once() {
        let block = B256::repeat_byte(0x55);
        let (mut engine, parent, mut rx) = gap1_engine(true, block);
        gap1_import(&mut engine, block, parent);
        assert_ne!(engine.last_voted_view(), 5, "the import alone does not vote");
        gap1_checked(&mut engine, block, parent);
        assert_eq!(engine.last_voted_view(), 5, "Checked and imported: vote");
        gap1_import(&mut engine, block, parent);
        gap1_checked(&mut engine, block, parent);
        assert_eq!(gap1_votes(&mut rx), 1, "one Round-1 vote");
    }

    /// The verdict first, then the import: Checked alone sends no vote; the
    /// import does, once.
    #[test]
    fn gap1_checked_then_import_votes_once() {
        let block = B256::repeat_byte(0x55);
        let (mut engine, parent, mut rx) = gap1_engine(true, block);
        gap1_checked(&mut engine, block, parent);
        assert_ne!(engine.last_voted_view(), 5, "Checked but not imported: no vote");
        assert_eq!(gap1_votes(&mut rx), 0);
        gap1_import(&mut engine, block, parent);
        assert_eq!(engine.last_voted_view(), 5, "Checked and imported: vote");
        gap1_checked(&mut engine, block, parent);
        gap1_import(&mut engine, block, parent);
        assert_eq!(gap1_votes(&mut rx), 1, "one Round-1 vote");
    }

    /// Checked before the proposal arrives: the proposal sends no vote on
    /// the verdict alone; the import does.
    #[test]
    fn gap1_checked_before_the_proposal_waits_for_the_import() {
        let (mut engine, sks, vs, _rx) = v131_profile1_engine_at(5);
        engine.set_round1_check_required(true);
        let block = B256::repeat_byte(0x55);
        let justify = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
        let parent = justify.block_hash;
        gap1_checked(&mut engine, block, parent);
        let proposal = v131_proposal(&engine, 5, block, justify, &sks);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        assert_ne!(engine.last_voted_view(), 5, "Checked but not imported: no vote");
        gap1_import(&mut engine, block, parent);
        assert_eq!(engine.last_voted_view(), 5);
    }

    /// Imported and Checked before the proposal arrives: the proposal votes.
    #[test]
    fn gap1_imported_and_checked_before_the_proposal_votes_on_it() {
        let (mut engine, sks, vs, _rx) = v131_profile1_engine_at(5);
        engine.set_round1_check_required(true);
        let block = B256::repeat_byte(0x55);
        let justify = am33_qc(&engine, 3, B256::repeat_byte(0x33), false, &sks, &vs);
        let parent = justify.block_hash;
        gap1_import(&mut engine, block, parent);
        gap1_checked(&mut engine, block, parent);
        let proposal = v131_proposal(&engine, 5, block, justify, &sks);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        assert_eq!(engine.last_voted_view(), 5);
    }

    /// Retry, then the re-run's Checked: the first run answered Retry (no
    /// event reaches the engine), the import lands without a verdict (no
    /// vote), the re-run after the parent's import answers Checked (vote).
    #[test]
    fn gap1_retry_then_rerun_checked_votes() {
        let block = B256::repeat_byte(0x55);
        let (mut engine, parent, mut rx) = gap1_engine(true, block);
        gap1_import(&mut engine, block, parent);
        assert_ne!(engine.last_voted_view(), 5, "Retry: no verdict, no vote");
        gap1_checked(&mut engine, block, parent);
        assert_eq!(engine.last_voted_view(), 5);
        assert_eq!(gap1_votes(&mut rx), 1);
    }

    #[test]
    fn gap1_import_then_refused_does_not_vote() {
        let block = B256::repeat_byte(0x55);
        let (mut engine, parent, _rx) = gap1_engine(true, block);
        gap1_import(&mut engine, block, parent);
        engine
            .process_event(ConsensusEvent::BlockRefused(block))
            .unwrap();
        assert_ne!(engine.last_voted_view(), 5);
        // A late pass for a refused block does not vote either.
        gap1_checked(&mut engine, block, parent);
        assert_ne!(engine.last_voted_view(), 5);
    }

    /// No verdict (the check answered Retry and never became decidable):
    /// the import does not vote, and the pending proposal stays until the
    /// view times out.
    #[test]
    fn gap1_import_without_a_verdict_does_not_vote() {
        let block = B256::repeat_byte(0x55);
        let (mut engine, parent, _rx) = gap1_engine(true, block);
        gap1_import(&mut engine, block, parent);
        assert_ne!(engine.last_voted_view(), 5);
        assert_eq!(engine.pending_round1_proposal(), Some((5, block)));
        // The rejoin path reads the same evidence.
        assert!(!engine.round1_vote_evidence(block));
    }

    /// No check on this node (`Unsupported`): today's rule, the import
    /// releases the vote.
    #[test]
    fn gap1_without_the_check_the_import_votes() {
        let block = B256::repeat_byte(0x55);
        let (mut engine, parent, _rx) = gap1_engine(false, block);
        gap1_import(&mut engine, block, parent);
        assert_eq!(engine.last_voted_view(), 5);
    }

    /// The flag has no effect off Profile 1: the import releases the vote.
    #[test]
    fn gap1_the_flag_is_inert_off_profile1() {
        let (mut engine, _sks, _vs, _rx) = v131_profile1_engine_at(5);
        engine.set_vote_rules(crate::VoteRules::TODAY);
        engine.set_round1_check_required(true);
        let block = B256::repeat_byte(0x55);
        engine.imported_blocks.insert(block);
        assert!(engine.round1_vote_evidence(block));
    }

    /// A member locked on PrepareQC(16) refuses the proposal of view 24 on
    /// QC(8): no Round-1 vote, also once the block is checked and executed. A
    /// verified PrepareQC(24) for that block is above its lock and becomes the
    /// lock, and the member casts one CommitVote in 24, at once if it has
    /// executed the block, else as soon as it has.
    #[test]
    fn a_higher_prepare_qc_for_a_refused_proposal_moves_the_lock_and_gets_the_commit_vote() {
        let count = |rx: &mut mpsc::Receiver<EngineOutput>| {
            let (mut round1, mut commit) = (0, Vec::new());
            while let Ok(output) = rx.try_recv() {
                match output {
                    EngineOutput::SendToValidator(_, message)
                    | EngineOutput::BroadcastMessage(message) => match message {
                        ConsensusMessage::Vote(_) => round1 += 1,
                        ConsensusMessage::CommitVote(v) => commit.push((v.view, v.block_hash)),
                        _ => {}
                    },
                    _ => {}
                }
            }
            (round1, commit)
        };
        let prepare_qc = |qc: &QuorumCertificate| {
            ConsensusEvent::Message(ConsensusMessage::PrepareQC(PrepareQC {
                view: qc.view,
                block_hash: qc.block_hash,
                qc: qc.clone(),
            }))
        };
        for executed_first in [true, false] {
            let (mut engine, sks, vs, mut rx, _log) = jqc_engine(4, 16, 15, 24);
            engine.set_round1_check_required(true);
            let (b, c, parent) = (
                B256::repeat_byte(0x16),
                B256::repeat_byte(0x24),
                B256::repeat_byte(0x08),
            );
            let qc8 = am33_qc(&engine, 8, parent, false, &sks, &vs);
            let qc16 = am33_qc(&engine, 16, b, false, &sks, &vs);
            let qc24 = am33_qc(&engine, 24, c, false, &sks, &vs);

            engine.process_event(prepare_qc(&qc16)).unwrap();
            assert_eq!(engine.locked_qc(), &qc16);
            let leader = engine.leader_index_for_view(24);
            let new_view = am33_new_view(&engine, 24, 23, leader, &sks, &vs);
            engine.process_event(new_view).unwrap();
            assert_eq!(engine.current_view(), 24);

            let proposal = v131_proposal(&engine, 24, c, qc8, &sks);
            let refused = engine.process_event(ConsensusEvent::Message(
                ConsensusMessage::Proposal(proposal),
            ));
            assert!(
                matches!(
                    refused,
                    Err(ConsensusError::SafetyViolation {
                        qc_view: 8,
                        locked_view: 16
                    })
                ),
                "{refused:?}"
            );
            gap1_checked(&mut engine, c, parent);
            if executed_first {
                gap1_import(&mut engine, c, parent);
            }
            assert_eq!(engine.locked_qc(), &qc16, "the lock stays");
            assert_eq!(count(&mut rx), (0, vec![]), "no vote for C");

            engine.process_event(prepare_qc(&qc24)).unwrap();
            assert_eq!(engine.locked_qc(), &qc24);
            if !executed_first {
                assert_eq!(count(&mut rx), (0, vec![]), "C is not executed");
                gap1_import(&mut engine, c, parent);
            }
            assert_eq!(count(&mut rx), (0, vec![(24, c)]), "one CommitVote");
            engine.process_event(prepare_qc(&qc24)).unwrap();
            gap1_import(&mut engine, c, parent);
            assert_eq!(count(&mut rx), (0, vec![]), "once only");
        }
    }

    // ── AM36 item 5 in the engine: a proposal whose justify QC is not for an
    // earlier view is refused; its verified QC goes the way of a QC received
    // on its own (rule A) ──

    type JqcParts = (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
        Arc<RecordingVoteLog>,
    );

    /// A Profile-1 member (H2-v4 signing, PROFILE1 vote rules) of `n`
    /// validators restored at `view` with a genesis lock, not the leader of
    /// `leader_free_view`.
    fn jqc_engine(
        n: usize,
        view: ViewNumber,
        last_voted: ViewNumber,
        leader_free_view: ViewNumber,
    ) -> JqcParts {
        jqc_engine_with(
            n,
            view,
            QuorumCertificate::genesis(),
            0,
            last_voted,
            leader_free_view,
        )
    }

    /// [`jqc_engine`] restored with `lock` and timeout count `c`.
    fn jqc_engine_with(
        n: usize,
        view: ViewNumber,
        lock: QuorumCertificate,
        c: u32,
        last_voted: ViewNumber,
        leader_free_view: ViewNumber,
    ) -> JqcParts {
        let (probe, _, _, _) = make_engine(n, 0);
        let leader = probe.leader_index_for_view(leader_free_view);
        let me = if leader == 3 { 2 } else { 3 };
        let (_fresh, sks, vs, _) = make_engine(n, me);
        let (output_tx, output_rx) = mpsc::channel(256);
        let log = Arc::new(RecordingVoteLog::default());
        let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
            me,
            sks[me as usize].clone(),
            EpochManager::new(vs.clone()),
            60_000,
            120_000,
            output_tx,
            view,
            lock,
            QuorumCertificate::genesis(),
            c,
            last_voted,
            0,
            log.clone(),
        );
        enable_test_h2(&mut engine);
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
        assert_ne!(engine.leader_index_for_view(leader_free_view), me);
        (engine, sks, vs, output_rx, log)
    }

    fn jqc_outputs(rx: &mut mpsc::Receiver<EngineOutput>) -> Vec<EngineOutput> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn jqc_has_vote(outputs: &[EngineOutput]) -> bool {
        outputs.iter().any(|o| {
            matches!(
                o,
                EngineOutput::SendToValidator(
                    _,
                    ConsensusMessage::Vote(_) | ConsensusMessage::CommitVote(_)
                ) | EngineOutput::BroadcastMessage(
                    ConsensusMessage::Vote(_) | ConsensusMessage::CommitVote(_)
                ) | EngineOutput::ExecuteBlock(_)
            )
        })
    }

    /// Rule A's invariant: no lock above the current view (a lock for the
    /// current view itself is allowed).
    fn jqc_assert_lock_not_above_view(engine: &ConsensusEngine, tag: &str) {
        assert!(
            engine.locked_qc().view <= engine.current_view(),
            "{tag}: lock {} above view {}",
            engine.locked_qc().view,
            engine.current_view()
        );
    }

    fn jqc_refused(result: &ConsensusResult<()>, view: ViewNumber) -> bool {
        matches!(
            result,
            Err(ConsensusError::InvalidQC { view: v, reason }) if *v == view && reason.contains("AM36")
        )
    }

    const JQC_B: B256 = B256::repeat_byte(0x55); // the proposal's block
    const JQC_BP: B256 = B256::repeat_byte(0x51); // the block the justify QC certifies
    const JQC_P: B256 = B256::repeat_byte(0x33); // an older block

    /// The engine alone, with no orchestrator vote filter behind it: a
    /// correctly signed proposal from the leader of its view whose valid
    /// justify QC is for the same or a later view is refused wherever the
    /// engine stands (at the view, below it inside and beyond the buffering
    /// window, above it): no vote, no vote journal entry, no buffering, no
    /// equivocation-tracker entry, no block execution; importing and
    /// checking the block afterwards gives no vote. The QC goes the way of a
    /// standalone QC: a jump to `qc.view + 1` only when it is above the view,
    /// else adopted as the lock in place. The lock is never above the view.
    #[test]
    fn a_proposal_whose_justify_is_not_below_its_view_is_refused() {
        let mut cases = 0u32;
        for n in [4usize, 7] {
            for v in [1u64, 5, 500] {
                // Where the engine stands relative to the proposal's view.
                let mut standings = vec![(v, 0), (v, v), (v + 2, 0)];
                if v > 2 {
                    standings.push((v - 2, 0)); // future, inside the window
                }
                if v > 3 + FUTURE_VIEW_WINDOW {
                    standings.push((3, 0)); // future, beyond the window
                }
                for (current, last_voted) in standings {
                    for justify_view in [v, v + 1, v + 3, u64::MAX - 1] {
                        for commit in [false, true] {
                            for import_first in [false, true] {
                                let (mut engine, sks, vs, mut rx, log) =
                                    jqc_engine(n, current, last_voted, v);
                                let qc = am33_qc(&engine, justify_view, JQC_BP, commit, &sks, &vs);
                                let proposal = v131_proposal(&engine, v, JQC_B, qc.clone(), &sks);
                                let import = || ConsensusEvent::BlockImportedWithParent {
                                    block_hash: JQC_B,
                                    parent_hash: JQC_BP,
                                };
                                if import_first {
                                    engine.process_event(import()).unwrap();
                                }
                                let _ = jqc_outputs(&mut rx);
                                let tag = format!(
                                    "n={n} v={v} current={current} last_voted={last_voted} justify={justify_view} commit={commit} import_first={import_first}"
                                );

                                let result = engine.process_event(ConsensusEvent::Message(
                                    ConsensusMessage::Proposal(proposal.clone()),
                                ));
                                assert!(jqc_refused(&result, v), "{tag}: {result:?}");
                                jqc_assert_lock_not_above_view(&engine, &tag);
                                // Rule A (strict): the standalone-QC outcome.
                                let (view, lock) = if justify_view > current {
                                    (justify_view + 1, justify_view)
                                } else {
                                    (current, justify_view)
                                };
                                assert_eq!(engine.current_view(), view, "{tag}");
                                assert_eq!(engine.locked_qc().view, lock, "{tag}");
                                assert_eq!(engine.locked_qc().block_hash, JQC_BP, "{tag}");
                                // Nothing for the proposal itself.
                                assert_eq!(engine.last_voted_view(), last_voted, "{tag}");
                                assert_eq!(engine.durable_locked_qc().view, 0, "{tag}");
                                assert!(engine.future_msg_buffer.is_empty(), "{tag}");
                                assert!(engine.proposal_equivocation_tracker.is_empty(), "{tag}");
                                assert!(log.0.lock().unwrap().is_empty(), "{tag}");
                                assert!(!jqc_has_vote(&jqc_outputs(&mut rx)), "{tag}");

                                // The block arriving and being checked later
                                // releases no vote for the refused proposal.
                                if !import_first {
                                    engine.process_event(import()).unwrap();
                                }
                                engine
                                    .process_event(ConsensusEvent::BlockChecked {
                                        block_hash: JQC_B,
                                        parent_hash: JQC_BP,
                                    })
                                    .unwrap();
                                assert!(!jqc_has_vote(&jqc_outputs(&mut rx)), "{tag}");
                                // The same bytes again are refused again and
                                // move nothing further.
                                let again = engine.process_event(ConsensusEvent::Message(
                                    ConsensusMessage::Proposal(proposal),
                                ));
                                assert!(jqc_refused(&again, v), "{tag}: {again:?}");
                                assert_eq!(engine.current_view(), view, "{tag}");
                                assert_eq!(engine.locked_qc().view, lock, "{tag}");
                                assert_eq!(engine.last_voted_view(), last_voted, "{tag}");
                                assert!(log.0.lock().unwrap().is_empty(), "{tag}");
                                assert!(!jqc_has_vote(&jqc_outputs(&mut rx)), "{tag}");
                                cases += 1;
                            }
                        }
                    }
                }
            }
        }
        // 2 sets x (3 + 4 + 5 standings) x 4 justify views x 2 domains x 2 orders.
        assert_eq!(cases, 2 * 12 * 4 * 2 * 2);
    }

    /// Rule A (a), strict: a justify QC for the proposal's own view V, at
    /// view V, does not move the node (PrepareQC(V) is public): the QC is
    /// adopted as the lock in place, the view and the timeout count stay,
    /// and nothing is voted in V.
    #[test]
    fn rule_a_a_a_qc_of_the_current_view_is_adopted_in_place() {
        let (mut engine, sks, vs, mut rx, log) =
            jqc_engine_with(7, 5, QuorumCertificate::genesis(), 3, 0, 5);
        let qc = am33_qc(&engine, 5, JQC_BP, false, &sks, &vs);
        let proposal = v131_proposal(&engine, 5, JQC_B, qc.clone(), &sks);
        let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal,
        )));
        assert!(jqc_refused(&result, 5), "{result:?}");
        jqc_assert_lock_not_above_view(&engine, "a");
        assert_eq!(engine.current_view(), 5);
        assert_eq!(engine.locked_qc(), &qc);
        assert_eq!(engine.consecutive_timeouts(), 3);
        assert_eq!(engine.last_voted_view(), 0);
        assert!(log.0.lock().unwrap().is_empty());
        let outputs = jqc_outputs(&mut rx);
        assert!(!jqc_has_vote(&outputs));
        assert!(
            !outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::ViewChanged { .. }))
        );
    }

    /// Rule A (b): a justify QC above the current view (three views above
    /// the proposal) moves the node to that QC's successor.
    #[test]
    fn rule_a_b_a_qc_above_the_proposal_view_moves_the_node_past_it() {
        let (mut engine, sks, vs, mut rx, log) = jqc_engine(7, 5, 0, 5);
        let qc = am33_qc(&engine, 8, JQC_BP, true, &sks, &vs);
        let proposal = v131_proposal(&engine, 5, JQC_B, qc.clone(), &sks);
        let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
            proposal,
        )));
        assert!(jqc_refused(&result, 5), "{result:?}");
        jqc_assert_lock_not_above_view(&engine, "b");
        assert_eq!(engine.current_view(), 9);
        assert_eq!(engine.locked_qc(), &qc);
        assert_eq!(engine.last_voted_view(), 0);
        assert!(log.0.lock().unwrap().is_empty());
        assert!(!jqc_has_vote(&jqc_outputs(&mut rx)));
    }

    /// Rule A (c): a justify QC that does not verify changes nothing, and
    /// the proposal is still refused for AM36, not for the QC.
    #[test]
    fn rule_a_c_a_forged_qc_changes_nothing() {
        for (current, justify_view) in [(5u64, 5u64), (5, 8), (7, 5), (7, 6)] {
            let (mut engine, sks, vs, mut rx, log) = jqc_engine(7, current, 0, 5);
            let mut qc = am33_qc(&engine, justify_view, JQC_BP, false, &sks, &vs);
            qc.block_hash = B256::repeat_byte(0x52);
            let proposal = v131_proposal(&engine, 5, JQC_B, qc, &sks);
            let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )));
            let tag = format!("current={current} justify={justify_view}");
            assert!(jqc_refused(&result, 5), "{tag}: {result:?}");
            assert_eq!(engine.current_view(), current, "{tag}");
            assert_eq!(engine.locked_qc().view, 0, "{tag}");
            jqc_assert_lock_not_above_view(&engine, &tag);
            assert!(log.0.lock().unwrap().is_empty(), "{tag}");
            assert!(jqc_outputs(&mut rx).is_empty(), "{tag}");
        }
    }

    /// Rule A (d): whatever the QC's view relative to the node, the outcome
    /// is the one of the same QC arriving as the high QC of a Timeout: below
    /// the view, a late Timeout (AM38 item 1); at the view, a Timeout for
    /// the current view (adopted in place, `high_qc.view <= view` in
    /// `process_timeout_with`); above it, a Timeout beyond the buffering
    /// window (the QC jump). Compared engine against engine, not against
    /// fixed values: view, lock, durable lock and timeout count. At equality
    /// the timeout count also stays as it was.
    #[test]
    fn rule_a_d_the_qc_goes_the_way_of_a_timeouts_high_qc() {
        use n42_primitives::consensus::TimeoutMessage;
        for (current, v, justify_view) in [
            (7u64, 5u64, 5u64),
            (7, 5, 6),
            (9, 6, 8),
            (5, 5, 5),
            (8, 5, 8),
            (5, 5, 8),
            (3, 5, 9),
        ] {
            let tag = format!("current={current} v={v} justify={justify_view}");
            let genesis = QuorumCertificate::genesis;
            let (mut refused, sks, vs, _rx_a, _log_a) =
                jqc_engine_with(7, current, genesis(), 2, 0, v);
            let (mut timed_out, _, _, _rx_b, _log_b) =
                jqc_engine_with(7, current, genesis(), 2, 0, v);
            let qc = am33_qc(&refused, justify_view, JQC_BP, false, &sks, &vs);

            let proposal = v131_proposal(&refused, v, JQC_B, qc.clone(), &sks);
            let result = refused.process_event(ConsensusEvent::Message(
                ConsensusMessage::Proposal(proposal),
            ));
            assert!(jqc_refused(&result, v), "{tag}: {result:?}");
            jqc_assert_lock_not_above_view(&refused, &tag);

            let timeout_view = if justify_view <= current {
                justify_view
            } else {
                current + FUTURE_VIEW_WINDOW + 1
            };
            let sender = 0u32;
            let timeout = TimeoutMessage {
                view: timeout_view,
                high_qc: qc,
                sender,
                signature: timed_out.signing_profile.sign(
                    &sks[sender as usize],
                    &timed_out.signing_profile.timeout_message(timeout_view),
                ),
            };
            timed_out
                .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(timeout)))
                .unwrap();

            assert_eq!(refused.current_view(), timed_out.current_view(), "{tag}");
            assert_eq!(refused.locked_qc(), timed_out.locked_qc(), "{tag}");
            assert_eq!(
                refused.durable_locked_qc(),
                timed_out.durable_locked_qc(),
                "{tag}"
            );
            assert_eq!(
                refused.consecutive_timeouts(),
                timed_out.consecutive_timeouts(),
                "{tag}"
            );
            if justify_view == current {
                assert_eq!(refused.current_view(), current, "{tag}");
                assert_eq!(refused.consecutive_timeouts(), 2, "{tag}");
            }
        }
    }

    /// Review L1: after a restart the lock is the higher of the snapshot's
    /// and `locked_qc.bin`, which can be above the snapshot view (the snapshot
    /// of the lock's view failed to persist). After a TC at the lower view
    /// the honest leader proposes with its own lock as justify. The
    /// proposal is refused and nothing is voted. A lock above the view
    /// (6 with 8, 7 with 9): rule A takes the node to `lock.view + 1`. A lock
    /// for the view itself (6 with 6): no move under the strict rule; the
    /// node stays in 6 with its lock, and leaves it the ordinary way (here a
    /// TC for 6), after which the next leader's proposal with justify QC(6)
    /// is below its view and is voted.
    #[test]
    fn rule_a_and_a_restarted_node_whose_lock_is_not_below_its_view() {
        for (view, lock_view) in [(6u64, 8u64), (6, 6), (7, 9)] {
            let tag = format!("view={view} lock={lock_view}");
            let (probe, sks, vs, _rx, _log) = jqc_engine(7, view, 0, view);
            let lock = am33_qc(&probe, lock_view, JQC_BP, true, &sks, &vs);
            let (mut engine, _, _, mut rx, log) =
                jqc_engine_with(7, view, lock.clone(), 0, 0, view);
            assert!(engine.locked_qc().view >= engine.current_view(), "{tag}");

            let proposal = v131_proposal(&engine, view, JQC_B, lock.clone(), &sks);
            let result = engine.process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )));
            assert!(jqc_refused(&result, view), "{tag}: {result:?}");
            jqc_assert_lock_not_above_view(&engine, &tag);
            let expected_view = if lock_view > view {
                lock_view + 1
            } else {
                view
            };
            assert_eq!(engine.current_view(), expected_view, "{tag}");
            assert_eq!(engine.locked_qc(), &lock, "{tag}");
            engine
                .process_event(ConsensusEvent::BlockImportedWithParent {
                    block_hash: JQC_B,
                    parent_hash: JQC_BP,
                })
                .unwrap();
            assert_eq!(engine.last_voted_view(), 0, "{tag}");
            assert!(log.0.lock().unwrap().is_empty(), "{tag}");
            assert!(!jqc_has_vote(&jqc_outputs(&mut rx)), "{tag}");

            if lock_view == view {
                // The ordinary way out: the view after a TC for 6, then the
                // next leader's proposal over QC(6).
                let next = view + 1;
                assert_ne!(engine.leader_index_for_view(next), engine.my_index, "{tag}");
                engine.advance_to_view(next).unwrap();
                let block = B256::repeat_byte(0x56);
                let proposal = v131_proposal(&engine, next, block, lock.clone(), &sks);
                engine
                    .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                        proposal,
                    )))
                    .unwrap();
                engine
                    .process_event(ConsensusEvent::BlockImportedWithParent {
                        block_hash: block,
                        parent_hash: JQC_BP,
                    })
                    .unwrap();
                assert_eq!(engine.last_voted_view(), next, "{tag}");
                assert!(
                    jqc_outputs(&mut rx).iter().any(|o| matches!(
                        o,
                        EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v))
                            if v.view == next && v.block_hash == block
                    )),
                    "{tag}"
                );
            }
        }
    }

    /// The check inside `process_proposal` itself, for a caller that does
    /// not come through the message dispatch: refused, nothing voted, and
    /// the QC goes the standalone way (in place at the view, a jump above).
    #[test]
    fn process_proposal_itself_refuses_a_justify_not_below_the_view() {
        for justify_view in [5u64, 6, 8] {
            let (mut engine, sks, vs, mut rx, log) = jqc_engine(7, 5, 0, 5);
            let qc = am33_qc(&engine, justify_view, JQC_BP, false, &sks, &vs);
            let proposal = v131_proposal(&engine, 5, JQC_B, qc, &sks);
            let result = engine.process_proposal(proposal);
            assert!(jqc_refused(&result, 5), "{result:?}");
            jqc_assert_lock_not_above_view(&engine, "process_proposal");
            let view = if justify_view > 5 {
                justify_view + 1
            } else {
                5
            };
            assert_eq!(engine.current_view(), view);
            assert_eq!(engine.locked_qc().view, justify_view);
            assert_eq!(engine.last_voted_view(), 0);
            assert!(log.0.lock().unwrap().is_empty());
            assert!(!jqc_has_vote(&jqc_outputs(&mut rx)));
        }
    }

    /// The replay of the future-view buffer applies the same check: a
    /// proposal of this kind found in the buffer when its view is entered
    /// (it cannot get there through the dispatch, which refuses it first)
    /// is refused on replay; nothing is voted, and its QC is adopted in
    /// place (QC of the entered view) or moves the node on (a later QC).
    #[test]
    fn a_buffered_proposal_is_checked_again_when_it_is_replayed() {
        for justify_view in [6u64, 7, 9] {
            let (mut engine, sks, vs, mut rx, log) = jqc_engine(7, 5, 0, 6);
            let qc = am33_qc(&engine, justify_view, JQC_BP, false, &sks, &vs);
            let proposal = v131_proposal(&engine, 6, JQC_B, qc, &sks);
            engine
                .future_msg_buffer
                .push((6, ConsensusMessage::Proposal(proposal)));
            engine
                .process_event(ConsensusEvent::BlockImportedWithParent {
                    block_hash: JQC_B,
                    parent_hash: JQC_BP,
                })
                .unwrap();
            let _ = jqc_outputs(&mut rx);

            engine.advance_to_view(6).unwrap();

            jqc_assert_lock_not_above_view(&engine, "replay");
            let view = if justify_view > 6 {
                justify_view + 1
            } else {
                6
            };
            assert_eq!(engine.current_view(), view);
            assert_eq!(engine.locked_qc().view, justify_view);
            assert_eq!(engine.last_voted_view(), 0);
            assert!(engine.future_msg_buffer.is_empty());
            assert!(engine.proposal_equivocation_tracker.is_empty());
            assert!(log.0.lock().unwrap().is_empty());
            assert!(!jqc_has_vote(&jqc_outputs(&mut rx)));
        }
    }

    /// The other side of the rule: the leader's proposal with a justify QC
    /// for an earlier view (the view before, and lower) is taken and gets
    /// the vote.
    #[test]
    fn a_justify_below_the_view_is_accepted_and_voted() {
        for justify_view in [4u64, 3, 1] {
            let (mut engine, sks, vs, mut rx, log) = jqc_engine(7, 5, 0, 5);
            let qc = am33_qc(&engine, justify_view, JQC_P, false, &sks, &vs);
            let good = v131_proposal(&engine, 5, JQC_BP, qc, &sks);
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(good)))
                .unwrap();
            assert_eq!(engine.locked_qc().view, justify_view);
            engine
                .process_event(ConsensusEvent::BlockImportedWithParent {
                    block_hash: JQC_BP,
                    parent_hash: JQC_P,
                })
                .unwrap();
            let outputs = jqc_outputs(&mut rx);
            assert!(
                outputs.iter().any(|o| matches!(
                    o,
                    EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v))
                        if v.view == 5 && v.block_hash == JQC_BP
                )),
                "justify {justify_view}: {outputs:?}"
            );
            assert!(
                !outputs
                    .iter()
                    .any(|o| matches!(o, EngineOutput::EquivocationDetected { .. }))
            );
            assert_eq!(*log.0.lock().unwrap(), vec!["vote:5".to_string()]);
        }
    }

    // ── Round-1 extends-justify on every profile (n42-52 ruling
    // 2026-12-09). Permanent forms of the audit cases: the native
    // optimistic vote signed a block whose parent was not the justify
    // block. No profile may vote there. ──

    fn vej_outputs(rx: &mut mpsc::Receiver<EngineOutput>) -> (usize, usize) {
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let votes = outputs
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
                )
            })
            .count();
        let commit_votes = outputs
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(_))
                )
            })
            .count();
        (votes, commit_votes)
    }

    /// AM48 1.2 (step 2): the leader's valid Proposal(2) carrying
    /// PrepareQC(1) moves this node from view 1 to 2, and before leaving
    /// view 1 it casts CommitVote(1) on the justify block (no proposal of
    /// view 1 is held, so the R2 ancestry check does not judge it; the test
    /// engine has no AM35 store to hold it). Drains the outputs of that
    /// delivery and checks the only vote among them is exactly that one,
    /// so the counts that follow are about the view-2 block under test.
    fn vej_left_view_1_with_commit_vote_on(
        rx: &mut mpsc::Receiver<EngineOutput>,
        justify: B256,
    ) {
        let outputs: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let votes: Vec<_> = outputs
            .iter()
            .filter_map(|o| match o {
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v)) => {
                    Some((false, v.view, v.block_hash))
                }
                EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(v)) => {
                    Some((true, v.view, v.block_hash))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            votes,
            vec![(true, 1, justify)],
            "AM48 1.2: CommitVote(1) on the justify block before leaving view 1, nothing else"
        );
    }

    fn vej_import(engine: &mut ConsensusEngine, block_hash: B256, parent_hash: B256) {
        engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash,
                parent_hash,
            })
            .expect("import is reported");
    }

    /// A native view-2 proposal for `block` justified by QC(1) on
    /// `justify_block`.
    fn vej_native_proposal(
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
        block: B256,
        justify_block: B256,
    ) -> Proposal {
        let mut proposal = signed_test_proposal(2, block, 2, &sks[2]);
        proposal.justify_qc = build_test_prepare_qc(1, justify_block, sks, vs, &[0, 1, 2]);
        proposal
    }

    /// Native: whether a Round-1 vote for `block` leaves, with the import
    /// reporting `header_parent` before (`import_first`) or after the
    /// proposal.
    fn vej_native_vote_cast(
        block: B256,
        header_parent: B256,
        justify_block: B256,
        import_first: bool,
    ) -> bool {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        assert!(!engine.signing_profile.is_gov5(), "native signing profile");
        assert!(
            !engine.vote_rules.round1_needs_execution(),
            "native vote rules"
        );
        if import_first {
            vej_import(&mut engine, block, header_parent);
            while rx.try_recv().is_ok() {}
        }
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                vej_native_proposal(&sks, &vs, block, justify_block),
            )))
            .expect("proposal accepted");
        assert_eq!(engine.current_view(), 2);
        if !import_first {
            assert_eq!(vej_outputs(&mut rx).0, 0, "no vote on the proposal alone");
            vej_import(&mut engine, block, header_parent);
        }
        vej_outputs(&mut rx).0 > 0
    }

    /// Profile 1: the same question under H2-v4 signing and PROFILE1 rules.
    fn vej_p1_vote_cast(block: B256, header_parent: B256, justify_block: B256) -> bool {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        enable_test_h2(&mut engine);
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
        let mut proposal = signed_h2_test_proposal(&engine, 2, block, 2, &sks[2]);
        let mut collector = crate::protocol::quorum::VoteCollector::new(1, justify_block, vs.len());
        let message = engine.signing_profile.vote_message(1, justify_block);
        for i in [0u32, 1, 2] {
            collector
                .add_vote(i, engine.signing_profile.sign(&sks[i as usize], &message))
                .unwrap();
        }
        proposal.justify_qc = collector
            .build_qc_with_profile_message(&vs, &message, engine.signing_profile)
            .unwrap();
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("proposal accepted");
        assert_eq!(engine.current_view(), 2);
        assert_eq!(vej_outputs(&mut rx).0, 0, "no vote before the import");
        vej_import(&mut engine, block, header_parent);
        vej_outputs(&mut rx).0 > 0
    }

    /// Audit case (a): the header's parent is not the justify block. No
    /// vote in either arrival order; the control (parent == justify) votes.
    #[test]
    fn audit_optvote_a_parent_not_justify_block() {
        let (justify, unrelated, block) = (
            B256::repeat_byte(0xA1),
            B256::repeat_byte(0x77),
            B256::repeat_byte(0xB2),
        );
        assert!(!vej_native_vote_cast(block, unrelated, justify, false));
        assert!(!vej_native_vote_cast(block, unrelated, justify, true));
        assert!(
            vej_native_vote_cast(block, justify, justify, false),
            "control"
        );
        assert!(
            vej_native_vote_cast(block, justify, justify, true),
            "control"
        );
    }

    /// Audit case (b): the justify QC certifies another block of the
    /// parent's view. No vote.
    #[test]
    fn audit_optvote_b_justify_certifies_other_block_same_view() {
        let (header_parent, justify_other, block) = (
            B256::repeat_byte(0xD1),
            B256::repeat_byte(0xE1),
            B256::repeat_byte(0xB3),
        );
        assert!(!vej_native_vote_cast(
            block,
            header_parent,
            justify_other,
            false
        ));
        assert!(!vej_native_vote_cast(
            block,
            header_parent,
            justify_other,
            true
        ));
    }

    /// Profile 1 under the same cases: no vote in (a) or (b); the control
    /// votes, and only once the import has reported the parent (the
    /// parent arrives after the proposal, in the same view).
    #[test]
    fn audit_optvote_p1_control() {
        let a = vej_p1_vote_cast(
            B256::repeat_byte(0xB2),
            B256::repeat_byte(0x77),
            B256::repeat_byte(0xA1),
        );
        let b = vej_p1_vote_cast(
            B256::repeat_byte(0xB3),
            B256::repeat_byte(0xD1),
            B256::repeat_byte(0xE1),
        );
        let control = vej_p1_vote_cast(
            B256::repeat_byte(0xB4),
            B256::repeat_byte(0xA1),
            B256::repeat_byte(0xA1),
        );
        assert!(!a, "P1 case (a) votes");
        assert!(!b, "P1 case (b) votes");
        assert!(control, "P1 control abstains");
    }

    /// R2 ancestry: a PrepareQC for a block this node abstained on (its
    /// parent is not the justify block of the held proposal) gets no
    /// CommitVote.
    #[test]
    fn vej_commit_vote_refused_when_the_parent_is_not_the_justify_block() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let (justify, block) = (B256::repeat_byte(0xA1), B256::repeat_byte(0xB5));
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                vej_native_proposal(&sks, &vs, block, justify),
            )))
            .unwrap();
        vej_left_view_1_with_commit_vote_on(&mut rx, justify);
        vej_import(&mut engine, block, B256::repeat_byte(0x77));
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 2,
                    block_hash: block,
                    qc: build_test_prepare_qc(2, block, &sks, &vs, &[1, 2, 3]),
                },
            )))
            .unwrap();
        assert_eq!(vej_outputs(&mut rx), (0, 0), "no R1, no R2");
    }

    /// R2 ancestry: a PrepareQC whose block's parent is not known here (the
    /// import is late, Syncing, or never completes) is not judged: the
    /// CommitVote leaves, and the late import then releases no Round-1 vote
    /// below the CommitVote.
    #[test]
    fn vej_commit_vote_with_the_parent_unknown_is_not_held() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let (justify, block) = (B256::repeat_byte(0xA1), B256::repeat_byte(0xB6));
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                vej_native_proposal(&sks, &vs, block, justify),
            )))
            .unwrap();
        vej_left_view_1_with_commit_vote_on(&mut rx, justify);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 2,
                    block_hash: block,
                    qc: build_test_prepare_qc(2, block, &sks, &vs, &[1, 2, 3]),
                },
            )))
            .unwrap();
        assert_eq!(vej_outputs(&mut rx), (0, 1), "R2 leaves; no R1");
        vej_import(&mut engine, block, justify);
        assert_eq!(vej_outputs(&mut rx), (0, 0), "no R1 below the R2");
    }

    /// R1 and R2 with relayed copies: the proposer's signature does not
    /// cover the justify, so a copy may carry another verified one. Under
    /// P2P-OPEN row 3 (n42-52, swapped justify; before it the Round-1 vote
    /// stayed bound to the first justify, N6) the Round-1 vote is cast with
    /// the copy's justify the block's parent matches, and the CommitVote
    /// links through any copy's justify block.
    #[test]
    fn vej_commit_vote_links_through_a_relayed_copys_justify() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let (first, second, block) = (
            B256::repeat_byte(0xA1),
            B256::repeat_byte(0xA2),
            B256::repeat_byte(0xB9),
        );
        for justify in [first, second] {
            engine
                .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                    vej_native_proposal(&sks, &vs, block, justify),
                )))
                .unwrap();
            if justify == first {
                // The first copy moved the node from view 1; the second is
                // a view-2 message and moves nothing.
                vej_left_view_1_with_commit_vote_on(&mut rx, first);
            }
        }
        vej_import(&mut engine, block, second);
        assert_eq!(
            vej_outputs(&mut rx),
            (1, 0),
            "R1 with the second copy's justify, the one the parent matches"
        );
        assert_eq!(
            engine
                .pending_proposal
                .as_ref()
                .map(|pending| pending.justify_block),
            Some(second)
        );
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 2,
                    block_hash: block,
                    qc: build_test_prepare_qc(2, block, &sks, &vs, &[1, 2, 3]),
                },
            )))
            .unwrap();
        assert_eq!(
            vej_outputs(&mut rx),
            (0, 1),
            "R2 links through the second copy"
        );
    }

    /// AM42 rejoin on a standing proposal whose block data is here but whose
    /// parent is not known yet: the node waits for the import instead of
    /// giving the view up, and the import then votes.
    #[test]
    fn vej_rejoin_waits_for_the_parent_instead_of_timing_out() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let (justify, block) = (B256::repeat_byte(0xA1), B256::repeat_byte(0xBA));
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                vej_native_proposal(&sks, &vs, block, justify),
            )))
            .unwrap();
        engine
            .process_event(ConsensusEvent::BlockImported(block))
            .unwrap();
        while rx.try_recv().is_ok() {}
        assert_eq!(
            engine.enter_live(false).unwrap(),
            crate::RejoinEntry::AwaitingProposal
        );
        assert_eq!(engine.last_timeout_view(), 0, "no Timeout signed");
        vej_import(&mut engine, block, justify);
        assert_eq!(vej_outputs(&mut rx).0, 1);
    }

    /// Parentless evidence (the native cached-data path, and the
    /// `N42_COLOCATED_VOTE` route) releases no Round-1 vote; the import that
    /// reports the justify block as parent does.
    #[test]
    fn vej_parentless_evidence_releases_no_vote() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let (justify, block) = (B256::repeat_byte(0xA1), B256::repeat_byte(0xB8));
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                vej_native_proposal(&sks, &vs, block, justify),
            )))
            .unwrap();
        vej_left_view_1_with_commit_vote_on(&mut rx, justify);
        engine
            .process_event(ConsensusEvent::BlockImported(block))
            .unwrap();
        assert_eq!(vej_outputs(&mut rx), (0, 0), "no vote on block data alone");
        vej_import(&mut engine, block, justify);
        assert_eq!(vej_outputs(&mut rx), (1, 0));
    }

    /// Honest R2 without a Round-1 vote (a TC entry or catch-up: the
    /// proposal was never seen here): the CommitVote leaves; the ancestry
    /// check holds back no R2 it cannot judge.
    #[test]
    fn vej_commit_vote_without_a_proposal_is_not_refused() {
        let (mut engine, sks, vs, mut rx) = make_engine(4, 0);
        let block = B256::repeat_byte(0xB7);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::PrepareQC(
                n42_primitives::consensus::PrepareQC {
                    view: 1,
                    block_hash: block,
                    qc: build_test_prepare_qc(1, block, &sks, &vs, &[1, 2, 3]),
                },
            )))
            .unwrap();
        assert_eq!(vej_outputs(&mut rx), (0, 1));
    }

    // ── N4 on every Round-1 release (follow-up of #166, delta review LOW-1):
    // a vote withheld because the lock rose above the proposal's justify is
    // not released by a relayed copy or by the AM42 rejoin. ──

    /// View 5 on engine 3: the proposal for `block` justified by QC(3) on
    /// `x`, then a Timeout whose QC(4) on `y` raises the lock to 4, then the
    /// import reporting `x` as parent: the deferred vote is withheld (N4).
    fn n4_withheld_vote(
        block: B256,
        x: B256,
        y: B256,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        let (mut engine, sks, vs, mut rx, _log) = am38_engine_at(5);
        let leader = engine.leader_index_for_view(5);
        let mut proposal = signed_test_proposal(5, block, leader, &sks[leader as usize]);
        proposal.justify_qc = build_test_prepare_qc(3, x, &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .unwrap();
        let qc4 = build_test_prepare_qc(4, y, &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(am38_timeout(5, 0, qc4, &sks)))
            .unwrap();
        assert_eq!(engine.locked_qc().view, 4);
        vej_import(&mut engine, block, x);
        assert_eq!(vej_outputs(&mut rx).0, 0, "N4 withholds the release");
        (engine, sks, vs, rx)
    }

    #[test]
    fn n4_a_relayed_copy_does_not_release_a_withheld_vote() {
        let (block, x, y) = (
            B256::repeat_byte(0x5B),
            B256::repeat_byte(0x33),
            B256::repeat_byte(0x44),
        );
        let (mut engine, sks, vs, mut rx) = n4_withheld_vote(block, x, y);
        let leader = engine.leader_index_for_view(5);
        let mut copy = signed_test_proposal(5, block, leader, &sks[leader as usize]);
        copy.justify_qc = build_test_prepare_qc(4, y, &sks, &vs, &[0, 1, 2]);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(copy)))
            .unwrap();
        assert_eq!(vej_outputs(&mut rx).0, 0, "the copy releases nothing");
    }

    #[test]
    fn n4_the_rejoin_does_not_release_a_withheld_vote() {
        let (block, x, y) = (
            B256::repeat_byte(0x5C),
            B256::repeat_byte(0x33),
            B256::repeat_byte(0x44),
        );
        let (mut engine, _sks, _vs, mut rx) = n4_withheld_vote(block, x, y);
        engine.enter_live(false).unwrap();
        assert_eq!(vej_outputs(&mut rx).0, 0, "the rejoin releases nothing");
    }

    /// #166 delta review LOW-2: parentless evidence releases no Round-1 vote
    /// even under a genesis justify (the first view): the cached-data path
    /// (`N42_COLOCATED_VOTE=1`) cannot vote before the import reports the
    /// block with its parent.
    #[test]
    fn genesis_justify_vote_waits_for_a_parent_too() {
        let (mut engine, sks, _vs, mut rx) = make_engine(4, 0);
        let block = B256::repeat_byte(0x6A);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                signed_test_proposal(1, block, 1, &sks[1]),
            )))
            .unwrap();
        engine
            .process_event(ConsensusEvent::BlockImported(block))
            .unwrap();
        assert_eq!(vej_outputs(&mut rx).0, 0, "no vote on parentless evidence");
        vej_import(&mut engine, block, B256::repeat_byte(0x01));
        assert_eq!(vej_outputs(&mut rx).0, 1, "the import with a parent votes");
    }

    /// LOW-2 at the AM42 rejoin: under a genesis justify, parentless
    /// evidence leaves the node waiting for the import, not timing out.
    #[test]
    fn genesis_justify_rejoin_waits_for_a_parent() {
        let (mut engine, sks, _vs, mut rx) = make_engine(4, 0);
        let block = B256::repeat_byte(0x6B);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                signed_test_proposal(1, block, 1, &sks[1]),
            )))
            .unwrap();
        engine
            .process_event(ConsensusEvent::BlockImported(block))
            .unwrap();
        while rx.try_recv().is_ok() {}
        assert_eq!(
            engine.enter_live(false).unwrap(),
            crate::RejoinEntry::AwaitingProposal
        );
        vej_import(&mut engine, block, B256::repeat_byte(0x01));
        assert_eq!(vej_outputs(&mut rx).0, 1);
    }

    // ── LOW-2 must not stop a normal start (n42-52, 2026-12-09): the first
    // block after a fresh genesis, and after a restore from a CP1/checkpoint
    // anchor, is voted once its import reports the parent. ──

    /// The genesis block hash a fresh chain's first block builds on.
    const START_GENESIS_HASH: B256 = B256::repeat_byte(0x10);

    /// Profile 1 on `engine` (H2-v4 signing, PROFILE1 vote rules).
    fn start_profile1(engine: &mut ConsensusEngine) {
        enable_test_h2(engine);
        engine.set_vote_rules(crate::VoteRules::PROFILE1);
    }

    /// The first block in view `view` from its leader, justified by
    /// `justify` (the genesis QC on a fresh chain).
    fn start_proposal(
        engine: &ConsensusEngine,
        sks: &[n42_primitives::BlsSecretKey],
        view: ViewNumber,
        block: B256,
        justify: QuorumCertificate,
    ) -> Proposal {
        let leader = engine.leader_index_for_view(view);
        assert_ne!(
            leader, engine.my_index,
            "the test node follows in this view"
        );
        let mut proposal = if engine.signing_profile.is_gov5() {
            signed_h2_test_proposal(engine, view, block, leader, &sks[leader as usize])
        } else {
            signed_test_proposal(view, block, leader, &sks[leader as usize])
        };
        proposal.justify_qc = justify;
        proposal
    }

    /// A QC on `block` in `view` under `engine`'s signing profile.
    fn start_qc(
        engine: &ConsensusEngine,
        sks: &[n42_primitives::BlsSecretKey],
        vs: &ValidatorSet,
        view: ViewNumber,
        block: B256,
    ) -> QuorumCertificate {
        let mut collector = crate::protocol::quorum::VoteCollector::new(view, block, vs.len());
        let message = engine.signing_profile.vote_message(view, block);
        for i in [1u32, 2, 3] {
            collector
                .add_vote(i, engine.signing_profile.sign(&sks[i as usize], &message))
                .unwrap();
        }
        collector
            .build_qc_with_profile_message(vs, &message, engine.signing_profile)
            .unwrap()
    }

    /// The proposal arrives, no vote; the import reports the block with
    /// `parent`; exactly one vote for it in `view`.
    fn assert_first_block_voted(
        engine: &mut ConsensusEngine,
        rx: &mut mpsc::Receiver<EngineOutput>,
        proposal: Proposal,
        parent: B256,
    ) {
        let (view, block) = (proposal.view, proposal.block_hash);
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("the first block's proposal is accepted");
        while rx.try_recv().is_ok() {}
        vej_import(engine, block, parent);
        let votes: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|o| match o {
                EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v)) => {
                    Some((v.view, v.block_hash))
                }
                _ => None,
            })
            .collect();
        assert_eq!(votes, vec![(view, block)], "the first block is voted");
    }

    /// (i) Native, fresh genesis: view 1, genesis justify, the import
    /// reports the genesis block as parent; the vote leaves.
    #[test]
    fn start_native_fresh_genesis_votes_the_first_block() {
        let (mut engine, sks, _vs, mut rx) = make_engine(4, 0);
        let proposal = start_proposal(
            &engine,
            &sks,
            1,
            B256::repeat_byte(0x11),
            QuorumCertificate::genesis(),
        );
        assert_first_block_voted(&mut engine, &mut rx, proposal, START_GENESIS_HASH);
    }

    /// (i) Profile 1, fresh genesis: the same under H2-v4 signing and
    /// PROFILE1 rules.
    #[test]
    fn start_profile1_fresh_genesis_votes_the_first_block() {
        let (mut engine, sks, _vs, mut rx) = make_engine(4, 0);
        start_profile1(&mut engine);
        let proposal = start_proposal(
            &engine,
            &sks,
            1,
            B256::repeat_byte(0x12),
            QuorumCertificate::genesis(),
        );
        assert_first_block_voted(&mut engine, &mut rx, proposal, TEST_H2_GENESIS);
    }

    /// A node restored at `view` with lock and committed QC `anchor_qc`
    /// (the CP1/checkpoint anchor; the genesis QC for a bundle that
    /// carries none).
    fn start_restored(
        view: ViewNumber,
        anchor_qc: QuorumCertificate,
        profile1: bool,
    ) -> (
        ConsensusEngine,
        Vec<n42_primitives::BlsSecretKey>,
        ValidatorSet,
        mpsc::Receiver<EngineOutput>,
    ) {
        let (fresh, sks, vs, _) = make_engine(4, 0);
        let (output_tx, rx) = mpsc::channel(256);
        let mut engine = ConsensusEngine::with_recovered_state(
            0,
            sks[0].clone(),
            fresh.epoch_manager,
            60_000,
            120_000,
            output_tx,
            view,
            anchor_qc.clone(),
            anchor_qc,
            0,
            0,
        );
        if profile1 {
            start_profile1(&mut engine);
        }
        (engine, sks, vs, rx)
    }

    /// The anchor QC (view 6 on the anchor block) under each profile's
    /// signing: built on a fresh engine of that profile.
    fn start_anchor_qc(profile1: bool, anchor: B256) -> QuorumCertificate {
        let (mut signer, sks, vs, _) = make_engine(4, 0);
        if profile1 {
            start_profile1(&mut signer);
        }
        start_qc(&signer, &sks, &vs, 6, anchor)
    }

    /// (ii) Restored from a checkpoint anchor with its QC (view 6 on the
    /// anchor block, restart in view 7): the first block after the restore,
    /// justified by the anchor QC, is voted once the import reports the
    /// anchor block as parent. Native and Profile 1.
    #[test]
    fn start_restored_from_an_anchor_qc_votes_the_first_block() {
        let anchor = B256::repeat_byte(0xC1);
        for profile1 in [false, true] {
            let qc = start_anchor_qc(profile1, anchor);
            let (mut engine, sks, _vs, mut rx) = start_restored(7, qc.clone(), profile1);
            let proposal = start_proposal(&engine, &sks, 7, B256::repeat_byte(0xC2), qc);
            assert_first_block_voted(&mut engine, &mut rx, proposal, anchor);
        }
    }

    /// (ii) Restored above genesis without a QC (lock and commit QC are the
    /// genesis QC, restart in view 7), the first block justified by the
    /// genesis QC on a parent that is not genesis. Native: voted. Profile 1:
    /// no vote, the genesis QC justifies only a child of genesis (ruling,
    /// 2026-12-22; the node also refuses such a start from a bundle).
    #[test]
    fn start_restored_without_a_qc_votes_the_first_block_on_native_only() {
        let anchor = B256::repeat_byte(0xC3);
        let block = B256::repeat_byte(0xC4);
        let genesis_qc = QuorumCertificate::genesis;

        let (mut engine, sks, _vs, mut rx) = start_restored(7, genesis_qc(), false);
        let proposal = start_proposal(&engine, &sks, 7, block, genesis_qc());
        assert_first_block_voted(&mut engine, &mut rx, proposal, anchor);

        let (mut engine, sks, _vs, mut rx) = start_restored(7, genesis_qc(), true);
        let proposal = start_proposal(&engine, &sks, 7, block, genesis_qc());
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(
                proposal,
            )))
            .expect("the proposal itself is valid");
        vej_import(&mut engine, block, anchor);
        assert!(e7a_votes(&drain(&mut rx)).is_empty());
    }
}
