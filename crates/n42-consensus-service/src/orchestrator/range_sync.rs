//! Orchestrator side of the range catch-up client (`crate::range_catchup`).
//!
//! Handover with the existing paths (one importer at a time, no height
//! imported twice):
//! - The client activates only from the missing-parent branch of
//!   `handle_h2_v4_gov5_block`, when an authenticated block sits more than
//!   `activate_gap` heights above the execution head. While it is active that
//!   branch no longer walks the parent hash backwards; the bound block is
//!   staged as before and becomes the client's link and loose anchor.
//! - The client imports only `head + 1` whose parent is the head, on the
//!   orchestrator task, and never at or above the lowest height staged by the
//!   live path (`stop_at`), except a staged direct successor of the head,
//!   which bounds nothing (see `range_stop_at`). The staged suffix is released by the existing
//!   `release_ready_h2_v4_catchup_blocks` once the head reaches it. Both
//!   check the head before every import, and the task runs one at a time.
//! - A block whose header view does not exceed the execution-validated view
//!   (a leader tenure repeats views) imports without a forkchoice update and
//!   leaves the execution head where it was. The client then continues from
//!   its own position, and the staged suffix is released on top of it.
//! - When the client stops (caught up, stalled, diverged, or the execution
//!   layer keeps refusing), the reverse hash walk resumes from the staged
//!   suffix. That walk is not governed by `N42_SYNC_ANCHOR`, so `enforce` is
//!   not a security boundary yet.
//! - It never starts while blocks wait in the background import queue (a
//!   follower lagging at peak load holds those blocks already) or when the
//!   execution layer is delegated to an owner node (`N42_EL_OWNER_RPC`).
//! - While caught up the client does nothing: no per-block work, no timer,
//!   and the decode lane is not polled.

use super::ConsensusService;
use super::range_import::BatchEnd;
use crate::h2_finality::{H2V4AnchorVerdict, verify_h2_v4_sync_anchor};
use crate::range_catchup::{
    AnchorMode, CommitQcRejection, Deactivation, ExtraQc, QcCheck, RangeBlock, RangeReply,
    extra_qc, verify_commit_qc_reply,
};
use alloy_primitives::B256;
use metrics::{counter, gauge};
use n42_consensus::{ConsensusEngine, ValidatorSet};
use n42_network::h2_v4::H2V4ChainIdentity;
use n42_network::h2_wire::H2QuorumCertificate;
use n42_network::{CommitQcRequest, Gov5BlockError, Gov5CommitQcOutcome, Gov5RangeOutcome, PeerId};
use std::collections::HashSet;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

/// Blocks imported per wake-up; the loop yields to consensus between batches.
const RANGE_IMPORT_BATCH: usize = 32;

/// Adoptions of the CP1 anchor QC tried before the node starts without it.
/// The engine refuses one only for a full (or closed) output channel; the
/// loop drains that channel between tries.
pub(super) const CP1_ANCHOR_MAX_ATTEMPTS: u32 = 8;

/// The anchor mode the client starts with: off when this key's execution
/// layer is delegated to an owner node (it does not execute, so it has
/// nothing to catch up), else `N42_SYNC_ANCHOR`.
pub(super) fn range_anchor_mode() -> AnchorMode {
    if std::env::var_os("N42_EL_OWNER_RPC").is_some_and(|owner| !owner.is_empty()) {
        AnchorMode::Off
    } else {
        AnchorMode::from_env()
    }
}

/// A range reply decoded off the orchestrator loop.
pub(super) type RangeDecoded = (PeerId, u64, RangeReply);

/// Decoded replies on their way back to the loop. A decode task sends only
/// while the round it was started in is current, under the same lock that
/// [`Self::retire`] takes, so once a round is retired nothing of it is held:
/// queued results are drained and late ones are dropped by their task.
pub(super) struct RangeDecodeLane {
    pub(super) tx: mpsc::UnboundedSender<RangeDecoded>,
    pub(super) rx: mpsc::UnboundedReceiver<RangeDecoded>,
    round: std::sync::Arc<std::sync::Mutex<u64>>,
    /// Held by every running decode task.
    pub(super) running: std::sync::Arc<()>,
}

