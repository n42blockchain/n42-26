//! Perf branch (`N42_BATCH_PROFILE=1`, off by default): where a parallel
//! run's batches spend their time, per segment of a transfer, summed over
//! the batches (thread time, not wall time). Each timed segment adds a
//! clock read, so a profiled run is slower than an unprofiled one.

use std::{
    cell::Cell,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

/// The segments, in the order they are reported.
#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Segment {
    /// The pool transaction made into the EVM's (`convert`).
    Convert,
    /// The direct path's shape of the transaction.
    Shape,
    /// The direct path's checks and changes, parent reads included.
    Apply,
    /// Reads of accounts the batch had not met, from the parent's state.
    ParentRead,
    /// The transaction's result made and put into its slot.
    Result,
    /// Transactions the direct path did not apply, run by evm2.
    Evm,
}

const SEGMENTS: usize = 6;
const NAMES: [&str; SEGMENTS] = ["convert", "shape", "apply", "parent_read", "result", "evm"];

static TOTAL_NS: [AtomicU64; SEGMENTS] = [const { AtomicU64::new(0) }; SEGMENTS];
static PARENT_READS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static PARENT_READ_NS: Cell<u64> = const { Cell::new(0) };
    static PARENT_READ_COUNT: Cell<u64> = const { Cell::new(0) };
}

/// Whether the batches are profiled.
pub fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_BATCH_PROFILE").is_ok_and(|v| v == "1"))
}

/// A batch's sums, added to the run's when the batch ends.
#[derive(Default)]
pub struct BatchSums {
    ns: [u64; SEGMENTS],
}

impl BatchSums {
    /// Starts a segment: the clock when profiling, nothing otherwise.
    #[inline]
    pub fn start(&self) -> Option<Instant> {
        enabled().then(Instant::now)
    }

    /// Ends a segment started by [`Self::start`].
    #[inline]
    pub fn end(&mut self, segment: Segment, started: Option<Instant>) {
        if let Some(started) = started {
            self.ns[segment as usize] += started.elapsed().as_nanos() as u64;
        }
    }

    /// Adds the batch's sums, and its thread's parent reads, to the run's.
    pub fn finish(mut self) {
        if !enabled() {
            return;
        }
        self.ns[Segment::ParentRead as usize] += PARENT_READ_NS.with(|ns| ns.replace(0));
        PARENT_READS.fetch_add(PARENT_READ_COUNT.with(|n| n.replace(0)), Ordering::Relaxed);
        for (total, ns) in TOTAL_NS.iter().zip(self.ns) {
            total.fetch_add(ns, Ordering::Relaxed);
        }
    }
}

/// Times one read from the parent's state on this thread.
#[inline]
pub fn parent_read<T>(read: impl FnOnce() -> T) -> T {
    if !enabled() {
        return read();
    }
    let started = Instant::now();
    let out = read();
    PARENT_READ_NS.with(|ns| ns.set(ns.get() + started.elapsed().as_nanos() as u64));
    PARENT_READ_COUNT.with(|n| n.set(n.get() + 1));
    out
}

/// Clears this thread's parent-read sums (a batch is starting on it).
pub fn reset_thread() {
    PARENT_READ_NS.with(|ns| ns.set(0));
    PARENT_READ_COUNT.with(|n| n.set(0));
}

/// The run's sums since the last call, in ms, with the parent reads' count;
/// cleared.
pub fn take_run() -> (Vec<(&'static str, f64)>, u64) {
    let sums = NAMES
        .iter()
        .zip(&TOTAL_NS)
        .map(|(name, total)| (*name, total.swap(0, Ordering::Relaxed) as f64 / 1e6))
        .collect();
    (sums, PARENT_READS.swap(0, Ordering::Relaxed))
}
