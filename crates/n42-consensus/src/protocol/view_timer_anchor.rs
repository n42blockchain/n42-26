//! AM46 / AM46a: the slot-anchored view timer (Profile 1).
//!
//! A view entered by a QC or TC (one this member has not timed out in) arms
//! `max(entry + timeout(c), anchor + m(c))`, and a restart arms the same at
//! `c = 0` (`max(now + base_eff, anchor + m(0))`). `anchor` is AM46's: the
//! first slot start after the highQC block's slot that is not before
//! `entry + δ`, capped at `entry + I`
//! ([`n42_chainspec::profile1::profile1_view_timer_anchor_ms`]). AM46a: the
//! anchor only guarantees the margin `m(c) = min(timeout(c),
//! ceil(timeout(c)·I / (2·base_eff)))` after the slot start
//! ([`n42_chainspec::profile1::profile1_view_timer_margin_ms`]); AM46 added
//! the whole timeout there. With `base >= ceil(3I / 2)` (chain 94) the
//! deadline is `entry + timeout(c)` exactly, the AM45 timer. Every
//! re-broadcast arm and the return from catch-up stay `now + base_eff`.
//! Liveness only: no safety rule reads the clock or the deadline.

use alloy_primitives::B256;
use std::sync::Arc;
use std::time::Duration;

/// Looks up the header time (unix seconds) of a block by hash.
pub type HeaderTimeFn = Arc<dyn Fn(&B256) -> Option<u64> + Send + Sync>;
/// The local wall clock, unix milliseconds.
pub type UnixClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The slot grid and the lookups an anchored arm needs. Installed on a
/// Profile-1 engine ([`crate::ConsensusEngine::set_view_timer_anchor`]);
/// without it every arm is unanchored (`anchor = entry`).
#[derive(Clone)]
pub struct ViewTimerAnchor {
    genesis_time: u64,
    block_interval_ms: u64,
    header_time: HeaderTimeFn,
    clock: UnixClockFn,
}

impl std::fmt::Debug for ViewTimerAnchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewTimerAnchor")
            .field("genesis_time", &self.genesis_time)
            .field("block_interval_ms", &self.block_interval_ms)
            .finish_non_exhaustive()
    }
}

/// One anchored arm's inputs and result, for logs and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnchorPoint {
    /// `entry`, unix ms.
    pub entry_ms: u64,
    /// P, the highQC block's header time; `None` when not held (P = 0).
    pub parent_time: Option<u64>,
    /// The anchor, unix ms; `entry <= anchor <= entry + I`.
    pub anchor_ms: u64,
}

impl AnchorPoint {
    /// `anchor − entry`: how long after the arming instant the anchor lies.
    pub fn delay(&self) -> Duration {
        Duration::from_millis(self.anchor_ms.saturating_sub(self.entry_ms))
    }
}

impl ViewTimerAnchor {
    /// A grid of genesis time `genesis_time` (G, unix seconds) and slot
    /// length `block_interval_ms` (I), with explicit lookups (tests).
    pub fn new(
        genesis_time: u64,
        block_interval_ms: u64,
        header_time: HeaderTimeFn,
        clock: UnixClockFn,
    ) -> Self {
        Self {
            genesis_time,
            block_interval_ms,
            header_time,
            clock,
        }
    }

    /// The node's anchor: header times from the remembered Profile-1 (or
    /// gov5 native) header encodings, which the import gate and the network
    /// layer fill and the durable header store backs; the system clock.
    pub fn system(genesis_time: u64, block_interval_ms: u64) -> Self {
        Self::new(
            genesis_time,
            block_interval_ms,
            Arc::new(|hash: &B256| {
                crate::remembered_profile1_header(hash)
                    .map(|header| header.header.timestamp)
                    .or_else(|| {
                        crate::remembered_gov5_native_header(hash)
                            .map(|native| native.header.timestamp)
                    })
            }),
            Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| {
                        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                    })
            }),
        )
    }

    /// The slot length `I` (ms) of the grid.
    pub fn block_interval_ms(&self) -> u64 {
        self.block_interval_ms
    }

    /// The anchor for a view entered now, whose highQC certifies `parent`.
    pub fn anchor_now(&self, parent: &B256) -> AnchorPoint {
        let entry_ms = (self.clock)();
        let parent_time = if *parent == B256::ZERO {
            None
        } else {
            (self.header_time)(parent)
        };
        let anchor_ms = n42_chainspec::profile1::profile1_view_timer_anchor_ms(
            self.genesis_time,
            self.block_interval_ms,
            parent_time,
            entry_ms,
        );
        AnchorPoint {
            entry_ms,
            parent_time,
            anchor_ms,
        }
    }
}