impl RangeDecodeLane {
    pub(super) fn new() -> Self {
        // Bounded by the client's requests in flight.
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx,
            round: Default::default(),
            running: Default::default(),
        }
    }

    /// Decodes `rlps` on the blocking pool and queues the result, unless the
    /// round has been retired by then.
    pub(super) fn decode(&self, source: PeerId, start: u64, rlps: Vec<Vec<u8>>, profile1: bool) {
        let lane = self.tx.clone();
        let round = self.round.clone();
        let running = self.running.clone();
        let started = *round
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tokio::task::spawn_blocking(move || {
            let reply = decode_range_reply(rlps, profile1);
            let current = round
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *current == started {
                let _ = lane.send((source, start, reply));
            }
            drop(running);
        });
    }

    /// The tasks running now: each holds a copy until it has sent its result.
    pub(super) fn running_now(&mut self) -> std::sync::Arc<()> {
        std::mem::take(&mut self.running)
    }

    /// Ends the current round: drops every queued result and makes decode
    /// tasks still running drop theirs.
    pub(super) fn retire(&mut self) {
        let mut round = self
            .round
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *round = round.wrapping_add(1);
        while self.rx.try_recv().is_ok() {}
    }
}

/// Strict header-QC check: the set of the QC's own epoch from the engine
/// (current, staged next or historical) or an entry of the epoch schedule
/// file for exactly that epoch, with no fallback to the current, the last
/// scheduled or a same-size set (sync standard section 3.3). The schedule
/// file does not record validator changes voted on chain, so an earlier
/// entry says nothing about a later epoch.
///
/// `fixed_set` is the set of every epoch on a chain whose membership cannot
/// change: on Profile 1 the genesis set (AM5, AM40). It is the QC's own
/// epoch set there, not a fallback, and resolves an epoch the engine has not
/// reached yet: a catch-up that imports by range does not move the view, so
/// without it the first commit_qc anchor past an epoch boundary stayed
/// unverifiable until live consensus moved the engine (CU1 cu4: block 10801
/// waited 25 s for the first live view).
pub(super) fn range_qc_check(
    engine: &ConsensusEngine,
    schedule: Option<&crate::epoch_schedule::EpochSchedule>,
    identity: Option<H2V4ChainIdentity>,
    fixed_set: Option<&ValidatorSet>,
    qc: &H2QuorumCertificate,
) -> QcCheck {
    let Some(identity) = identity else {
        return QcCheck::UnknownEpoch;
    };
    // No fault of the sender's, and nothing to go by.
    if n42_consensus::void_views::is_void(qc.view)
        && !n42_consensus::void_views::speaks_against_head(qc.view, qc.block_hash)
    {
        return QcCheck::UnknownEpoch;
    }
    let epochs = engine.epoch_manager();
    let set = fixed_set
        .cloned()
        .or_else(|| epochs.known_validator_set_for_view(qc.view).cloned())
        .or_else(|| {
            schedule
                .and_then(|schedule| schedule.get_for_epoch(epochs.epoch_for_view(qc.view)))
                .and_then(|(validators, fault_tolerance)| {
                    ValidatorSet::try_new(validators, fault_tolerance).ok()
                })
        });
    let Some(set) = set else {
        return QcCheck::UnknownEpoch;
    };
    match verify_h2_v4_sync_anchor(qc, identity, &set) {
        H2V4AnchorVerdict::Verified => QcCheck::Verified,
        H2V4AnchorVerdict::PrepareDomain => QcCheck::PrepareDomain,
        H2V4AnchorVerdict::Invalid => QcCheck::Invalid,
    }
}

/// The certificates beside the chain of one range reply that are checked: a sound reply has
/// one at most, and every check runs on the task that votes.
const BESIDE_CHECKS: usize = 4;

/// The certificates in the headers of a range reply for blocks that are not on the chain
/// of its blocks, as far as the reply shows it, each once: they may be on another chain.
/// At most [`BESIDE_CHECKS`].
fn certified_beside(reply: &RangeReply) -> Vec<H2QuorumCertificate> {
    let RangeReply::Blocks(blocks) = reply else {
        return Vec::new();
    };
    let blocks = || blocks.iter().flatten();
    let (mut chain, mut tip) = (HashSet::new(), None);
    for block in blocks() {
        if tip.is_none_or(|tip| tip == block.parent) {
            chain.extend([block.hash, block.parent]);
            tip = Some(block.hash);
        }
    }
    let mut seen = HashSet::new();
    blocks()
        .filter_map(|block| match &block.qc {
            ExtraQc::Present(qc) if !chain.contains(&qc.block_hash) => Some(qc),
            _ => None,
        })
        .filter(|qc| seen.insert((qc.view, qc.block_hash)))
        .take(BESIDE_CHECKS)
        .cloned()
        .collect()
}

/// The view that a quorum certificate leads to; 0 when it does not verify.
pub(super) const fn view_entered_on(qc: &H2QuorumCertificate, check: QcCheck) -> u64 {
    match check {
        QcCheck::Verified | QcCheck::PrepareDomain => qc.view.saturating_add(1),
        QcCheck::Invalid | QcCheck::UnknownEpoch => 0,
    }
}

