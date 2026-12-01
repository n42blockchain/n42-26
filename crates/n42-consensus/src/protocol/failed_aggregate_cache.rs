//! v1.4 item V14-3: a cache of aggregate checks that failed (n42-rs
//! `docs/V14_SPEC_DRAFT.md`, adopted at f47c51c8c).
//!
//! A QC above the lock is cheap to forge and one forged QC can ride in many
//! different messages (a justify, a HighQC, a TC, a Decide), each costing a
//! pairing check. The cache remembers checks that returned false, keyed on
//! every input of the check:
//!
//! ```text
//! key = keccak256("N42V14QCFAIL" ‖ set_id ‖ u32 LE len(msg) ‖ msg ‖ aggregate ‖ bitmap)
//! ```
//!
//! `set_id` is keccak256 of the set's 48-byte public keys in index order, and
//! `bitmap` is gov5's canonical bitmap (u16 LE count, LSB-first bits). A hit
//! means "not verified" with no BLS work; a success is never cached. Only a
//! false result of the check itself is inserted: refusals before it (bitmap
//! shape, quorum, unknown signer index) never reach the cache. n42-26 runs
//! only fixed sets (Profile 1, legacy), so every set is final.
//!
//! In memory only, FIFO-bounded at [`DEFAULT_CAPACITY`], and entries at or
//! below the lock are dropped when the lock moves.

use alloy_primitives::{B256, keccak256};
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};

/// The spec's default capacity.
pub const DEFAULT_CAPACITY: usize = 4096;
const TAG: &[u8] = b"N42V14QCFAIL";

/// keccak256 of the public keys in index order.
pub fn set_id<'a>(public_keys: impl IntoIterator<Item = &'a [u8]>) -> B256 {
    let mut bytes = Vec::new();
    for key in public_keys {
        bytes.extend_from_slice(key);
    }
    keccak256(bytes)
}

/// gov5's canonical bitmap of a signer bit vector (index i = bit i).
pub fn canonical_bitmap(count: usize, signed: impl Fn(usize) -> bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + count.div_ceil(8));
    out.extend_from_slice(&(count as u16).to_le_bytes());
    out.resize(2 + count.div_ceil(8), 0);
    for index in (0..count).filter(|index| signed(*index)) {
        out[2 + index / 8] |= 1 << (index % 8);
    }
    out
}

/// The cache key of one aggregate check.
pub fn cache_key(set_id: &B256, message: &[u8], aggregate: &[u8], bitmap: &[u8]) -> B256 {
    let mut bytes =
        Vec::with_capacity(TAG.len() + 32 + 4 + message.len() + aggregate.len() + bitmap.len());
    bytes.extend_from_slice(TAG);
    bytes.extend_from_slice(set_id.as_slice());
    bytes.extend_from_slice(&(message.len() as u32).to_le_bytes());
    bytes.extend_from_slice(message);
    bytes.extend_from_slice(aggregate);
    bytes.extend_from_slice(bitmap);
    keccak256(bytes)
}

/// Failed checks, by key, with the view of the certificate.
#[derive(Debug)]
pub struct FailedAggregateCache {
    capacity: usize,
    views: HashMap<B256, u64>,
    order: VecDeque<B256>,
}

impl FailedAggregateCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            views: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.views.len()
    }

    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }

    pub fn contains(&self, key: &B256) -> bool {
        self.views.contains_key(key)
    }

    /// Runs `check` unless `key` failed before; caches a false result.
    pub fn check(&mut self, key: B256, view: u64, check: impl FnOnce() -> bool) -> bool {
        if self.views.contains_key(&key) {
            return false;
        }
        let ok = check();
        if !ok {
            self.insert(key, view);
        }
        ok
    }

    fn insert(&mut self, key: B256, view: u64) {
        if self.views.insert(key, view).is_some() {
            return;
        }
        self.order.push_back(key);
        while self.views.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.views.remove(&oldest);
        }
    }

    /// Drops the entries at or below `lock_view`: such a certificate can no
    /// longer move this node, so its failure need not be remembered.
    pub fn prune_at_or_below(&mut self, lock_view: u64) {
        self.views.retain(|_, view| *view > lock_view);
        let views = &self.views;
        self.order.retain(|key| views.contains_key(key));
    }
}

