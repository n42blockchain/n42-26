//! Detects a gossipsub link whose send queue stays full and has it reset.
//!
//! libp2p-gossipsub keeps one bounded send queue per peer, shared by all of
//! that peer's connections. When the remote fails to decode a frame on its
//! inbound stream it half-closes that stream and stops reading it without
//! resetting it, so this side's outbound stream never sees an error: its
//! writes fill the yamux window and then wait forever, nothing drains the
//! queue, and every later RPC to that peer is dropped ("Send Queue full")
//! until the connection is replaced (14c, mixed rounds mxa1/mxa2 and the
//! local reproduction). A transient burst also fills the queue, but drains
//! within a few heartbeats.
//!
//! The behaviour reports a peer once per heartbeat while sends to it fail
//! (`gossipsub::Event::SlowPeer`). A peer reported without a gap for
//! [`STALL_RESET_AFTER`] is treated as stalled: the service closes its
//! connections and the trusted-peer reconnection loop dials it again, which
//! gives gossipsub a fresh queue and fresh streams.

use libp2p::PeerId;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a peer must be reported slow without a gap before its
/// connections are closed. About 14 heartbeats at profile 1's 700 ms; a
/// burst that fills the queue drains well within this.
pub const STALL_RESET_AFTER: Duration = Duration::from_secs(10);

/// A report later than this after the previous one starts a new episode.
/// Reports come once per heartbeat (700 ms on profile 1), so two missed
/// heartbeats mean the queue drained in between.
pub const STALL_REPORT_GAP: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
struct Episode {
    since: Instant,
    last: Instant,
    dropped: usize,
}

/// Per-peer run of consecutive `SlowPeer` reports.
#[derive(Debug, Default)]
pub struct StallTracker {
    episodes: HashMap<PeerId, Episode>,
}

/// What to do after a `SlowPeer` report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallVerdict {
    /// Still within the grace period.
    Wait,
    /// Stalled for [`STALL_RESET_AFTER`]: close the peer's connections.
    /// `dropped` counts the RPCs dropped during the episode.
    Reset { stalled_for: Duration, dropped: usize },
}

impl StallTracker {
    /// Records a `SlowPeer` report of `dropped` failed RPCs at `now`.
    pub fn on_slow_peer(&mut self, peer: PeerId, dropped: usize, now: Instant) -> StallVerdict {
        let episode = self
            .episodes
            .entry(peer)
            .and_modify(|episode| {
                if now.saturating_duration_since(episode.last) > STALL_REPORT_GAP {
                    *episode = Episode { since: now, last: now, dropped: 0 };
                }
            })
            .or_insert(Episode { since: now, last: now, dropped: 0 });
        episode.last = now;
        episode.dropped = episode.dropped.saturating_add(dropped);
        let stalled_for = now.saturating_duration_since(episode.since);
        if stalled_for >= STALL_RESET_AFTER {
            let dropped = episode.dropped;
            self.episodes.remove(&peer);
            StallVerdict::Reset { stalled_for, dropped }
        } else {
            StallVerdict::Wait
        }
    }

    /// Forgets a peer whose last connection closed.
    pub fn on_disconnected(&mut self, peer: &PeerId) {
        self.episodes.remove(peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEARTBEAT: Duration = Duration::from_millis(700);

    #[test]
    fn continuous_reports_reset_after_the_grace_period() {
        let mut tracker = StallTracker::default();
        let peer = PeerId::random();
        let start = Instant::now();
        let mut now = start;
        let mut verdict = StallVerdict::Wait;
        while verdict == StallVerdict::Wait {
            verdict = tracker.on_slow_peer(peer, 40, now);
            now += HEARTBEAT;
        }
        let StallVerdict::Reset { stalled_for, dropped } = verdict else {
            unreachable!()
        };
        assert!(stalled_for >= STALL_RESET_AFTER);
        assert!(stalled_for < STALL_RESET_AFTER + HEARTBEAT);
        assert_eq!(dropped, 40 * (stalled_for.as_millis() / HEARTBEAT.as_millis() + 1) as usize);
        // The episode is cleared: the next report starts over.
        assert_eq!(tracker.on_slow_peer(peer, 1, now), StallVerdict::Wait);
    }

    #[test]
    fn a_burst_that_drains_never_resets() {
        let mut tracker = StallTracker::default();
        let peer = PeerId::random();
        let mut now = Instant::now();
        // Bursts of 8 s separated by 3 s of drained queue, for a minute.
        for _ in 0..6 {
            let burst_end = now + Duration::from_secs(8);
            while now < burst_end {
                assert_eq!(tracker.on_slow_peer(peer, 5, now), StallVerdict::Wait);
                now += HEARTBEAT;
            }
            now += Duration::from_secs(3);
        }
    }

    #[test]
    fn peers_are_tracked_separately_and_forgotten_on_disconnect() {
        let mut tracker = StallTracker::default();
        let (a, b) = (PeerId::random(), PeerId::random());
        let start = Instant::now();
        tracker.on_slow_peer(a, 1, start);
        tracker.on_slow_peer(b, 1, start + Duration::from_secs(9));
        tracker.on_disconnected(&a);
        // `a` starts over; `b` resets once its own 10 s have passed.
        assert_eq!(tracker.on_slow_peer(a, 1, start + Duration::from_secs(10)), StallVerdict::Wait);
        let mut now = start + Duration::from_secs(9);
        while now < start + Duration::from_secs(19) {
            now += HEARTBEAT;
            if let StallVerdict::Reset { .. } = tracker.on_slow_peer(b, 1, now) {
                assert!(now >= start + Duration::from_secs(19));
                return;
            }
        }
        panic!("peer b never reset");
    }
}