/// The blocks of a reply up to the first one that is void on this chain; a reply that begins
/// with one holds nothing for this node.
fn decode_range_reply(rlps: Vec<Vec<u8>>, profile1: bool) -> RangeReply {
    let mut blocks = Vec::with_capacity(rlps.len());
    for rlp in rlps {
        let block = match n42_network::decode_block_rlp_for(&rlp, profile1) {
            Ok(block) => read_range_block(block, rlp),
            Err(Gov5BlockError::VoidView { view }) if blocks.is_empty() => {
                return RangeReply::Void(view);
            }
            Err(Gov5BlockError::VoidView { .. }) => break,
            Err(error) => Err(error.to_string()),
        };
        blocks.push(block);
    }
    RangeReply::Blocks(blocks)
}

fn read_range_block(
    block: n42_network::Gov5GossipBlock,
    rlp: Vec<u8>,
) -> Result<RangeBlock, String> {
    let view = n42_network::gov5_header_view(&block.header).map_err(|error| error.to_string())?;
    Ok(RangeBlock {
        number: block.header.number,
        hash: block.block_hash,
        parent: block.header.parent_hash,
        view,
        qc: extra_qc(block.header.extra_data.as_ref()),
        rlp,
    })
}

impl ConsensusService {
    /// The engine's last committed QC as a strict range anchor, unless it is
    /// kept unverified at restore (AM50 7a; #170 delta review item 5): a
    /// marked QC authenticates nothing until it is checked.
    fn note_committed_strict_anchor(&mut self) {
        let committed = self.engine.last_committed_qc();
        if !self.engine.unverified_at_restore(committed) {
            let hash = committed.block_hash;
            self.range_catchup.note_strict_anchor(hash);
        }
    }

    /// Called only when an authenticated block's parent is missing. Returns
    /// true when the range client owns the gap (the caller then skips the
    /// reverse hash walk).
    pub(super) fn consider_range_catchup(&mut self, block: &n42_network::Gov5GossipBlock) -> bool {
        if self.h2_v4_identity.is_none() || self.range_catchup.mode() == AnchorMode::Off {
            return false;
        }
        let was_active = self.range_catchup.is_active();
        // A follower lagging behind its own background imports holds those
        // blocks already; the range client would download them again.
        if !was_active && (self.bg_import_in_flight || !self.bg_import_queue.is_empty()) {
            return false;
        }
        if !self.range_catchup.activate(
            self.head_block_number,
            block.header.number,
            std::time::Instant::now(),
        ) {
            return false;
        }
        // On Profile 1 only a strict anchor releases blocks: a certificate
        // stands behind each of them (devlog-300). Do not let a loose one do so.
        // The bound block authenticates its own hash (any consensus binding,
        // hence loose) and links the fetched chain to anchors above it.
        self.range_catchup.note_link(
            block.block_hash,
            block.header.parent_hash,
            block.header.number,
        );
        self.range_catchup.note_loose_anchor(block.block_hash);
        if !was_active {
            // Replies of an earlier round still in the lane are stale.
            self.range_decoded.retire();
            // AM50 (PR #170 second review, LOW-C): a lock or committed QC
            // unverified at restore authenticates nothing until it is
            // checked.
            self.note_committed_strict_anchor();
            if !self.engine.unverified_at_restore(self.engine.locked_qc()) {
                self.range_catchup
                    .note_loose_anchor(self.engine.locked_qc().block_hash);
            }
            let bound: Vec<B256> = self
                .h2_v4_block_views
                .iter()
                .filter(|(_, view)| **view > 0)
                .map(|(hash, _)| *hash)
                .collect();
            for hash in bound {
                self.range_catchup.note_loose_anchor(hash);
            }
            counter!("n42_range_catchup_activations_total").increment(1);
            info!(
                target: "n42::interop::range",
                mode = self.range_catchup.mode().as_str(),
                head = self.head_block_number,
                target = block.header.number,
                "range catch-up started"
            );
        }
        true
    }

    /// Highest height the range client may import: below the lowest block
    /// the live path has staged.
    ///
    /// A lowest staged block that is the direct successor of the execution
    /// head (height `head + 1`, parent the head hash) does not count: it is
    /// not above a gap, and with it as the limit the goal would be the head
    /// itself, so every run stopped caught up at once and nothing imported
    /// it (live: a cold start from a CP1 bundle whose first block arrived on
    /// the gov5 path one millisecond after a Status-driven run started). The
    /// client imports through it under its own anchors; reaching it prunes
    /// the staged copy. Only the first entry is decoded, and only when its
    /// height is `head + 1`.
    fn range_stop_at(&self) -> Option<u64> {
        let mut staged = self.h2_v4_catchup_blocks.iter();
        let (&lowest, (_, rlp, _)) = staged.next()?;
        if lowest == self.head_block_number.saturating_add(1)
            && self
                .decode_wire_block(rlp)
                .is_ok_and(|block| block.header.parent_hash == self.head_block_hash)
        {
            return staged.next().map(|(height, _)| height.saturating_sub(1));
        }
        Some(lowest.saturating_sub(1))
    }

