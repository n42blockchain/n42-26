//! Blocks refused because their time is ahead of this node's clock (Profile
//! 1, B4), as far as the verified proposal of the current view names them.

use super::ConsensusService;
use crate::profile1_header::{Profile1HeaderInvalid, Profile1Refusal, log_profile1_refusal};
use alloy_primitives::B256;
use n42_consensus::{EngineOutput, committed_head::Verdict};
use n42_network::gossipsub::profile1::LIVE_TIME_SLACK_SECS;
use n42_primitives::ConsensusMessage;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

const MAX_EARLY_BLOCKS: usize = 64;

/// Only blocks whose header passed every other check are kept, the seal of
/// their view's leader included.
#[derive(Default)]
pub(super) struct EarlyBlocks {
    refused: VecDeque<EarlyBlock>,
    warned_view: Option<u64>,
    /// The proposed block that is looked at again once its time has come.
    waiting: Option<Waiting>,
}

struct Waiting {
    view: u64,
    hash: B256,
    time: u64,
    /// The Round-1 vote for the block, when an import without a clock ran it
    /// before its time. The engine has recorded it and casts no other in the view.
    /// Its target and message.
    vote: Option<(u32, ConsensusMessage)>,
    /// Not looked at before: the committed-head rule had no answer yet.
    not_before: Option<Instant>,
}

struct EarlyBlock {
    hash: B256,
    time: u64,
    ahead_ms: u64,
}

#[cfg(test)]
impl EarlyBlocks {
    pub(super) fn kept(&self) -> impl Iterator<Item = B256> + '_ {
        self.refused.iter().map(|early| early.hash)
    }
}

impl ConsensusService {
    /// Logs the refusal of a live block. One for its time is kept until a
    /// proposal names the block.
    pub(super) fn note_live_refusal(
        &mut self,
        hash: B256,
        path: &'static str,
        refusal: &Profile1Refusal,
    ) {
        log_profile1_refusal(hash, path, refusal);
        let (Some(gate), Profile1Refusal::Invalid(Profile1HeaderInvalid::TimeFuture { time, .. })) =
            (self.profile1.as_ref(), refusal)
        else {
            return;
        };
        let ahead_ms = time.saturating_mul(1000).saturating_sub(gate.now_ms());
        let refused = &mut self.early.refused;
        if !refused.iter().any(|early| early.hash == hash) {
            if refused.len() >= MAX_EARLY_BLOCKS {
                refused.pop_front();
            }
            refused.push_back(EarlyBlock {
                hash,
                time: *time,
                ahead_ms,
            });
        }
        self.note_early_proposal();
    }

    /// The current view's verified proposal: when its block was refused for its
    /// time, warns, once in a view, and has it looked at again.
    pub(super) fn note_early_proposal(&mut self) {
        let Some((view, hash)) = self.engine.pending_round1_proposal() else {
            return;
        };
        let refused = &mut self.early.refused;
        let Some(at) = refused.iter().position(|early| early.hash == hash) else {
            return;
        };
        let Some(EarlyBlock { time, ahead_ms, .. }) = refused.remove(at) else {
            return;
        };
        let same = |waiting: &Waiting| (waiting.view, waiting.hash) == (view, hash);
        let vote = (self.early.waiting.take().filter(same)).and_then(|waiting| waiting.vote);
        self.early.waiting = Some(Waiting {
            view,
            hash,
            time,
            vote,
            not_before: None,
        });
        if self.early.warned_view == Some(view) {
            return;
        }
        self.early.warned_view = Some(view);
        metrics::counter!("n42_profile1_early_proposals_total").increment(1);
        tracing::warn!(
            target: "n42::profile1",
            view,
            %hash,
            header_time = time,
            ahead_ms,
            bound_ms = LIVE_TIME_SLACK_SECS * 1000,
            "the proposed block is ahead of this host's clock; check this host's clock"
        );
    }

    /// Keeps a vote that was refused, when that was for the time of its block.
    pub(super) fn keep_early_vote(&mut self, output: EngineOutput) {
        if let EngineOutput::SendToValidator(target, message) = output
            && let ConsensusMessage::Vote(vote) = &message
            && let Some(waiting) = &mut self.early.waiting
            && (waiting.view, waiting.hash) == (vote.view, vote.block_hash)
        {
            waiting.vote = Some((target, message));
        }
    }

    /// When the waiting block is looked at. At most a second ahead: the clock
    /// may be set meanwhile.
    pub(super) fn early_block_deadline(&self) -> Option<Instant> {
        let (waiting, gate) = (self.early.waiting.as_ref()?, self.profile1.as_ref()?);
        let opens_ms = waiting
            .time
            .saturating_sub(LIVE_TIME_SLACK_SECS)
            .saturating_mul(1000);
        let wait = opens_ms.saturating_sub(gate.now_ms()).min(1000);
        let now = Instant::now();
        if let Some(at) = waiting.not_before.filter(|at| *at > now) {
            return Some(at);
        }
        if wait == 0 {
            // In the past, so the timer is ready at its first poll: one that ends
            // "now" is rounded up to the next millisecond, and it is made anew at
            // every turn of the loop.
            return Some(now.checked_sub(Duration::from_millis(2)).unwrap_or(now));
        }
        Some(now + Duration::from_millis(wait))
    }

    /// Takes up the waiting block once its time has come, if it is still the
    /// one proposed: its vote if it ran already, the body that is here, or a new
    /// fetch.
    pub(super) async fn look_at_early_block(&mut self) {
        let Some(&Waiting { view, hash, .. }) = self.early.waiting.as_ref() else {
            return;
        };
        let proposed = self.engine.pending_round1_proposal() == Some((view, hash));
        if proposed
            && let Some(gate) = self.profile1.as_mut()
            && matches!(
                gate.check_live_time(&hash),
                Err(Profile1Refusal::Invalid(
                    Profile1HeaderInvalid::TimeFuture { .. }
                ))
            )
        {
            return;
        }
        let Some(mut waiting) = self.early.waiting.take() else {
            return;
        };
        if waiting.vote.is_some() {
            // A view that was left has no proposal; one timed out here may get its
            // proposal again.
            if !proposed || self.engine.last_timeout_view() >= view {
                return;
            }
            match self.engine.committed_head_verdict(hash) {
                Verdict::Allow => {
                    if let Some((target, vote)) = waiting.vote {
                        let vote = EngineOutput::SendToValidator(target, vote);
                        self.handle_engine_output(vote).await;
                    }
                }
                // As for a vote that is sent again: it is asked once more later.
                Verdict::Wait(_) => {
                    waiting.not_before = Some(Instant::now() + Self::vote_resend_delay());
                    self.early.waiting = Some(waiting);
                }
                Verdict::Refuse(_) => {}
            }
            return;
        }
        if !proposed
            || self.pending_block_data.contains_key(&hash)
            || self.eager_execution_validated.contains(&hash)
        {
            return;
        }
        let staged = self
            .h2_v4_block_numbers
            .get(&hash)
            .filter(|height| self.h2_v4_catchup_holds(**height, hash))
            .and_then(|height| self.h2_v4_catchup_blocks.get(height));
        if let Some((source, rlp, _)) = staged {
            let (source, rlp) = (*source, rlp.clone());
            self.hold_unbound_body(hash, source, rlp);
            self.unnamed.note_released();
        } else if let Some(peer) = self.any_connected_peer() {
            self.forget_fulfilled_fetch(hash);
            self.request_h2_v4_gov5_block(peer, hash);
        }
    }
}
