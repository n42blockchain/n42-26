//! Blocks refused because their time is ahead of this node's clock (Profile
//! 1, B4), as far as the verified proposal of the current view names them.

use super::ConsensusService;
use crate::profile1_header::{Profile1HeaderInvalid, Profile1Refusal, log_profile1_refusal};
use alloy_primitives::B256;
use n42_network::gossipsub::profile1::LIVE_TIME_SLACK_SECS;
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

#[derive(Clone, Copy)]
struct Waiting {
    view: u64,
    hash: B256,
    time: u64,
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
        self.early.waiting = Some(Waiting { view, hash, time });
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

    /// When the waiting block is looked at. At most a second ahead: the clock
    /// may be set meanwhile.
    pub(super) fn early_block_deadline(&self) -> Option<Instant> {
        let (waiting, gate) = (self.early.waiting?, self.profile1.as_ref()?);
        let opens_ms = waiting
            .time
            .saturating_sub(LIVE_TIME_SLACK_SECS)
            .saturating_mul(1000);
        let wait = opens_ms.saturating_sub(gate.now_ms()).min(1000);
        let now = Instant::now();
        if wait == 0 {
            // In the past, so the timer is ready at its first poll: one that ends
            // "now" is rounded up to the next millisecond, and it is made anew at
            // every turn of the loop.
            return Some(now.checked_sub(Duration::from_millis(2)).unwrap_or(now));
        }
        Some(now + Duration::from_millis(wait))
    }

    /// Takes up the waiting block once its time has come, if it is still the
    /// one proposed: the body that is here, else a new fetch.
    pub(super) fn look_at_early_block(&mut self) {
        let Some(Waiting { view, hash, .. }) = self.early.waiting else {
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
        self.early.waiting = None;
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