    fn status_quorum(&self) -> usize {
        let validators = self.engine.epoch_manager().current_validator_set().len() as usize;
        validators.saturating_sub(1) / 3 + 1
    }

    pub(super) fn note_range_peer_status(&mut self, peer: PeerId, height: u64) {
        if self.h2_v4_identity.is_some() {
            self.range_catchup.note_peer_status(peer, height);
            self.consider_status_catchup();
        }
    }

    /// A peer's Status height is above the head by a real gap: start the
    /// range client without waiting for a gossiped block (a silent source,
    /// a fleet that starts from the same CP1 bundle). The height is only a
    /// hint (see [`crate::range_catchup::RangeCatchup::activate_from_status`]);
    /// returns whether a run started here.
    pub(super) fn consider_status_catchup(&mut self) -> bool {
        if self.h2_v4_identity.is_none() || self.range_catchup.is_active() {
            return false;
        }
        // As the gossiped-block path: a follower lagging behind its own
        // background imports holds those blocks already. The reverse hash
        // walk, when it holds staged blocks, owns its gap (a staged direct
        // successor of the head is not a gap).
        if self.bg_import_in_flight
            || !self.bg_import_queue.is_empty()
            || self.h2_v4_catchup_active
            || self.range_stop_at().is_some()
        {
            return false;
        }
        let quorum = self.status_quorum();
        if !self.range_catchup.activate_from_status(
            self.head_block_number,
            quorum,
            std::time::Instant::now(),
        ) {
            return false;
        }
        self.range_decoded.retire();
        self.note_committed_strict_anchor();
        counter!("n42_range_catchup_activations_total").increment(1);
        counter!("n42_range_catchup_status_activations_total").increment(1);
        info!(
            target: "n42::interop::range",
            mode = self.range_catchup.mode().as_str(),
            head = self.head_block_number,
            target = self.range_catchup.target(),
            "range catch-up started from peer Status"
        );
        true
    }

    /// A network outcome. Blocks are decoded on the blocking pool (a reply
    /// may hold 256 MiB); the result comes back through the decode lane.
    pub(super) async fn handle_range_reply(
        &mut self,
        source: PeerId,
        start: u64,
        outcome: Gov5RangeOutcome,
    ) {
        if !self.range_catchup.is_active() {
            return;
        }
        let reply = match outcome {
            Gov5RangeOutcome::Blocks(rlps) => {
                let profile1 = self.profile1.is_some();
                self.range_decoded.decode(source, start, rlps, profile1);
                return;
            }
            Gov5RangeOutcome::Refused { code, message } => {
                debug!(target: "n42::interop::range", %source, start, code, %message, "range request refused");
                RangeReply::Refused
            }
            Gov5RangeOutcome::Failed { error, unsupported } => {
                debug!(target: "n42::interop::range", %source, start, %error, unsupported, "range request failed");
                RangeReply::Failed { unsupported }
            }
            Gov5RangeOutcome::Faulty { reason } => RangeReply::Fault(reason),
            Gov5RangeOutcome::Unavailable {
                canonical_end,
                retry_after,
            } => {
                debug!(target: "n42::interop::range", %source, start, canonical_end, ?retry_after, "range peer served nothing");
                RangeReply::Unavailable {
                    canonical_end,
                    retry_after,
                }
            }
        };
        self.on_range_reply_decoded(source, start, reply).await;
    }

