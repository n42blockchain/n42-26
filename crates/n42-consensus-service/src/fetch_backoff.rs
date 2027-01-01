//! Per-key exponential backoff for fetches that peers refuse.
//!
//! A block-by-hash fetch that every peer refuses (for example because they
//! cannot serve the block) used to be re-sent the moment its failure event
//! arrived, about a thousand times per second, flooding both sides' logs.
//! [`FetchBackoff`] records failures per key and holds the next attempt until
//! `base * 2^(failures - 1)` (capped at `max`) has passed; a request made
//! while a key is held is parked and released by [`FetchBackoff::take_due`].
//! Progress (the fetch being fulfilled) clears the key.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::Duration;
use tokio::time::Instant;

/// Default first retry delay after a refusal.
pub const DEFAULT_BASE: Duration = Duration::from_millis(250);
/// Default longest retry delay.
pub const DEFAULT_MAX: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct Entry<P> {
    failures: u32,
    not_before: Instant,
    parked: Option<P>,
}

/// Exponential backoff keyed by `K`, with an optional parked retry `P`.
#[derive(Debug)]
pub struct FetchBackoff<K, P> {
    entries: HashMap<K, Entry<P>>,
    base: Duration,
    max: Duration,
    capacity: usize,
}

impl<K: Hash + Eq + Clone, P> FetchBackoff<K, P> {
    pub fn new(base: Duration, max: Duration, capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            base,
            max: max.max(base),
            capacity: capacity.max(1),
        }
    }

    /// Delay after the `failures`-th consecutive failure.
    pub fn delay_for(&self, failures: u32) -> Duration {
        let shift = failures.saturating_sub(1).min(31);
        self.base
            .checked_mul(1u32 << shift)
            .unwrap_or(self.max)
            .min(self.max)
    }

    /// Records a failure of `key` at `now`. Returns the delay before the next
    /// attempt and the consecutive failure count. A peer that was only `busy`
    /// adds none, so the delay stays as it was.
    pub fn record_failure(&mut self, key: K, now: Instant, busy: bool) -> (Duration, u32) {
        self.prune(now);
        let failures = self.failures(&key).saturating_add(u32::from(!busy));
        let delay = self.delay_for(failures);
        let entry = self.entries.entry(key).or_insert(Entry {
            failures: 0,
            not_before: now,
            parked: None,
        });
        entry.failures = failures;
        entry.not_before = now + delay;
        (delay, failures)
    }

    /// True while `key` must not be fetched.
    pub fn is_held(&self, key: &K, now: Instant) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| now < entry.not_before)
    }

    /// Parks a retry for a held `key` (the latest one wins). Returns `false`
    /// when the key is not tracked.
    pub fn park(&mut self, key: &K, retry: P) -> bool {
        match self.entries.get_mut(key) {
            Some(entry) => {
                entry.parked = Some(retry);
                true
            }
            None => false,
        }
    }

    /// Parks `retry` for `key` until at least `at` (e.g. no peer to send it
    /// to yet), without counting a failure.
    pub fn park_until(&mut self, key: K, at: Instant, retry: P) {
        let entry = self.entries.entry(key).or_insert(Entry {
            failures: 0,
            not_before: at,
            parked: None,
        });
        entry.not_before = entry.not_before.max(at);
        entry.parked = Some(retry);
    }

    /// Parked retries whose delay has passed. Their keys stay tracked, so a
    /// further failure keeps doubling the delay.
    pub fn take_due(&mut self, now: Instant) -> Vec<(K, P)> {
        let mut due = Vec::new();
        for (key, entry) in &mut self.entries {
            if now >= entry.not_before
                && let Some(retry) = entry.parked.take()
            {
                due.push((key.clone(), retry));
            }
        }
        due
    }

    /// Earliest instant a parked retry becomes due.
    pub fn next_due(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter(|entry| entry.parked.is_some())
            .map(|entry| entry.not_before)
            .min()
    }

    /// Progress: forget `key`.
    pub fn clear(&mut self, key: &K) {
        self.entries.remove(key);
    }

    pub fn failures(&self, key: &K) -> u32 {
        self.entries.get(key).map_or(0, |entry| entry.failures)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Log-rate limit: warn on the first failure and then on every power of
    /// two, so a key failing forever logs O(log n) warnings.
    pub fn should_warn(failures: u32) -> bool {
        failures.is_power_of_two()
    }

    /// Drops idle keys (no parked retry, last delay long over) and, above the
    /// capacity, the keys whose hold ends first.
    fn prune(&mut self, now: Instant) {
        if self.entries.len() < self.capacity {
            return;
        }
        let idle = self.max * 2;
        self.entries.retain(|_, entry| {
            entry.parked.is_some() || now.saturating_duration_since(entry.not_before) < idle
        });
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.not_before)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

impl<K: Hash + Eq + Clone, P> Default for FetchBackoff<K, P> {
    fn default() -> Self {
        Self::new(DEFAULT_BASE, DEFAULT_MAX, 4096)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_double_up_to_the_cap() {
        let backoff: FetchBackoff<u8, ()> = FetchBackoff::default();
        let delays: Vec<_> = (1..=10).map(|n| backoff.delay_for(n).as_millis()).collect();
        assert_eq!(
            delays,
            [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000]
        );
        assert_eq!(backoff.delay_for(u32::MAX), DEFAULT_MAX);
    }

    #[test]
    fn held_keys_park_and_release_when_due() {
        let mut backoff: FetchBackoff<u8, &str> = FetchBackoff::default();
        let t0 = Instant::now();
        assert!(!backoff.is_held(&1, t0));
        assert!(!backoff.park(&1, "untracked"));

        assert_eq!(backoff.record_failure(1, t0, false), (Duration::from_millis(250), 1));
        assert!(backoff.is_held(&1, t0));
        assert!(backoff.park(&1, "a"));
        assert!(backoff.park(&1, "b"));
        assert_eq!(backoff.next_due(), Some(t0 + Duration::from_millis(250)));
        assert!(backoff.take_due(t0 + Duration::from_millis(100)).is_empty());

        let t1 = t0 + Duration::from_millis(250);
        assert!(!backoff.is_held(&1, t1));
        assert_eq!(backoff.take_due(t1), vec![(1, "b")]);
        assert!(backoff.take_due(t1).is_empty());
        assert_eq!(backoff.next_due(), None);

        // The next failure doubles; progress resets.
        assert_eq!(backoff.record_failure(1, t1, false), (Duration::from_millis(500), 2));
        // One that is only busy leaves the delay as it is.
        assert_eq!(backoff.record_failure(1, t1, true), (Duration::from_millis(500), 2));
        assert_eq!(backoff.failures(&1), 2);
        backoff.clear(&1);
        assert!(!backoff.is_held(&1, t1));
        assert_eq!(backoff.record_failure(1, t1, false).1, 1);
    }

    #[test]
    fn a_thousand_refusals_per_second_become_a_handful_of_attempts() {
        // Simulate the requester loop: every attempt is refused at once and
        // re-requested immediately; only released attempts go out.
        let mut backoff: FetchBackoff<u8, ()> = FetchBackoff::default();
        let start = Instant::now();
        let mut sent = 0u32;
        let mut warned = 0u32;
        let mut now = start;
        let end = start + Duration::from_secs(360);
        let mut ready = true;
        while now < end {
            if ready || !backoff.take_due(now).is_empty() {
                sent += 1;
                let (_, failures) = backoff.record_failure(7, now, false);
                warned += u32::from(FetchBackoff::<u8, ()>::should_warn(failures));
                ready = false;
            }
            if backoff.is_held(&7, now) {
                backoff.park(&7, ());
            }
            now += Duration::from_millis(1);
        }
        // 250 ms .. 16 s ramp (~32 s) then one attempt per 30 s.
        assert!(sent <= 20, "sent {sent}");
        assert!(warned <= 5, "warned {warned}");
    }

    #[test]
    fn capacity_is_bounded() {
        let mut backoff: FetchBackoff<u32, ()> =
            FetchBackoff::new(DEFAULT_BASE, DEFAULT_MAX, 16);
        let now = Instant::now();
        for key in 0..100 {
            backoff.record_failure(key, now, false);
        }
        assert!(backoff.len() <= 16);
    }
}
