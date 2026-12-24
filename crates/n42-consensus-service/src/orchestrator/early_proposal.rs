//! Blocks refused because their time is ahead of this node's clock (Profile
//! 1, B4), as far as the verified proposal of the current view names them.

use super::ConsensusService;
use crate::profile1_header::{Profile1HeaderInvalid, Profile1Refusal, log_profile1_refusal};
use alloy_primitives::B256;
use n42_network::gossipsub::profile1::LIVE_TIME_SLACK_SECS;
use std::collections::VecDeque;

const MAX_EARLY_BLOCKS: usize = 64;

/// Only blocks whose header passed every other check are kept, the seal of
/// their view's leader included.
#[derive(Default)]
pub(super) struct EarlyBlocks {
    refused: VecDeque<EarlyBlock>,
    warned_view: Option<u64>,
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

    /// Warns, once in a view, when the block of the current view's verified
    /// proposal was refused for its time.
    pub(super) fn note_early_proposal(&mut self) {
        let Some((view, hash)) = self.engine.pending_round1_proposal() else {
            return;
        };
        if self.early.warned_view == Some(view) {
            return;
        }
        let refused = &mut self.early.refused;
        let Some(at) = refused.iter().position(|early| early.hash == hash) else {
            return;
        };
        let Some(EarlyBlock { time, ahead_ms, .. }) = refused.remove(at) else {
            return;
        };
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
}