    /// A `commit_qc/1` answer (sync standard 5.2): checked down to the
    /// requested height and verified strictly; a verified anchor feeds the
    /// range client while it runs.
    pub(super) fn handle_commit_qc_reply(
        &mut self,
        source: PeerId,
        request: CommitQcRequest,
        outcome: Gov5CommitQcOutcome,
    ) {
        let payload = match outcome {
            Gov5CommitQcOutcome::Found(payload) => payload,
            Gov5CommitQcOutcome::Refused { code, message } => {
                debug!(target: "n42::interop::range", %source, number = request.number, code, %message, "commit_qc refused");
                if request.is_highest() {
                    return;
                }
                self.range_catchup.note_commit_qc_failed(
                    source,
                    request.number,
                    std::time::Instant::now(),
                );
                return;
            }
            Gov5CommitQcOutcome::Failed { error, unsupported } => {
                debug!(target: "n42::interop::range", %source, number = request.number, %error, unsupported, "commit_qc failed");
                if request.is_highest() {
                    return;
                }
                if unsupported {
                    self.range_catchup.note_commit_qc_unsupported(source);
                } else {
                    self.range_catchup.note_commit_qc_failed(
                        source,
                        request.number,
                        std::time::Instant::now(),
                    );
                }
                return;
            }
        };
        let engine = &self.engine;
        let schedule = self.epoch_schedule.as_ref();
        let identity = self.h2_v4_identity;
        let fixed_set = self.profile1.as_ref().map(|gate| gate.validators());
        let mut shown = 0;
        let verified = verify_commit_qc_reply(&request, &payload, |qc| {
            let check = range_qc_check(engine, schedule, identity, fixed_set, qc);
            shown = shown.max(view_entered_on(qc, check));
            check
        });
        self.note_shown_view(shown);
        if let Err(CommitQcRejection::NotAnchor(_)) = &verified
            && let Ok(anchor) = n42_network::check_commit_qc_reply(&request, &payload)
            && n42_consensus::void_views::is_void(anchor.qc.view)
        {
            n42_consensus::void_views::note_refused(anchor.qc.view, &source);
        }
        match verified {
            Ok(anchor) => {
                counter!("n42_commit_qc_anchors_verified_total").increment(1);
                info!(
                    target: "n42::interop::range",
                    %source,
                    qc_view = anchor.qc.view,
                    qc_block = %anchor.qc.block_hash,
                    headers = anchor.chain.len(),
                    "commit_qc anchor verified"
                );
                if self.range_catchup.is_active() {
                    self.range_catchup.note_commit_qc_anchor(&anchor);
                }
                self.adopt_fetched_commit_qc(&anchor.qc);
            }
            Err(CommitQcRejection::Fault(reason)) => {
                counter!("n42_commit_qc_faults_total", "reason" => reason).increment(1);
                warn!(target: "n42::interop::range", %source, number = request.number, reason, "commit_qc reply failed verification");
                if request.is_highest() {
                    return;
                }
                self.range_catchup.note_commit_qc_failed(
                    source,
                    request.number,
                    std::time::Instant::now(),
                );
            }
            Err(CommitQcRejection::NotAnchor(check)) => {
                debug!(target: "n42::interop::range", %source, number = request.number, ?check, "commit_qc reply is not an anchor here");
                if request.is_highest() {
                    return;
                }
                // No fault, but no anchor either: a status-driven run counts
                // it like a refusal, so a peer cannot keep its hint alive
                // with prepare-domain or unknown-epoch answers.
                self.range_catchup.note_commit_qc_failed(
                    source,
                    request.number,
                    std::time::Instant::now(),
                );
            }
        }
    }