static PROCESS_CACHE: LazyLock<Mutex<FailedAggregateCache>> =
    LazyLock::new(|| Mutex::new(FailedAggregateCache::new(DEFAULT_CAPACITY)));

/// [`FailedAggregateCache::check`] on the process-wide cache. The lock is
/// not held while `check` runs.
pub fn check_cached(key: B256, view: u64, check: impl FnOnce() -> bool) -> bool {
    if lock().contains(&key) {
        metrics::counter!("n42_v14_failed_aggregate_cache_hits_total").increment(1);
        return false;
    }
    let ok = check();
    if !ok {
        lock().insert(key, view);
    }
    ok
}

/// Whether the process-wide cache holds `key` (tests and diagnostics).
pub fn process_cache_contains(key: &B256) -> bool {
    lock().contains(key)
}

/// Called when the lock moves.
pub fn prune_process_cache(lock_view: u64) {
    lock().prune_at_or_below(lock_view);
}

fn lock() -> std::sync::MutexGuard<'static, FailedAggregateCache> {
    // The cache holds no invariant a panicking holder could break.
    PROCESS_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn hits_skip_the_check_and_successes_are_not_cached() {
        let mut cache = FailedAggregateCache::new(DEFAULT_CAPACITY);
        let calls = Cell::new(0);
        let calls = &calls;
        let run = |ok: bool| {
            move || {
                calls.set(calls.get() + 1);
                ok
            }
        };
        let bad = B256::repeat_byte(1);
        let good = B256::repeat_byte(2);
        // (1) bad: miss, one check, false, inserted.
        assert!(!cache.check(bad, 20, run(false)));
        assert_eq!(calls.get(), 1);
        // (2) bad again (inside another message): hit, no check.
        assert!(!cache.check(bad, 20, run(false)));
        assert_eq!(calls.get(), 1);
        // (3)/(4) good: miss, one check, true, not inserted.
        assert!(cache.check(good, 20, run(true)));
        assert!(cache.check(good, 20, run(true)));
        assert_eq!(calls.get(), 3);
        assert_eq!(cache.len(), 1);
        // (5) a fresh cache (restart): bad is checked again.
        let mut restarted = FailedAggregateCache::new(DEFAULT_CAPACITY);
        assert!(!restarted.check(bad, 20, run(false)));
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn the_cache_is_bounded_and_pruned_at_the_lock() {
        let mut cache = FailedAggregateCache::new(3);
        for i in 0..5u8 {
            assert!(!cache.check(B256::repeat_byte(i), u64::from(i), || false));
        }
        assert_eq!(cache.len(), 3);
        assert!(!cache.contains(&B256::repeat_byte(0)));
        assert!(cache.contains(&B256::repeat_byte(4)));
        cache.prune_at_or_below(3);
        assert_eq!(cache.len(), 1);
        assert!(cache.contains(&B256::repeat_byte(4)));
        assert!(!cache.check(B256::repeat_byte(9), 9, || false));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn canonical_bitmap_matches_gov5() {
        // {0,1,2} of 4 and {1,2,3} of 4: the V14-3 vector bitmaps.
        assert_eq!(canonical_bitmap(4, |i| i < 3), vec![4, 0, 0b0111]);
        assert_eq!(
            canonical_bitmap(4, |i| (1..4).contains(&i)),
            vec![4, 0, 0b1110]
        );
        assert_eq!(canonical_bitmap(9, |i| i == 8), vec![9, 0, 0, 1]);
    }
}
