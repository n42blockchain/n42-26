//! Rate-limited logging of refused inbound messages (issue 15 item 6).
//!
//! A peer that sends refused or invalid messages must not be able to write one
//! log line per message: one flooder at a few thousand messages per second
//! fills a disk. Each refusal is counted in the metric
//! `n42_inbound_refused_total{kind}`; the log gets the first refusal of a
//! (peer, kind) pair in each window and, when the window closes, one summary
//! line with the count. Memory is bounded: past [`MAX_TRACKED`] pairs in one
//! window, further pairs are only counted.

use libp2p::PeerId;
use std::{
    collections::HashMap,
    fmt::Display,
    time::{Duration, Instant},
};

/// Window of one summary line per (peer, kind).
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(10);

/// Pairs tracked per window; the rest are counted in `untracked`.
pub const MAX_TRACKED: usize = 1024;

/// Longest detail text kept per pair.
const MAX_DETAIL: usize = 200;

#[derive(Debug)]
struct Entry {
    count: u64,
    first: String,
}

/// See the [module documentation](self).
#[derive(Debug)]
pub struct RefusalLog {
    target: &'static str,
    window: Duration,
    window_start: Instant,
    entries: HashMap<(PeerId, &'static str), Entry>,
    untracked: u64,
}

impl RefusalLog {
    /// A log whose lines carry `target` (e.g. "n42::net::refused").
    pub fn new(target: &'static str, window: Duration) -> Self {
        Self {
            target,
            window,
            window_start: Instant::now(),
            entries: HashMap::new(),
            untracked: 0,
        }
    }

    /// Counts one refused message. Returns true when this call wrote a log
    /// line (the pair's first refusal in the window).
    pub fn record(&mut self, peer: PeerId, kind: &'static str, detail: impl Display) -> bool {
        self.record_at(Instant::now(), peer, kind, detail)
    }

    fn record_at(
        &mut self,
        now: Instant,
        peer: PeerId,
        kind: &'static str,
        detail: impl Display,
    ) -> bool {
        metrics::counter!("n42_inbound_refused_total", "kind" => kind).increment(1);
        self.flush_at(now);
        if let Some(entry) = self.entries.get_mut(&(peer, kind)) {
            entry.count += 1;
            return false;
        }
        if self.entries.len() >= MAX_TRACKED {
            self.untracked += 1;
            return false;
        }
        let mut first = detail.to_string();
        if first.len() > MAX_DETAIL {
            let mut cut = MAX_DETAIL;
            while !first.is_char_boundary(cut) {
                cut -= 1;
            }
            first.truncate(cut);
        }
        tracing::warn!(
            target: "n42::net::refused",
            log = self.target,
            %peer,
            kind,
            detail = %first,
            window_s = self.window.as_secs(),
            "refused inbound message (further refusals of this kind from this peer are counted, summary at the end of the window)"
        );
        self.entries.insert((peer, kind), Entry { count: 1, first });
        true
    }

    /// Writes the summaries of a window that has ended. Cheap when it has not.
    pub fn flush(&mut self) {
        self.flush_at(Instant::now());
    }

    fn flush_at(&mut self, now: Instant) {
        if now.saturating_duration_since(self.window_start) < self.window {
            return;
        }
        for ((peer, kind), entry) in self.entries.drain() {
            if entry.count > 1 {
                tracing::warn!(
                    target: "n42::net::refused",
                    log = self.target,
                    %peer,
                    kind,
                    count = entry.count,
                    first = %entry.first,
                    window_s = self.window.as_secs(),
                    "refused inbound messages from one peer in the last window"
                );
            }
        }
        if self.untracked > 0 {
            tracing::warn!(
                target: "n42::net::refused",
                log = self.target,
                count = self.untracked,
                window_s = self.window.as_secs(),
                "refused inbound messages from peers past the tracking bound in the last window"
            );
            self.untracked = 0;
        }
        self.window_start = now;
    }

    #[cfg(test)]
    fn count(&self, peer: PeerId, kind: &'static str) -> Option<u64> {
        self.entries.get(&(peer, kind)).map(|entry| entry.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_per_peer_and_kind_per_window() {
        let start = Instant::now();
        let mut log = RefusalLog::new("test", Duration::from_secs(10));
        log.window_start = start;
        let (a, b) = (PeerId::random(), PeerId::random());
        assert!(log.record_at(start, a, "decode", "bad"));
        for _ in 0..9_999 {
            assert!(!log.record_at(start, a, "decode", "bad"));
        }
        assert!(log.record_at(start, a, "member", "not a member"));
        assert!(log.record_at(start, b, "decode", "bad"));
        assert_eq!(log.count(a, "decode"), Some(10_000));
        // The window ends: counts reset, the next refusal is logged again.
        let later = start + Duration::from_secs(10);
        assert!(log.record_at(later, a, "decode", "bad"));
        assert_eq!(log.count(a, "decode"), Some(1));
        assert_eq!(log.count(b, "decode"), None);
    }

    #[test]
    fn tracking_is_bounded() {
        let start = Instant::now();
        let mut log = RefusalLog::new("test", Duration::from_secs(10));
        log.window_start = start;
        for _ in 0..MAX_TRACKED + 10 {
            log.record_at(start, PeerId::random(), "decode", "x".repeat(1_000));
        }
        assert_eq!(log.entries.len(), MAX_TRACKED);
        assert_eq!(log.untracked, 10);
        assert!(
            log.entries
                .values()
                .all(|entry| entry.first.len() <= MAX_DETAIL)
        );
    }
}