    /// Cross-client rule at start: the CP1 anchor Commit QC (a start whose
    /// restored lock is genesis, see [`Self::with_cp1_anchor_qc`]) goes
    /// through the engine's QC jump, so the node starts at `qc.view + 1`
    /// with the lock on it instead of view 1 with the genesis lock. It is
    /// verified again first, as the init did: H2-v4, Commit domain over the
    /// zero changes hash, a quorum of the genesis set. When it is not adopted
    /// a Profile-1 node stops ([`Self::start_without_cp1_anchor`]); any other
    /// logs a line and starts as before (view 1, genesis lock).
    /// The last committed QC is untouched and nothing is sent to forkchoice.
    pub(super) fn adopt_cp1_anchor_qc(&mut self) {
        let Some(qc) = self.cp1_anchor_qc.take() else {
            return;
        };
        // The genesis set: Profile 1's fixed set (AM5); the engine's set at
        // start is the same one.
        let profile = self.engine.signing_profile();
        let genesis_set = self
            .profile1
            .as_ref()
            .map(|gate| gate.validators().clone())
            .unwrap_or_else(|| self.engine.epoch_manager().current_validator_set().clone());
        let checked = match profile {
            n42_consensus::protocol::quorum::ConsensusSigningProfile::H2V4(_) => {
                n42_consensus::verify_commit_qc_with_profile(
                    &qc,
                    &genesis_set,
                    &B256::ZERO,
                    profile,
                )
                .map_err(|error| error.to_string())
            }
            _ => Err("not an H2-v4 node".to_string()),
        };
        if let Err(error) = checked {
            error!(target: "n42::cl::orchestrator", qc_view = qc.view, %error, "CP1 anchor QC is not a Commit(0) quorum of the genesis set");
            self.start_without_cp1_anchor(&error);
            return;
        }
        // Before it moves the view, which may count for what the own key signed.
        self.engine.note_own_key_in_qc(&qc);
        let view = self.engine.current_view();
        match self.engine.adopt_verified_qc(&qc) {
            Ok(outcome @ n42_consensus::QcAdoption::Unverified) => {
                error!(target: "n42::cl::orchestrator", qc_view = qc.view, ?outcome, "CP1 anchor QC does not verify against this node's validator set");
                self.start_without_cp1_anchor(
                    "it does not verify against this node's validator set",
                );
            }
            // The lock stays after a found fork: the node goes on and signs nothing.
            Ok(_) if self.engine.committed_head_diverged() => {}
            // Not above the restart view, and the engine did not take it as
            // the lock either.
            Ok(outcome) if self.engine.locked_qc().view < qc.view => {
                error!(target: "n42::cl::orchestrator", qc_view = qc.view, ?outcome, lock = self.engine.locked_qc().view, "CP1 anchor QC did not become the lock");
                self.start_without_cp1_anchor("it did not become the lock");
            }
            Ok(outcome) => {
                info!(
                    target: "n42::cl::orchestrator",
                    qc_view = qc.view,
                    ?outcome,
                    from_view = view,
                    to_view = self.engine.current_view(),
                    vote_floor = self.engine.vote_floor(),
                    "CP1 anchor Commit QC adopted"
                );
                // TC gap R3(a): the start view is set (also after a retry
                // from the loop).
                self.view_cert_on_start_view();
            }
            Err(e) => {
                // The engine refuses a jump, untouched, when its output
                // channel is full or closed or when the entry record cannot
                // be journalled (AM48 F8): keep the anchor for a bounded
                // retry from the loop; after CP1_ANCHOR_MAX_ATTEMPTS it
                // counts as not adopted.
                self.cp1_anchor_attempts = self.cp1_anchor_attempts.saturating_add(1);
                if self.cp1_anchor_attempts < CP1_ANCHOR_MAX_ATTEMPTS {
                    warn!(target: "n42::cl::orchestrator", qc_view = qc.view, error = %e,
                        attempt = self.cp1_anchor_attempts, "adopting the CP1 anchor QC failed; retrying");
                    self.cp1_anchor_qc = Some(qc);
                } else {
                    error!(target: "n42::cl::orchestrator", qc_view = qc.view, error = %e,
                        attempts = self.cp1_anchor_attempts, "adopting the CP1 anchor QC failed");
                    self.start_without_cp1_anchor(&e.to_string());
                }
            }
        }
    }

    /// The CP1 anchor QC was not adopted. On Profile 1 the node stops: its
    /// chain is far past genesis, and it would otherwise run with the genesis
    /// lock (ruling, 2026-12-22). The orchestrator is a critical task, so the
    /// panic shuts the node down; at the first attempt nothing has run yet.
    fn start_without_cp1_anchor(&self, reason: &str) {
        assert!(
            self.profile1.is_none(),
            "CP1 anchor QC not adopted: {reason}; refusing to run with the genesis lock"
        );
        warn!(target: "n42::cl::orchestrator", reason, "starting without the CP1 anchor QC");
    }

    /// Cross-client rule: a verified QC this node adopts moves the view. A
    /// `commit_qc/1` anchor that verified strictly above is handed to the
    /// engine, which verifies it again like a message-carried QC and, above
    /// the current view, takes the QC jump (lock, `qc.view + 1`, journalled
    /// as every jump). Range imports alone move neither the view nor the
    /// lock, so without this a node that catches up by range waited for a
    /// peer above it to send a consensus message.
    pub(super) fn adopt_fetched_commit_qc(&mut self, qc: &H2QuorumCertificate) {
        let native = match n42_network::quorum_certificate_from_h2(qc.clone()) {
            Ok(native) => native,
            Err(error) => {
                debug!(target: "n42::interop::range", qc_view = qc.view, %error, "commit_qc anchor has no native form");
                return;
            }
        };
        // Before it moves the view, which may count for what the own key signed.
        self.engine.note_own_key_in_qc(&native);
        let view = self.engine.current_view();
        match self.engine.adopt_verified_qc(&native) {
            Ok(n42_consensus::QcAdoption::Jumped) => {
                counter!("n42_commit_qc_view_jumps_total").increment(1);
                info!(
                    target: "n42::interop::range",
                    qc_view = native.view,
                    from_view = view,
                    to_view = self.engine.current_view(),
                    "fetched commit QC advanced the view"
                );
            }
            Ok(_) => {}
            Err(error) => {
                warn!(target: "n42::interop::range", qc_view = native.view, %error, "adopting the fetched commit QC failed");
            }
        }
        // Ruling 60: it is a source of the committed head too, also below the
        // lock.
        self.engine.offer_commit(&native);
    }

    pub(super) async fn on_range_reply_decoded(
        &mut self,
        source: PeerId,
        start: u64,
        reply: RangeReply,
    ) {
        if !self.range_catchup.is_active() {
            return;
        }
        if let RangeReply::Void(view) = &reply {
            n42_consensus::void_views::note_refused(*view, &source);
        }
        let engine = &self.engine;
        let schedule = self.epoch_schedule.as_ref();
        let identity = self.h2_v4_identity;
        let fixed_set = self.profile1.as_ref().map(|gate| gate.validators());
        let mut shown = 0;
        let mut commits = Vec::new();
        let beside = certified_beside(&reply);
        let mut verify = |qc: &H2QuorumCertificate| {
            let check = range_qc_check(engine, schedule, identity, fixed_set, qc);
            shown = shown.max(view_entered_on(qc, check));
            if check == QcCheck::Verified {
                commits.push(qc.clone());
            }
            check
        };
        let report = self.range_catchup.on_reply(
            source,
            start,
            reply,
            std::time::Instant::now(),
            &mut verify,
        );
        // The reply itself has only its highest certificate checked. The first false
        // one ends the look: its sender made it.
        for qc in &beside {
            if verify(qc) == QcCheck::Invalid {
                break;
            }
        }
        self.note_shown_view(shown);
        // A verified commit counts at once, whatever becomes of the reply.
        for qc in commits {
            if let Ok(qc) = n42_network::quorum_certificate_from_h2(qc) {
                self.engine.offer_commit(&qc);
            }
        }
        if let Some(fault) = report.fault {
            counter!("n42_range_catchup_faults_total", "reason" => fault).increment(1);
            warn!(
                target: "n42::interop::range",
                %source,
                start,
                fault,
                excluded = report.peer_excluded,
                mode = self.range_catchup.mode().as_str(),
                "range reply failed screening"
            );
        }
        counter!("n42_range_catchup_blocks_accepted_total").increment(report.accepted as u64);
        self.drive_range_catchup().await;
    }

    /// One step of the client: anchors, requests, then a bounded import batch.
    pub(super) async fn drive_range_catchup(&mut self) {
        if !self.range_catchup.is_active() {
            return;
        }
        let now = std::time::Instant::now();
        self.note_committed_strict_anchor();
        let stop_at = self.range_stop_at();
        let quorum = self.status_quorum();
        let (requests, stopped) =
            self.range_catchup
                .poll(now, self.head_block_number, quorum, stop_at);
        for request in requests {
            if let Err(error) =
                self.network
                    .request_gov5_range(request.peer, request.start, request.count)
            {
                debug!(target: "n42::interop::range", peer = %request.peer, %error, "could not queue range request");
                self.range_catchup.on_reply(
                    request.peer,
                    request.start,
                    RangeReply::Failed { unsupported: false },
                    now,
                    &mut |_| QcCheck::UnknownEpoch,
                );
            }
        }
        if let Some(reason) = stopped {
            self.on_range_catchup_stopped(reason).await;
            return;
        }
        // Sync standard 3.4 step 6: the next block is buffered but nothing
        // anchors it yet; ask a peer for a CommitQC reaching it.
        if let Some((peer, number, hash)) = self.range_catchup.tail_anchor_request(now)
            && let Err(error) = self.network.request_gov5_commit_qc(peer, number, hash)
        {
            debug!(target: "n42::interop::range", %peer, number, %error, "could not queue commit_qc request");
        }

        // The batch ends at a committed block, and the marker is there before the
        // batch is released.
        let mut most = RANGE_IMPORT_BATCH;
        if self.engine.committed_head_resolver().enforced()
            && let Some((number, qc)) = self.range_catchup.commit_ahead(
                self.head_block_number,
                self.head_block_hash,
                RANGE_IMPORT_BATCH,
            )
        {
            if !self.engine.block_under_committed_head(qc.block_hash)
                && let Ok(qc) = n42_network::quorum_certificate_from_h2(qc)
            {
                self.engine.offer_commit(&qc);
            }
            let below = number.saturating_sub(self.range_catchup.position().0);
            most = most.min(below as usize);
        }
        if self.engine.committed_head_diverged() {
            return;
        }
        let ready = self.range_catchup.take_ready(
            self.head_block_number,
            self.head_block_hash,
            stop_at,
            most,
        );
        if !ready.is_empty() {
            self.catchup_timings.begin_batch();
            let senders = n42_execution::PayloadSenderCounts::now();
            let (end, imported) = if self.range_pipeline_depth == 0 {
                self.import_range_batch_serial(ready, now).await
            } else {
                self.import_range_batch_pipelined(ready, now).await
            };
            self.catchup_timings
                .note_engine_senders(n42_execution::PayloadSenderCounts::now().since(senders));
            self.catchup_timings.end_batch(imported);
            match end {
                BatchEnd::Done => {}
                BatchEnd::Return => return,
                BatchEnd::Stop(reason) => {
                    self.on_range_catchup_stopped(reason).await;
                    return;
                }
            }
        }
        if let Some(reason) = self.range_catchup.take_stop() {
            self.on_range_catchup_stopped(reason).await;
            return;
        }
        gauge!("n42_range_catchup_buffered_blocks")
            .set(self.range_catchup.buffered_blocks() as f64);
        if self.h2_v4_catchup_active {
            match self.range_catchup.position() {
                (number, Some(hash)) if number > self.head_block_number => {
                    self.release_ready_h2_v4_catchup_blocks_from(number, hash)
                        .await;
                }
                _ => {
                    self.release_ready_h2_v4_catchup_blocks().await;
                }
            }
        }
    }

    pub(super) async fn on_range_catchup_stopped(&mut self, reason: Deactivation) {
        // Nothing of the stopped round may stay queued while caught up.
        self.range_decoded.retire();
        let stats = self.range_catchup.stats().clone();
        if reason == Deactivation::Diverged {
            error!(
                target: "n42::interop::range",
                head = self.head_block_number,
                head_hash = %self.head_block_hash,
                "range catch-up: the authenticated chain does not extend the execution head; \
                 the head is on another branch (operator attention needed)"
            );
        }
        // TB15 (12-16): a run stopped CaughtUp far below its target and the
        // log could not say why; record the inputs of the stop decision.
        let staged_lowest = self.h2_v4_catchup_blocks.first_key_value().map(|(h, _)| *h);
        let staged_highest = self.h2_v4_catchup_blocks.last_key_value().map(|(h, _)| *h);
        info!(
            target: "n42::interop::range",
            ?reason,
            head = self.head_block_number,
            target = self.range_catchup.target(),
            stop_at = ?self.range_stop_at(),
            staged = self.h2_v4_catchup_blocks.len(),
            ?staged_lowest,
            ?staged_highest,
            reverse_walk_active = self.h2_v4_catchup_active,
            bg_import_queue = self.bg_import_queue.len(),
            released = stats.released,
            released_loose_only = stats.released_loose_only,
            faults = stats.faults,
            tail_evicted = stats.tail_evicted,
            budget_evicted = stats.budget_evicted,
            conflicts = stats.conflicts,
            received = stats.blocks_received,
            qc_verifications = stats.qc_verifications,
            "range catch-up stopped"
        );
        self.catchup_timings.log_and_reset(self.head_block_number);
        counter!("n42_range_catchup_stops_total", "reason" => match reason {
            Deactivation::CaughtUp => "caught_up",
            Deactivation::Stalled => "stalled",
            Deactivation::Diverged => "diverged",
        })
        .increment(1);
        if self.h2_v4_catchup_active && self.release_ready_h2_v4_catchup_blocks().await {
            return;
        }
        self.resume_reverse_walk();
    }

    /// Hands the remaining gap back to the reverse hash walk: request the
    /// parent of every staged block whose parent is neither staged nor the
    /// execution head.
    fn resume_reverse_walk(&mut self) {
        for (source, parent) in self.unlinked_h2_v4_catchup_parents() {
            self.request_h2_v4_gov5_block(source, parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn few_certificates_beside_a_range_reply_are_checked() {
        let hash =
            |salt: u8, number: u8| B256::with_last_byte(number) | B256::repeat_byte(salt << 5);
        let block = |number: u8, names: B256| {
            Ok(RangeBlock {
                number: number.into(),
                hash: hash(1, number),
                parent: hash(1, number - 1),
                view: number.into(),
                qc: ExtraQc::Present(H2QuorumCertificate {
                    view: u64::from(number) - 1,
                    block_hash: names,
                    aggregate_signature: Vec::new(),
                    signers_bitmap: Vec::new(),
                }),
                rlp: Vec::new(),
            })
        };
        let own: Vec<_> = (1..=20).map(|n| block(n, hash(1, n - 1))).collect();
        assert!(certified_beside(&RangeReply::Blocks(own)).is_empty());
        let other = (1..=20).map(|n| block(n, hash(2, n - 1))).collect();
        assert_eq!(
            certified_beside(&RangeReply::Blocks(other)).len(),
            BESIDE_CHECKS
        );
    }
}
